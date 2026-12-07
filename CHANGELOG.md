# Changelog

All notable changes to `capstan-stream` are documented in this file.
Format follows [Keep a Changelog](https://keepachangelog.com/en/1.1.0/).

## [0.9.0-rc.1] - 2026-12-07

### Changed
- **Pure-Rust headless streaming daemon & CLI:** Retired the standalone Python/GTK3
  `capstan-stream-ui` app now that Capstan 0.9.0 integrates Streaming mode directly
  into the unified `capstan-player-ui` (eliminating duplicate UI code, GTK3/Python
  dependencies, and separate app cold-start overhead).

## [0.8.1] - 2026-12-07

### Added
- **Live spectrum tap (`LevelsTapSink`):** Non-blocking `44.1 kHz s16le` stereo
  feed to `$XDG_RUNTIME_DIR/capstan-levels.tap` (zero cost when `capstan-levels`
  is inactive), powering the live Spectrum page during streaming playback.
- **Full library-player UI parity (`capstan-stream-ui`):** Matched
  `capstan-player-ui` across cover stage (`624×624` sharp artwork), status-bar
  clearance (`PLAYER_ROW_Y = 104`), symmetrical top-right Queue icon (`≡`),
  clean `2 px` seek bar with `-remaining` countdown, pure 3-button transport
  (Stop moved to the Queue header), horizontal cover ↔ live Spectrum swipe with
  pagination dots, pixel-matched floating mini-player, `220×220` album header
  with `Play` + `Shuffle` pills, modern grouped-card Sound tab with Vinyl
  Processor and `Equalizer & full DSP controls ›` jump, and translucent touch
  press wash.
- **Native `aarch64` CI build:** Added an `ubuntu-24.04-arm` job to CI that
  builds and uploads the stripped `capstan-stream` binary artifact on every push.

### Fixed
- **Stream-to-library MPD handoff:** Starting local MPD playback now stops any
  active *or* paused stream (`stop_for_local_mpd`) and clears `stream.json` so
  the local player and mini-player immediately take over.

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
