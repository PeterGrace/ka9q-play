// connect_stream is a QML invokable whose parameter list is determined by the
// QML API surface; it cannot be collapsed into a struct at the bridge boundary.
#![allow(clippy::too_many_arguments)]

//! cxx-qt bridge: exposes `KaRadioPlayer` as a QML-instantiable QObject.
//!
//! The bridge macro (`#[cxx_qt::bridge]`) auto-generates:
//!  - A C++ class `KaRadioPlayer` with Qt properties and invokable slots.
//!  - Getter / setter Rust methods for each `#[qproperty]` field.
//!  - `changed` signals emitted automatically when setters are called.
//!
//! The implementation (below the bridge module) wires the Qt slots to the
//! actual multicast receiver in [`crate::network`].

use std::net::{Ipv4Addr, ToSocketAddrs};
use std::sync::{
    atomic::{AtomicBool, AtomicU32, Ordering},
    Arc,
};
use std::thread::JoinHandle;

// CxxQtType provides the .rust() / .rust_mut() accessor methods used below.
use cxx_qt::CxxQtType;
use tracing::{error, info};

use crate::network::{run_receiver, Codec, ReceiverConfig};

// ─── Helpers ─────────────────────────────────────────────────────────────────

/// Resolve `host` to an `Ipv4Addr`, accepting both dotted-decimal literals and
/// DNS hostnames.
///
/// The IP-literal fast path avoids a syscall for the common case.  For
/// hostnames, `ToSocketAddrs` performs a blocking `getaddrinfo(3)` call; this
/// is acceptable because `resolve_ipv4` is only called from the Qt main-thread
/// connect handler, not from the hot receive loop.
///
/// # Errors
///
/// Returns an error string if the input cannot be parsed as an IP literal and
/// DNS resolution fails, or if resolution succeeds but yields no IPv4 result.
fn resolve_ipv4(host: &str) -> Result<Ipv4Addr, String> {
    // Fast path: already a dotted-decimal address.
    if let Ok(addr) = host.parse::<Ipv4Addr>() {
        return Ok(addr);
    }
    // Slow path: DNS lookup.  Append ":0" so ToSocketAddrs can parse the host.
    let addrs = format!("{host}:0")
        .to_socket_addrs()
        .map_err(|e| e.to_string())?;
    addrs
        .filter_map(|sa| match sa {
            std::net::SocketAddr::V4(v4) => Some(*v4.ip()),
            std::net::SocketAddr::V6(_) => None,
        })
        .next()
        .ok_or_else(|| format!("no IPv4 address found for {host:?}"))
}

// ─── Rust-side data ──────────────────────────────────────────────────────────

/// Private state stored inside the QObject.
///
/// Fields named `connected`, `volume`, `status`, and the `env_*` series are
/// **Qt properties** managed by cxx-qt (the bridge's `#[qproperty]`
/// annotations create auto-generated Rust getter/setter methods and Qt
/// `*Changed` signals).
///
/// The `env_*` properties are populated once at construction from environment
/// variables (loaded from `.env` by `dotenvy` before `main` creates Qt
/// objects).  They are written to QML text-field `text:` bindings as initial
/// values and are never mutated after that.
///
/// All other fields are invisible to Qt and hold the receiver-thread handles.
pub struct KaRadioPlayerRust {
    // ── Qt properties: runtime state ──────────────────────────────────────
    /// `true` while the background receiver thread is running.
    pub connected: bool,
    /// Playback volume, 0.0 = silence, 1.0 = full scale.
    pub volume: f32,
    /// Human-readable connection state / error message shown in the UI.
    pub status: cxx_qt_lib::QString,

    // ── Qt properties: initial UI values from .env ────────────────────────
    /// Default multicast group address (KA9Q_GROUP).
    pub env_group: cxx_qt_lib::QString,
    /// Default IGMPv3 source IP (KA9Q_SOURCE).
    pub env_source: cxx_qt_lib::QString,
    /// Default SSRC filter (KA9Q_SSRC).
    pub env_ssrc: cxx_qt_lib::QString,
    /// Default UDP port as a display string (KA9Q_PORT, fallback "7355").
    pub env_port: cxx_qt_lib::QString,
    /// Default sample rate as a display string (KA9Q_RATE, fallback "48000").
    pub env_rate: cxx_qt_lib::QString,
    /// Default channels ComboBox index: 0 = Mono, 1 = Stereo
    /// (KA9Q_CHANNELS accepts "1" or "2", fallback Stereo).
    pub env_channels: i32,
    /// Default codec ComboBox index: 0 = L16, 1 = Opus
    /// (KA9Q_CODEC accepts "l16" or "opus", fallback L16).
    pub env_codec: i32,

