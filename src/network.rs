//! Multicast UDP receiver and PulseAudio playback pipeline.
//!
//! The public entry point is [`run_receiver`], which is meant to be called
//! from a dedicated background thread.  It:
//!
//! 1. Joins the requested IPv4 multicast group.
//! 2. Opens a PulseAudio simple-stream for playback.
//! 3. Loops: recv UDP → strip RTP header → decode (Opus) or passthrough (L16)
//!    → scale volume → write PCM to PA.
//! 4. Exits cleanly when `stop_flag` is set to `true`.

use std::net::{Ipv4Addr, UdpSocket};
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result};
use libpulse_binding::sample::{Format, Spec};
use libpulse_binding::stream::Direction;
use libpulse_simple_binding::Simple;
use socket2::{Domain, Protocol, Socket, Type};
use tracing::{debug, error, info, warn};

// libc is used for IP_ADD_SOURCE_MEMBERSHIP (IGMPv3 SSM setsockopt).
// socket2 does not expose this option, so we call setsockopt(2) directly.
extern crate libc;

/// Maximum UDP datagram size — 64 KiB covers any legal IP payload.
const MAX_UDP_PAYLOAD: usize = 65_536;

/// Minimum size of a valid RTP v2 header (no CSRC, no extension).
const RTP_HEADER_MIN: usize = 12;

/// Maximum Opus output frame: 120 ms at 48 000 Hz × 2 channels.
///
/// Used to pre-allocate the decode buffer once before the receive loop.
const MAX_OPUS_SAMPLES_PER_CHANNEL: usize = 5_760;

// ─── Codec selection ─────────────────────────────────────────────────────────

/// Audio codec carried in the RTP payload.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Codec {
    /// RTP L16: signed 16-bit big-endian PCM (RFC 3551, static PT 10/11).
    L16,
    /// Opus compressed audio (RFC 7587, dynamic PT 96–127).
    Opus,
}

// ─── RTP parsing ─────────────────────────────────────────────────────────────

/// Parsed fields returned by [`parse_rtp`].
struct RtpPacket<'a> {
    ssrc: u32,
    payload: &'a [u8],
}

/// Extract the audio payload from a raw RTP/UDP datagram.
///
/// Returns `Some(RtpPacket)` for a valid RTP v2 packet, or `None` if the
/// buffer is too short, the version field is wrong, or the header
/// extension / CSRC list overflows the buffer.
///
/// # Arguments
///
/// * `data` — Raw bytes received from the UDP socket.
fn parse_rtp(data: &[u8]) -> Option<RtpPacket<'_>> {
    if data.len() < RTP_HEADER_MIN {
        return None;
    }

    // Byte 0:  V(2) | P(1) | X(1) | CC(4)
    // V must equal 2 for any valid RTP packet.
    let version = (data[0] >> 6) & 0x3;
    if version != 2 {
        warn!("Dropping packet with RTP version {version} (expected 2)");
        return None;
    }

    let padding = (data[0] & 0x20) != 0; // P bit
    let extension = (data[0] & 0x10) != 0; // X bit
    let cc = (data[0] & 0x0f) as usize; // CSRC count

    // Bytes 8–11: SSRC (synchronisation source identifier), big-endian.
    let ssrc = u32::from_be_bytes([data[8], data[9], data[10], data[11]]);

    // Skip fixed header (12 bytes) + any CSRC entries (4 bytes each).
    let mut offset = RTP_HEADER_MIN + cc * 4;

    // Skip optional header extension: 2-byte profile + 2-byte length-in-words.
    if extension {
        if data.len() < offset + 4 {
            return None;
        }
        // Extension length is in 32-bit words; stored big-endian at [offset+2..offset+4].
        let ext_words = u16::from_be_bytes([data[offset + 2], data[offset + 3]]) as usize;
        offset += 4 + ext_words * 4;
    }

    if offset > data.len() {
        return None;
    }

    // Strip padding bytes from the tail (P bit + last byte = pad length).
    let payload_end = if padding {
        let pad_len = *data.last()? as usize;
        data.len().checked_sub(pad_len)?
    } else {
        data.len()
    };

    if offset > payload_end {
        return None;
    }

    Some(RtpPacket {
        ssrc,
        payload: &data[offset..payload_end],
    })
}

// ─── Volume scaling ──────────────────────────────────────────────────────────

