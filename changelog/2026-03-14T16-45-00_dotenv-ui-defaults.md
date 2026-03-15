# .env-driven UI pre-population

**Date:** 2026-03-14T16:45:00

## Summary

All UI fields are now pre-populated from environment variables, which can be
set in a `.env` file at the project root.  This eliminates manual re-entry of
test stream parameters on every launch.

## New Environment Variables

| Variable | UI field | Default |
|----------|----------|---------|
| `KA9Q_GROUP` | Group address | _(empty)_ |
| `KA9Q_SOURCE` | Source IP | _(empty)_ |
| `KA9Q_SSRC` | SSRC filter | _(empty)_ |
| `KA9Q_PORT` | Port | `7355` |
| `KA9Q_RATE` | Rate (Hz) | `48000` |
| `KA9Q_CHANNELS` | Channels combo | `2` (Stereo, index 1) |
| `KA9Q_CODEC` | Codec combo | `l16` (L16, index 0) |

`KA9Q_CHANNELS` accepts `"1"` or `"2"`.
`KA9Q_CODEC` accepts `"l16"` or `"opus"` (case-insensitive).
Invalid or unrecognised values are silently ignored and the built-in default
is used instead.

## Usage

```bash
cp .env.example .env
# edit .env with your stream parameters
cargo run
```

## Changes

### `Cargo.toml`
- Added `dotenvy = "0.15"`.

### `src/main.rs`
- `dotenvy::dotenv().ok()` called at the top of `main`, before `QGuiApplication`
  is constructed, so env vars are available to all property initialisers.

### `src/bridge.rs`
- Added `env_group`, `env_source`, `env_ssrc`, `env_port`, `env_rate`
  (`QString`) and `env_channels`, `env_codec` (`i32`) fields to
  `KaRadioPlayerRust`.
- Each field is declared as `#[qproperty]` so QML can read it.
- `Default::default()` reads the env vars via `std::env::var()` (dotenvy has
  already populated the environment by this point).
- Added `env_qstring()` helper to reduce repetition.

### `qml/main.qml`
- Text fields bind `text: player.env_group` etc. for initial value.
- ComboBoxes bind `currentIndex: player.env_channels` / `player.env_codec`.
- **Note:** cxx-qt 0.8 exposes properties to QML using the exact Rust
  snake_case name (e.g. `env_group`, not `envGroup`).  Qt's usual camelCase
  convention does not apply here.

### `.env.example`
- New file documenting all variables with the values used for the test stream.

### `.gitignore`
- Added `.env` so local credentials are never committed.