    // ── Internal receiver-thread management (not exposed to Qt) ───────────
    /// Set to `true` to ask the receiver thread to exit.
    stop_flag: Arc<AtomicBool>,
    /// Shares the current `volume` value with the receiver thread without
    /// taking a lock; written as `f32::to_bits()` for atomic storage.
    volume_atomic: Arc<AtomicU32>,
    /// Join handle for the active receiver thread, `None` when idle.
    recv_thread: Option<JoinHandle<()>>,
}

/// Read a single env var and convert it to a `QString`, returning an empty
/// `QString` if the variable is unset or not valid UTF-8.
fn env_qstring(var: &str) -> cxx_qt_lib::QString {
    cxx_qt_lib::QString::from(
        std::env::var(var)
            .unwrap_or_default()
            .as_str(),
    )
}

impl Default for KaRadioPlayerRust {
    fn default() -> Self {
        let initial_volume = 1.0_f32;

        // Channels: env var holds the channel count ("1" or "2");
        // map to ComboBox index (0 = Mono, 1 = Stereo), default Stereo.
        let env_channels: i32 = std::env::var("KA9Q_CHANNELS")
            .ok()
            .and_then(|s| match s.trim() {
                "1" => Some(0),
                "2" => Some(1),
                _ => None,
            })
            .unwrap_or(1);

        // Codec: env var holds "l16" or "opus" (case-insensitive);
        // map to ComboBox index (0 = L16, 1 = Opus), default L16.
        let env_codec: i32 = std::env::var("KA9Q_CODEC")
            .ok()
            .and_then(|s| match s.trim().to_lowercase().as_str() {
                "l16" | "0" => Some(0),
                "opus" | "1" => Some(1),
                _ => None,
            })
            .unwrap_or(0);

        // Port and rate: use env var string directly or supply the default.
        let env_port = cxx_qt_lib::QString::from(
            std::env::var("KA9Q_PORT")
                .unwrap_or_else(|_| "7355".to_owned())
                .as_str(),
        );
        let env_rate = cxx_qt_lib::QString::from(
            std::env::var("KA9Q_RATE")
                .unwrap_or_else(|_| "48000".to_owned())
                .as_str(),
        );

        Self {
            connected: false,
            volume: initial_volume,
            status: cxx_qt_lib::QString::from("Idle"),
            env_group: env_qstring("KA9Q_GROUP"),
            env_source: env_qstring("KA9Q_SOURCE"),
            env_ssrc: env_qstring("KA9Q_SSRC"),
            env_port,
            env_rate,
            env_channels,
            env_codec,
            stop_flag: Arc::new(AtomicBool::new(false)),
            volume_atomic: Arc::new(AtomicU32::new(initial_volume.to_bits())),
            recv_thread: None,
        }
    }
}

impl Drop for KaRadioPlayerRust {
    /// Ensure the receiver thread is stopped if the QObject is destroyed.
    fn drop(&mut self) {
        self.stop_flag.store(true, Ordering::Relaxed);
        if let Some(handle) = self.recv_thread.take() {
            let _ = handle.join();
        }
    }
}

// ─── cxx-qt bridge ───────────────────────────────────────────────────────────

#[cxx_qt::bridge]
pub mod ffi {
    // Tell cxx which C++ type `QString` corresponds to so it can generate
    // the correct function signatures in the C++ glue layer.
    unsafe extern "C++" {
        include!("cxx-qt-lib/qstring.h");
        type QString = cxx_qt_lib::QString;
    }