/// Scale signed 16-bit big-endian PCM samples in-place by `volume`.
///
/// RTP L16 (static PT 10/11) stores samples as big-endian `i16`.
/// PulseAudio's `S16BE` format expects the same byte order, so we decode,
/// scale, and re-encode without swapping endianness.
///
/// # Arguments
///
/// * `buf`    — Mutable byte slice containing L16-BE samples (length must be even).
/// * `volume` — Linear scale factor; 1.0 = unity, 0.0 = silence.
fn apply_volume_l16be(buf: &mut [u8], volume: f32) {
    for chunk in buf.chunks_exact_mut(2) {
        let sample = i16::from_be_bytes([chunk[0], chunk[1]]);
        // Clamp to i16 range to prevent wrap-around distortion.
        let scaled = (sample as f32 * volume).clamp(i16::MIN as f32, i16::MAX as f32) as i16;
        let bytes = scaled.to_be_bytes();
        chunk[0] = bytes[0];
        chunk[1] = bytes[1];
    }
}

/// Scale signed 16-bit native-endian PCM samples in-place by `volume`.
///
/// Used for the Opus decode path: the `opus` crate outputs `i16` samples
/// in native (host) byte order, which we write to PulseAudio as `S16LE`
/// (native on little-endian x86/ARM hosts).
///
/// # Arguments
///
/// * `samples` — Mutable slice of decoded `i16` PCM samples.
/// * `volume`  — Linear scale factor; 1.0 = unity, 0.0 = silence.
fn apply_volume_i16(samples: &mut [i16], volume: f32) {
    for s in samples.iter_mut() {
        *s = (*s as f32 * volume).clamp(i16::MIN as f32, i16::MAX as f32) as i16;
    }
}

// ─── Public entry point ──────────────────────────────────────────────────────

/// Configuration for [`run_receiver`].
///
/// Groups stream parameters and shared handles so `run_receiver` stays
/// within the 7-argument limit preferred by clippy.
pub struct ReceiverConfig {
    /// IPv4 multicast group address (e.g. `239.0.0.1`).
    pub mc_addr: Ipv4Addr,
    /// If `Some`, use IGMPv3 SSM (`IP_ADD_SOURCE_MEMBERSHIP`) and only accept
    /// datagrams from this unicast source.  `None` = IGMPv2 any-source join.
    pub source_addr: Option<Ipv4Addr>,
    /// If `Some`, discard RTP packets whose SSRC does not match.
    pub ssrc_filter: Option<u32>,
    /// UDP destination port.
    pub port: u16,
    /// PCM sample rate in Hz (e.g. `48000`).
    pub sample_rate: u32,
    /// Number of audio channels: 1 = mono, 2 = stereo.
    pub channels: u8,
    /// Audio codec carried in the RTP payload.
    pub codec: Codec,
    /// Set to `true` to request a graceful shutdown.
    pub stop_flag: Arc<AtomicBool>,
    /// Shared atomic storing the current volume as `f32::to_bits()`.
    pub volume: Arc<AtomicU32>,
}

