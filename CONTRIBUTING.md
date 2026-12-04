# Contributing to capstan-stream

Thanks for your interest in contributing to `capstan-stream`!

## Ground Rules

- **No hardcoded credentials or secrets:** Never commit API keys, client IDs,
  client secrets, OAuth tokens, refresh tokens, or session files. All provider
  credentials must remain user-supplied (`~/.config/capstan-stream/`).
- **Stream-only & DRM-free:** `capstan-stream` is an unofficial, stream-only
  client for paying subscribers. Do not add track ripping/downloading or DRM
  circumvention.
- **No third-party brand assets:** Do not commit official TIDAL, Qobuz, or Sony
  logos or trademarks.
- **Preserve Capstan boundaries:** `capstan-stream` interacts with Capstan
  solely through the generic interfaces documented in
  [docs/INTEGRATION.md](docs/INTEGRATION.md). Keep standalone desktop Linux
  functioning without Capstan packages installed.

## Development Setup

Requirements:
- Rust 1.85+ (`cargo`, `rustfmt`, `clippy`)
- `alsa-lib` development headers (`alsa-lib` on Arch, `libasound2-dev` on Debian/Ubuntu)
- For the portrait UI: Python 3 with `gtk3`, `python-gobject`, and `python-cairo`

## Before Opening a Pull Request

Run the full local verification suite:

```bash
# Rust formatting, lints, and tests
cargo fmt --check
cargo clippy --all-targets -- -D warnings
cargo test --locked

# Portrait UI unit tests
python3 -m unittest discover -s ui/tests -v
```

If you edit `packaging/build-aarch64.sh`, also run `shellcheck packaging/build-aarch64.sh`.

## Coding Style

- Include an SPDX header (`// SPDX-License-Identifier: MIT` or
  `# SPDX-License-Identifier: MIT`) at the top of new source files.
- Use `rustfmt` defaults for Rust code and keep `clippy --all-targets` warning-free.
- Keep all test fixtures synthetic (no real user IDs, tokens, or personal data).
- Keep error messages returned over `stream.sock` or written to `stream.json`
  free of secrets, URL query strings, and upstream account metadata (route
  through `src/redact.rs`).

## License

By contributing, you agree that your contributions will be licensed under the
[MIT License](LICENSE).
