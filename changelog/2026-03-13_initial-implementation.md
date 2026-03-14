# ka9q-play — Initial Implementation

**Date:** 2026-03-13

## Summary

Initial working implementation of a Qt/QML desktop application that tunes into
a ka9q-radio multicast PCM stream and plays it back via PulseAudio.

## Architecture

```
┌─────────────────────────────────────┐
│  Qt main thread (QML event loop)    │
│   KaRadioPlayer QObject             │
│   └── connectStream / disconnect    │
│       Stream / setVolumeSlot         │
└──────────────┬──────────────────────┘
               │  Arc<AtomicBool> stop_flag
               │  Arc<AtomicU32>  volume
               ▼
┌─────────────────────────────────────┐
│  ka9q-receiver thread               │
│   socket2 UDP → multicast join      │
│   RTP header strip (RFC 3550)       │
│   volume scale (i16 BE PCM)         │
│   libpulse-simple write             │
└─────────────────────────────────────┘
```

## Files

| File | Purpose |
|------|---------|
| `src/main.rs` | Qt entry point: `QGuiApplication` + `QQmlApplicationEngine` |
| `src/bridge.rs` | cxx-qt bridge: declares `KaRadioPlayer` QObject, properties, invokables |
| `src/network.rs` | Multicast UDP receiver, RTP parser, PulseAudio playback |
| `qml/main.qml` | QtQuick Controls 2 UI (address, port, sample-rate, channels, volume) |
| `build.rs` | cxx-qt-build integration: C++ codegen + QML resource embedding |
| `Cargo.toml` | Dependencies |

## Dependencies

| Crate | Role |
|-------|------|
| `cxx-qt` 0.8 | Safe Qt/Rust interop |
| `cxx-qt-lib` 0.8 | Qt types (`QString`, `QUrl`, `QGuiApplication`, …) |
| `cxx-qt-build` 0.8 | Build-time C++ codegen + QML resource compiler |
| `libpulse-binding` 2 | PulseAudio playback |
| `libpulse-simple-binding` 2 | Simple synchronous PA stream API |
| `socket2` 0.5 | `SO_REUSEADDR` / `SO_REUSEPORT` + multicast group join |
| `anyhow` + `thiserror` 2 | Error handling |
| `tracing` + `tracing-subscriber` | Structured logging |

## Key Design Decisions

- **No Tokio.** Qt has its own event loop; a background OS thread is simpler
  and avoids async/await complexity in the Qt main thread.
- **Lock-free volume.** Volume is shared as `Arc<AtomicU32>` (storing
  `f32::to_bits()`), so the slider updates the receiver thread without
  blocking or taking a mutex.
- **100 ms read timeout.** Allows the receiver thread to check `stop_flag`
  frequently without busy-waiting.
- **RTP L16.** ka9q-radio encodes PCM as signed 16-bit big-endian (RFC 3551
  payload type 10/11).  PulseAudio's `S16BE` format matches directly.
- **cxx-qt 0.8** was chosen over 0.7 because 0.7.x had a build-system bug
  where `qmltyperegistrar` was not invoked, leaving a missing
  `qmltyperegistration.cpp` file.

## Usage

```bash
# Build
cargo build --release

# Run (RUST_LOG controls log verbosity)
RUST_LOG=info ./target/release/ka9q-play
```

Enter the multicast group address (e.g. `239.1.2.3`), port, sample rate, and
channel count in the UI, then press **Connect**.

## System Requirements

- Qt 6 development headers (`qt6-qtbase-devel`, `qt6-qtdeclarative-devel`)
- PulseAudio development headers (`pulseaudio-libs-devel`)
- CMake ≥ 3.24 (used by cxx-qt-build internally)
- Rust 1.75+