/// Join a multicast group, open PulseAudio, and forward RTP audio until stopped.
///
/// Designed to run on a dedicated OS thread.  The caller must ensure that
/// `stop_flag` is set to `true` (and the thread joined) before the
/// `KaRadioPlayerRust` object is dropped.
///
/// # Errors
///
/// Returns an error if the socket cannot be created/joined, PulseAudio
/// refuses to open a playback stream, or (for Opus) the decoder cannot be
/// initialised for the requested sample rate / channel count.
pub fn run_receiver(cfg: ReceiverConfig) -> Result<()> {
    let ReceiverConfig {
        mc_addr,
        source_addr,
        ssrc_filter,
        port,
        sample_rate,
        channels,
        codec,
        stop_flag,
        volume,
    } = cfg;

    // ── UDP multicast socket ──────────────────────────────────────────────
    //
    // SO_REUSEADDR allows restarting the app quickly after a crash without
    // waiting for the TIME_WAIT timeout.  We intentionally do NOT set
    // SO_REUSEPORT: on some Linux kernel versions SO_REUSEPORT changes how
    // multicast datagrams are delivered among sharing sockets, which can
    // prevent IGMP reports from being sent on the right interface.
    let raw =
        Socket::new(Domain::IPV4, Type::DGRAM, Some(Protocol::UDP)).context("create UDP socket")?;
    raw.set_reuse_address(true).context("set SO_REUSEADDR")?;

    // Bind to INADDR_ANY:port so the kernel delivers multicast datagrams
    // arriving on any interface.
    let bind_addr: std::net::SocketAddr = format!("0.0.0.0:{port}").parse().unwrap();
    raw.bind(&bind_addr.into()).context("bind UDP socket")?;

    // Multicast join strategy:
    //
    // When source_addr is supplied we use IP_ADD_SOURCE_MEMBERSHIP (SSM).
    //   - The kernel emits an IGMPv3 ALLOW_NEW_SOURCES{src} report, which
    //     satisfies PIM-SSM routers that require IGMPv3 to forward the stream.
    //   - RFC 4604 §2 mandates the host send an IGMPv3 INCLUDE report even
    //     when an IGMPv2 querier is present, so the querier version is irrelevant.
    //   - The kernel installs a source filter so only datagrams from `src`
    //     are delivered by recv_from; the user-space check in the loop below
    //     provides a redundant guard.
    //   - IMPORTANT: do NOT follow this with IP_ADD_MEMBERSHIP for the same
    //     group on the same socket.  Linux returns EADDRINUSE if you do, because
    //     the kernel forbids mixing SSM and ASM memberships for the same
    //     (group, socket) pair.  That error causes run_receiver to return
    //     immediately, the socket is dropped, and the kernel then sends
    //     BLOCK_OLD_SOURCES — a leave — as the only IGMPv3 message the router
    //     ever sees.  No join is ever delivered and the router does not forward.
    //
    // When source_addr is None we fall back to IP_ADD_MEMBERSHIP (ASM).
    //   - Sends IGMPv2 or IGMPv3 (*,G) depending on the kernel's compat timer.
    //   - Sufficient for routers that do not require IGMPv3 or PIM-SSM.
    //
    // `AsRawFd` lets us reach the fd for the libc setsockopt(2) call that
    // socket2 does not expose for IP_ADD_SOURCE_MEMBERSHIP.
    use std::os::unix::io::AsRawFd;

    if let Some(src) = source_addr {
        // SSM join: kernel sends IGMPv3 ALLOW_NEW_SOURCES{src} to the router.
        // `s_addr` holds the address in network (big-endian) byte order;
        // `from_ne_bytes` reinterprets the octets Ipv4Addr already stores
        // in network order without swapping them.
        let mreq_src = libc::ip_mreq_source {
            imr_multiaddr: libc::in_addr {
                s_addr: u32::from_ne_bytes(mc_addr.octets()),
            },
            // INADDR_ANY → kernel picks the right interface via routing table.
            imr_interface: libc::in_addr { s_addr: 0 },
            imr_sourceaddr: libc::in_addr {
                s_addr: u32::from_ne_bytes(src.octets()),
            },
        };
        info!("SSM join — IP_ADD_SOURCE_MEMBERSHIP (IGMPv3 INCLUDE): group={mc_addr} source={src}");
        // SAFETY: `raw` fd is valid; `mreq_src` is fully initialised and
        // its size matches the expected sockopt length on Linux.
        let rc = unsafe {
            libc::setsockopt(
                raw.as_raw_fd(),
                libc::IPPROTO_IP,
                libc::IP_ADD_SOURCE_MEMBERSHIP,
                std::ptr::addr_of!(mreq_src).cast::<libc::c_void>(),
                std::mem::size_of_val(&mreq_src) as libc::socklen_t,
            )
        };
        if rc != 0 {
            return Err(anyhow::anyhow!(
                "IP_ADD_SOURCE_MEMBERSHIP failed: {}",
                std::io::Error::last_os_error()
            ));
        }
        info!("SSM join succeeded — IGMPv3 ALLOW_NEW_SOURCES queued for {mc_addr}");
    } else {
        // ASM fallback: IP_ADD_MEMBERSHIP sends an IGMPv2/v3 (*,G) report.
        warn!(
            "No source address supplied — using ASM join (IP_ADD_MEMBERSHIP) for {mc_addr}. \
             This will not work on routers that require IGMPv3 source-specific membership. \
             Populate the Source IP field to use IGMPv3 SSM."
        );
        raw.join_multicast_v4(&mc_addr, &Ipv4Addr::UNSPECIFIED)
            .context("IP_ADD_MEMBERSHIP")?;
        info!("ASM join succeeded for {mc_addr}");
    }

    // Convert socket2::Socket → std::net::UdpSocket (transfers the fd;
    // no copies, no syscalls).  All remaining socket operations use the std
    // API which is more ergonomic for read/write.
    let socket: UdpSocket = raw.into();

    // Short read timeout so the stop_flag check isn't delayed too long.
    socket
        .set_read_timeout(Some(Duration::from_millis(100)))
        .context("set read timeout")?;

    info!("Listening on {mc_addr}:{port} (rate={sample_rate} Hz, ch={channels}, codec={codec:?})");

    // Dump kernel multicast membership state so it's visible in the log.
    // `ip maddr show` lists every group the kernel has joined per interface;
    // if 239.x.x.x doesn't appear here the kernel join failed silently.
    // This runs once at startup and is cheap.
    match std::process::Command::new("ip").args(["maddr", "show"]).output() {
        Ok(out) => {
            let text = String::from_utf8_lossy(&out.stdout);
            // Filter to lines containing our group so the log stays concise.
            let relevant: Vec<&str> = text
                .lines()
                .filter(|l| l.contains(&mc_addr.to_string()) || l.starts_with([' ', '\t']))
                .collect();
            if relevant.is_empty() {
                // Print everything if the group wasn't found — unexpected.
                info!("ip maddr show (full — group not found!):\n{text}");
            } else {
                info!("ip maddr show (excerpt):\n{}", relevant.join("\n"));
            }
        }
        Err(e) => debug!("Could not run `ip maddr show`: {e}"),
    }

    // ── PulseAudio simple stream ──────────────────────────────────────────
    //
    // L16 uses S16BE (wire format matches PA format — zero copies).
    // Opus decodes to native-endian i16; on little-endian hosts that is S16LE.
    let pa_format = match codec {
        Codec::L16 => Format::S16be,
        Codec::Opus => Format::S16le,
    };
    let spec = Spec {
        format: pa_format,
        channels,
        rate: sample_rate,
    };
    if !spec.is_valid() {
        return Err(anyhow::anyhow!(
            "Invalid sample spec: rate={sample_rate} channels={channels}"
        ));
    }

    let pa = Simple::new(
        None,        // server — None = default PulseAudio daemon
        "ka9q-play", // application name shown in pavucontrol
        Direction::Playback,
        None,          // sink — None = default output device
        "Radio Audio", // stream description
        &spec,
        None, // channel map — None = default
        None, // buffer attributes — None = default latency
    )
    .map_err(|e| anyhow::anyhow!("PulseAudio open failed: {e}"))?;
    info!("PulseAudio stream opened ({pa_format:?})");

    // ── Codec-specific setup ─────────────────────────────────────────────
    //
    // For Opus we create a decoder once and reuse it across all packets.
    // Pre-allocating the PCM and byte output buffers avoids per-packet heap
    // allocation in the hot path.
    //
    // `opus::Decoder::decode` takes `&[u8]` compressed input and writes
    // interleaved `i16` samples into an output slice, returning the number
    // of samples decoded *per channel*.
    let mut opus_dec: Option<opus::Decoder> = match codec {
        Codec::L16 => None,
        Codec::Opus => {
            // Map u8 channel count to the two-variant Opus enum.
            let ch = match channels {
                1 => opus::Channels::Mono,
                2 => opus::Channels::Stereo,
                n => return Err(anyhow::anyhow!("Opus supports 1 or 2 channels, got {n}")),
            };
            let dec = opus::Decoder::new(sample_rate, ch).context("create Opus decoder")?;
            Some(dec)
        }
    };

    // Pre-allocated buffers for Opus decoded output (i16) and its byte encoding.
    // Sized for the maximum possible Opus frame (120 ms × 48 kHz × 2 ch).
    let max_opus_samples = MAX_OPUS_SAMPLES_PER_CHANNEL * channels as usize;
    let mut opus_pcm: Vec<i16> = vec![0i16; max_opus_samples];
    let mut opus_bytes: Vec<u8> = vec![0u8; max_opus_samples * 2];

    // ── Receive / play loop ──────────────────────────────────────────────
    let mut buf = vec![0u8; MAX_UDP_PAYLOAD];
    // Diagnostic counters — logged at milestones and on exit.
    let mut pkts_received: u64 = 0;
    let mut pkts_dropped_src: u64 = 0;
    let mut pkts_dropped_rtp: u64 = 0;
    let mut pkts_dropped_ssrc: u64 = 0;
    let mut pkts_played: u64 = 0;

    loop {
        // Check the stop flag before blocking on recv.
        if stop_flag.load(Ordering::Relaxed) {
            info!("Stop flag set — receiver exiting");
            break;
        }

        // recv_from gives us the sender's address so we can filter by source
        // IP in user-space (handles the case where the kernel's SSM join was
        // a no-op because the router doesn't support IGMPv3).
        let (n, peer) = match socket.recv_from(&mut buf) {
            Ok(r) => r,
            // Timeout from set_read_timeout → loop back to check stop_flag.
            Err(e)
                if e.kind() == std::io::ErrorKind::WouldBlock
                    || e.kind() == std::io::ErrorKind::TimedOut =>
            {
                continue;
            }
            Err(e) => {
                error!("UDP recv error: {e}");
                break;
            }
        };

        pkts_received += 1;
        // Log on the 1st packet and then every 1 000 thereafter so the user
        // can confirm traffic is flowing without flooding the log.
        if pkts_received == 1 || pkts_received.is_multiple_of(1_000) {
            info!(
                "RTP flow: received={pkts_received} played={pkts_played} \
                 dropped_src={pkts_dropped_src} dropped_rtp={pkts_dropped_rtp} \
                 dropped_ssrc={pkts_dropped_ssrc}"
            );
        }

        // User-space source filter: drop packets from unexpected senders.
        if let Some(expected) = source_addr {
            let peer_ip = match peer {
                std::net::SocketAddr::V4(v4) => *v4.ip(),
                std::net::SocketAddr::V6(_) => {
                    pkts_dropped_src += 1;
                    continue;
                }
            };
            if peer_ip != expected {
                pkts_dropped_src += 1;
                debug!("Dropped packet from {peer_ip} (want {expected})");
                continue;
            }
        }

        let Some(pkt) = parse_rtp(&buf[..n]) else {
            pkts_dropped_rtp += 1;
            debug!("Dropped malformed / non-RTP datagram ({n} bytes)");
            continue;
        };

        // Discard packets whose SSRC doesn't match the requested filter.
        if let Some(want) = ssrc_filter {
            if pkt.ssrc != want {
                pkts_dropped_ssrc += 1;
                debug!("Dropped SSRC {:#010x} (want {:#010x})", pkt.ssrc, want);
                continue;
            }
        }

        if pkt.payload.is_empty() {
            continue;
        }

        // Read volume as f32 bit-pattern from the shared atomic.
        // Using Relaxed ordering is fine: a slightly stale volume value
        // for one packet causes no correctness issue.
        let vol = f32::from_bits(volume.load(Ordering::Relaxed));

        match codec {
            Codec::L16 => {
                // Payload is already L16-BE; copy to a mutable buffer so we
                // can scale in-place, then write directly to PA.
                let mut audio = pkt.payload.to_vec();
                if (vol - 1.0_f32).abs() > f32::EPSILON {
                    apply_volume_l16be(&mut audio, vol);
                }
                if let Err(e) = pa.write(&audio) {
                    error!("PulseAudio write error: {e}");
                    break;
                }
                pkts_played += 1;
            }
            Codec::Opus => {
                // Decode one Opus frame into the pre-allocated i16 PCM buffer.
                // `decode` returns the number of *samples per channel* written.
                let dec = opus_dec
                    .as_mut()
                    .expect("Opus decoder always Some for Opus codec");
                let n_per_ch = match dec.decode(pkt.payload, &mut opus_pcm, false) {
                    Ok(n) => n,
                    Err(e) => {
                        error!("Opus decode error: {e}");
                        continue;
                    }
                };

                let n_samples = n_per_ch * channels as usize;
                let samples = &mut opus_pcm[..n_samples];

                if (vol - 1.0_f32).abs() > f32::EPSILON {
                    apply_volume_i16(samples, vol);
                }

                // Pack i16 samples as little-endian bytes into the reusable
                // byte buffer (matches the S16LE PulseAudio format).
                let n_bytes = n_samples * 2;
                for (i, &s) in samples.iter().enumerate() {
                    let b = s.to_le_bytes();
                    opus_bytes[i * 2] = b[0];
                    opus_bytes[i * 2 + 1] = b[1];
                }

                if let Err(e) = pa.write(&opus_bytes[..n_bytes]) {
                    error!("PulseAudio write error: {e}");
                    break;
                }
                pkts_played += 1;
            }
        }
    }

    info!(
        "Receiver exiting — received={pkts_received} played={pkts_played} \
         dropped_src={pkts_dropped_src} dropped_rtp={pkts_dropped_rtp} \
         dropped_ssrc={pkts_dropped_ssrc}"
    );
    // Flush the PulseAudio ring buffer so the last samples are audible.
    let _ = pa.drain();
    Ok(())
}