    // #[qml_element] registers the type so QML can instantiate it as `KaRadioPlayer { }`.
    // Each #[qproperty] generates getter, setter, and a *Changed Qt signal.
    //
    // The env_* properties carry initial field values loaded from .env at
    // startup; they are read-only from QML's perspective and never mutated.
    extern "RustQt" {
        #[qobject]
        #[qml_element]
        #[qproperty(bool, connected)]
        #[qproperty(f32, volume)]
        #[qproperty(QString, status)]
        #[qproperty(QString, env_group)]
        #[qproperty(QString, env_source)]
        #[qproperty(QString, env_ssrc)]
        #[qproperty(QString, env_port)]
        #[qproperty(QString, env_rate)]
        #[qproperty(i32, env_channels)]
        #[qproperty(i32, env_codec)]
        type KaRadioPlayer = super::KaRadioPlayerRust;
    }

    // Pin<&mut T> is required because Qt objects must not move in memory once
    // constructed (Qt stores raw C++ pointers internally).
    unsafe extern "RustQt" {
        #[qinvokable]
        fn connect_stream(
            self: Pin<&mut KaRadioPlayer>,
            addr: &QString,
            source_ip: &QString,
            ssrc: &QString,
            port: u32,
            sample_rate: u32,
            channels: u32,
            codec: u32,
        );

        #[qinvokable]
        fn disconnect_stream(self: Pin<&mut KaRadioPlayer>);

        #[qinvokable]
        fn set_volume_slot(self: Pin<&mut KaRadioPlayer>, volume: f32);
    }
}

// ─── Slot implementations ────────────────────────────────────────────────────

