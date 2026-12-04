# capstan-stream

[![CI](https://github.com/z1d0v/capstan-stream/actions/workflows/ci.yml/badge.svg)](https://github.com/z1d0v/capstan-stream/actions/workflows/ci.yml)
[![License: MIT](https://img.shields.io/badge/license-MIT-blue.svg)](LICENSE)
[![Rust 2024](https://img.shields.io/badge/rust-2024%20edition-orange.svg)](Cargo.toml)
[![Version: 0.8.0](https://img.shields.io/badge/version-0.8.0-c5a059.svg)](Cargo.toml)

A standalone, native Rust Hi-Res streaming daemon, CLI, and 720×1280 portrait
GTK3/Cairo player for **TIDAL** and **Qobuz** on Linux and
[Capstan](https://github.com/z1d0v/capstan) (for the Sony Walkman NW-WM1AM2 / NW-WM1ZM2).

## Features

- **Pure-Rust lossless decoding:** Demuxes and decodes TIDAL Hi-Res fMP4/DASH
  FLAC and Qobuz direct 24-bit/192 kHz FLAC, AAC, Ogg Vorbis, and MP3 using
  `symphonia` and `rustls` — zero FFmpeg, GStreamer, or OpenSSL.
- **Bit-perfect ALSA & DSP handoff:** Outputs stereo PCM at the track's exact
  sample rate directly to ALSA, or pipes `S32_LE` through `capstan-dsp`. Pauses
  MPD cleanly before opening the DAC and wakes Capstan's DAC from standby.
- **Portrait touch UI (`capstan-stream-ui`):** 4-tab GTK3/Cairo interface
  (`Player`, `Sound`, `Search`, `Library`) with ambient cover glow, 2-column
  album grid, cover swipe gestures, pull-to-refresh, inline queue editing, and
  live Capstan theme integration (Midnight Gold fallback on desktop Linux).
- **Stream-only & credential-safe:** Bring your own official credentials — zero
  bundled API secrets, zero brand logos, zero DRM circumvention, and never
  writes decrypted audio tracks to disk.

## Install

### Arch Linux

```bash
cd packaging && makepkg -si
```

### From Source

Requires Rust 1.85+ (`cargo`), `alsa-lib` headers, and (optional, for the
portrait UI) Python 3 with `gtk3`, `python-gobject`, and `python-cairo`.

```bash
cargo build --release
```

## Quick Start

### TIDAL (OAuth 2.0 PKCE + OpenAPI v2)

1. Register an app at <https://developer.tidal.com/dashboard> with Redirect URI
   `http://127.0.0.1:8765/callback` and save credentials in
   `~/.config/capstan-stream/tidal.toml` (`chmod 600`; or use `TIDAL_*` env vars):
   ```toml
   client_id = '<your-client-id>'
   client_secret = '<your-client-secret>'
   redirect_uri = 'http://127.0.0.1:8765/callback'
   ```
2. Sign in (add `--no-browser` for headless devices, or `--device` for v1 device flow):
   ```bash
   capstan-stream tidal login --no-browser
   ```
3. Search and play:
   ```bash
   capstan-stream tidal search "Pink Floyd Time"
   capstan-stream tidal play <TRACK_ID> --quality hi-res --output alsa --device default
   ```

### Qobuz (24-bit / 192 kHz Direct FLAC)

1. Save your official Qobuz credentials in `~/.config/capstan-stream/qobuz.toml`
   (`chmod 600`; or set `QOBUZ_APP_ID` / `QOBUZ_APP_SECRET`):
   ```toml
   app_id = '<app-id>'
   app_secret = '<app-secret>'
   ```
2. Sign in and play:
   ```bash
   capstan-stream qobuz login --email you@example.com
   capstan-stream qobuz search "Miles Davis Kind of Blue"
   capstan-stream qobuz play <TRACK_ID> --quality hi-res --output auto
   ```

### Daemon & Portrait UI

```bash
systemctl --user enable --now capstan-stream    # or: capstan-stream daemon --output auto
./ui/capstan-stream-ui
```

## Configuration & Runtime Paths

| Data | Default Path | Override |
| --- | --- | --- |
| Provider config & sessions (`0600`) | `~/.config/capstan-stream/` (fallback `/etc/capstan-stream/`) | `XDG_CONFIG_HOME`, `--config-dir` |
| Stream settings & display names (`0600`) | `~/.local/state/capstan-stream/` | `XDG_STATE_HOME`, `CAPSTAN_STREAM_STATE_DIR` |
| Browse snapshot cache (`0600`) | `~/.cache/capstan-stream/browse-<svc>.json` | `XDG_CACHE_HOME` |
| Status JSON, cover art & socket (`0600`) | `$XDG_RUNTIME_DIR/capstan-stream/` | `--run-dir` |
| Suspend hold while playing | `/run/capstan/playback.d/capstan-stream` | — |

See [docs/INTEGRATION.md](docs/INTEGRATION.md) for the full daemon JSON RPC and
Capstan integration contract.

## Testing

```bash
cargo test --locked
python3 -m unittest discover -s ui/tests -v
```

## Status

`capstan-stream` **v0.8.0** supports **Linux** (desktop and Capstan ARM64):

- **Working:** TIDAL OAuth 2.0 PKCE + v2 API (search, playlists, albums,
  favorites, DASH/BTS FLAC + seeking), Qobuz REST 0.2 (24/192 direct FLAC +
  seeking), bit-perfect ALSA & `capstan-dsp` output, MPD/DAC handoff, queue
  management, disk-cached browse snapshots, and the 4-tab GTK3/Cairo UI.
- **Not yet:** Gapless cross-track pre-buffering, Qobuz OAuth flow, and
  editing saved favorites from inside the UI.

## Contributing & License

Contributions are welcome — see [CONTRIBUTING.md](CONTRIBUTING.md),
[SECURITY.md](SECURITY.md), and [CHANGELOG.md](CHANGELOG.md).

Copyright (c) 2026 Capstan contributors. Licensed under the [MIT License](LICENSE).

*`capstan-stream` is an independent open-source project with no affiliation
with, endorsement by, or sponsorship from Sony Group Corporation, TIDAL, or
Qobuz. "Sony", "Walkman", "NW-WM1AM2", "NW-WM1ZM2", "DSEE Ultimate", and
"DC Phase Linearizer" are trademarks of Sony Group Corporation. "TIDAL" and
"Qobuz" are trademarks of their respective owners.*
