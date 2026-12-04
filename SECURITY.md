# Security Policy

## Supported Versions

Security fixes are applied to the latest `0.8.x` release on `main`.

## Reporting a Vulnerability

Please **do not** open a public GitHub issue for security vulnerabilities —
especially anything involving credential handling, session files, socket
permissions, or secret redaction.

Instead, report vulnerabilities privately via GitHub Security Advisories:
<https://github.com/z1d0v/capstan-stream/security/advisories/new>

Include:
- A description of the issue and its impact
- Steps to reproduce or a proof of concept
- Any suggested mitigation or patch

We will acknowledge receipt and work with you on a coordinated fix and release.

## Security Design Expectations

`capstan-stream` maintains the following invariants (bugs violating any of these
are treated as security issues):

- Credentials and session files under `~/.config/capstan-stream/` and account
  caches under `~/.local/state/capstan-stream/` are written atomically with
  mode `0600`.
- The control socket (`$XDG_RUNTIME_DIR/capstan-stream/stream.sock`) is `0600`
  and never returns tokens, refresh tokens, app secrets, passwords, or raw
  upstream error bodies.
- `stream.json` and RPC replies strip URL query parameters and `countryCode`
  values via `src/redact.rs`.
- `capstan-stream-ui` never reads `~/.config/capstan-stream/` directly; it
  queries the daemon over `stream.sock`.
- Qobuz `password_md5` submitted via `login_start` is used for a single login
  request and immediately discarded (never stored, logged, or echoed).