impl ffi::KaRadioPlayer {
    // connect_stream is a QML invokable: each parameter maps to a separate
    // QML argument and cannot be collapsed into a struct at the API boundary.
    #[allow(clippy::too_many_arguments)]
    fn connect_stream(
        mut self: std::pin::Pin<&mut Self>,
        addr: &cxx_qt_lib::QString,
        source_ip: &cxx_qt_lib::QString,
        ssrc: &cxx_qt_lib::QString,
        port: u32,
        sample_rate: u32,
        channels: u32,
        codec: u32,
    ) {
        // Tear down any existing stream before starting a new one.
        self.as_mut().disconnect_stream();

        // Trim whitespace — QML TextFields can carry leading/trailing spaces.
        let addr_trimmed = addr.to_string();
        let addr_trimmed = addr_trimmed.trim();
        let src_trimmed = source_ip.to_string();
        let src_trimmed = src_trimmed.trim();
        let ssrc_trimmed = ssrc.to_string();
        let ssrc_trimmed = ssrc_trimmed.trim();

        info!(
            "connect_stream: group={addr_trimmed:?} source={src_trimmed:?} \
             ssrc={ssrc_trimmed:?} port={port} rate={sample_rate} ch={channels} codec={codec}"
        );

        // Resolve multicast group address (IP literal or hostname).
        let mc_addr: Ipv4Addr = match resolve_ipv4(addr_trimmed) {
            Ok(a) => a,
            Err(e) => {
                error!("Cannot resolve group address {addr_trimmed:?}: {e}");
                self.as_mut().set_status(cxx_qt_lib::QString::from(&format!(
                    "Error: cannot resolve group address — {e}"
                )));
                return;
            }
        };

        // Resolve optional IGMPv3 source address (IP literal or hostname).
        // An empty field means any-source (IGMPv2-style) join.
        let source_addr: Option<Ipv4Addr> = if src_trimmed.is_empty() {
            None
        } else {
            match resolve_ipv4(src_trimmed) {
                Ok(a) => Some(a),
                Err(e) => {
                    error!("Cannot resolve source address {src_trimmed:?}: {e}");
                    self.as_mut().set_status(cxx_qt_lib::QString::from(&format!(
                        "Error: cannot resolve source address — {e}"
                    )));
                    return;
                }
            }
        };

        // Parse optional SSRC filter.  Accepts "0x"-prefixed hex or plain decimal.
        let ssrc_filter: Option<u32> = if ssrc_trimmed.is_empty() {
            None
        } else {
            let result = if let Some(hex) = ssrc_trimmed
                .strip_prefix("0x")
                .or_else(|| ssrc_trimmed.strip_prefix("0X"))
            {
                u32::from_str_radix(hex, 16).map_err(|e| e.to_string())
            } else {
                ssrc_trimmed.parse::<u32>().map_err(|e| e.to_string())
            };
            match result {
                Ok(v) => Some(v),
                Err(e) => {
                    error!("Invalid SSRC {ssrc_trimmed:?}: {e}");
                    self.as_mut().set_status(cxx_qt_lib::QString::from(&format!(
                        "Error: invalid SSRC — {e}"
                    )));
                    return;
                }
            }
        };

        // Map ComboBox index (0 = L16, 1 = Opus) to the Codec enum.
        let codec = match codec {
            0 => Codec::L16,
            1 => Codec::Opus,
            n => {
                error!("Unknown codec index {n}");
                self.as_mut()
                    .set_status(cxx_qt_lib::QString::from("Error: unknown codec"));
                return;
            }
        };

        // Opus only supports five specific output sample rates (RFC 7587 §3).
        // Reject anything else immediately so the error surfaces in the UI
        // rather than silently crashing the receiver thread.
        if codec == Codec::Opus {
            const VALID_OPUS_RATES: &[u32] = &[8_000, 12_000, 16_000, 24_000, 48_000];
            if !VALID_OPUS_RATES.contains(&sample_rate) {
                error!(
                    "Invalid Opus sample rate {sample_rate}; must be one of {VALID_OPUS_RATES:?}"
                );
                self.as_mut().set_status(cxx_qt_lib::QString::from(
                    "Error: Opus requires 8000, 12000, 16000, 24000, or 48000 Hz",
                ));
                return;
            }
        }

        let port = port as u16;
        let channels = channels.min(255) as u8;

        // Clone the shared atomics so the background thread can access them
        // without a Mutex.  Arc::clone is a reference-count bump (cheap).
        let stop_flag = Arc::new(AtomicBool::new(false));
        let volume_atomic = Arc::clone(&self.rust().volume_atomic);
        let stop_clone = Arc::clone(&stop_flag);

        // Spawn the receiver thread.  `move` captures the Arc clones, not
        // the QObject itself, so there is no shared mutable state issue.
        let handle = std::thread::Builder::new()
            .name("ka9q-receiver".to_owned())
            .spawn(move || {
                if let Err(e) = run_receiver(ReceiverConfig {
                    mc_addr,
                    source_addr,
                    ssrc_filter,
                    port,
                    sample_rate,
                    channels,
                    codec,
                    stop_flag: stop_clone,
                    volume: volume_atomic,
                }) {
                    error!("Receiver thread error: {e:#}");
                }
                info!("Receiver thread exited");
            })
            .expect("spawn ka9q-receiver thread");

        // rust_mut() returns Pin<&mut KaRadioPlayerRust>.
        // KaRadioPlayerRust is Unpin (no PhantomPinned, all fields are Unpin),
        // so get_mut() gives us a plain &mut reference for field updates.
        {
            let rust = self.as_mut().rust_mut();
            let rust = rust.get_mut();
            rust.stop_flag = stop_flag;
            rust.recv_thread = Some(handle);
        }

        self.as_mut().set_connected(true);
        self.as_mut()
            .set_status(cxx_qt_lib::QString::from("Connected"));
        info!("Started receiver for {mc_addr}:{port}");
    }

    fn disconnect_stream(mut self: std::pin::Pin<&mut Self>) {
        if !self.connected() {
            return;
        }

        // Signal the receiver thread to stop.
        self.rust().stop_flag.store(true, Ordering::Relaxed);

        // Join the thread so PulseAudio resources are released before we
        // return (avoids double-open errors on a quick reconnect).
        let handle = {
            let rust = self.as_mut().rust_mut();
            rust.get_mut().recv_thread.take()
        };
        if let Some(h) = handle {
            let _ = h.join();
        }

        self.as_mut().set_connected(false);
        self.as_mut()
            .set_status(cxx_qt_lib::QString::from("Disconnected"));
        info!("Disconnected");
    }

    fn set_volume_slot(mut self: std::pin::Pin<&mut Self>, volume: f32) {
        let clamped = volume.clamp(0.0_f32, 1.0_f32);

        // Write to the atomic so the receiver thread picks it up on its very
        // next iteration — no lock needed, and no latency spike.
        self.rust()
            .volume_atomic
            .store(clamped.to_bits(), Ordering::Relaxed);

        // Update the Qt property so QML bindings stay in sync.
        self.as_mut().set_volume(clamped);
    }
}
