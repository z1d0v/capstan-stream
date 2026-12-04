# Changelog

All notable changes to `capstan-stream` are documented in this file.
Format follows [Keep a Changelog](https://keepachangelog.com/en/1.1.0/).

## [0.8.0] - 2026-12-04

Initial public release of `capstan-stream`, version-aligned with Capstan 0.8.0.

### Added
- **Pure-Rust Hi-Res streaming engine:** HTTP prefetch ring buffer with 2 MiB
  bounded backpressure, shared `ureq` connection pool, HTTP Range & MPEG-DASH
  (`SegmentTemplate` / `SegmentTimeline`) seeking, `symphonia` lossless
  decoding (FLAC, AAC, Vorbis, MP3, ALAC, Opus, PCM), bit-perfect ALSA output,
  and `capstan-dsp` `S32_LE` pipe integration.
- **TIDAL & Qobuz providers:** Official TIDAL OAuth 2.0 PKCE + OpenAPI v2
  (search, playlists, albums, favorites, artwork, Hi-Res FLAC, plus v1
  device-code fallback) and Qobuz REST 0.2 (MD5-signed `getFileUrl`, automatic
  `24/192 → 24/96 → 16/44.1 → MP3` fallback) with zero bundled credentials.
- **Daemon & Capstan integration:** `EBUSY`-safe MPD pause/DAC handoff,
  `audio.sock` DAC standby wake, `/run/capstan/playback.d/` suspend hold,
  `services` / `account` / `login_start` / `settings` / `seek` / queue JSON
  RPCs over `stream.sock`, per-service quality, independent stream DSEE toggle,
  and URL/query error redaction (`redact.rs`).
- **4-tab portrait GTK3/Cairo UI (`capstan-stream-ui`):** `Player`, `Sound`,
  `Search`, and `Library` tabs with ambient cover glow, 2-column album grid,
  cover-art swipe gestures, pull-to-refresh, inline queue editing, persistent
  mini-player, disk-cached browse snapshots, kinetic scrolling, and live
  Capstan theme & edge-gesture integration.
- **Packaging & CI:** Standalone Arch `PKGBUILD` (`capstan-ui` optional),
  systemd user unit, desktop entry, GitHub Actions CI (`fmt`, `clippy`, Rust
  tests, `ruff`, UI tests, `shellcheck`, `gitleaks`), and 158 automated tests.

### Fixed
- **TIDAL v2 favorites & stream integrity:** Fixed v2 user collection
  relationship hydration, added `Content-Length`/`Content-Range` truncation
  detection with Range resume, and guarded against unintended 30-second
  `PREVIEW` manifests.
- **Playback stability:** Classified per-track unavailability separately from
  service/auth errors with a consecutive-skip cap, eliminated intermediate
  `active=false` `stream.json` flicker across track switches, and lowered
  screen-off wakeups with ~250 ms ALSA periods.

## [0.1.0] - 2026-11-29

### Added
- Initial internal prototype of the standalone Rust streaming daemon, CLI, and
  portrait UI for TIDAL and Qobuz.
