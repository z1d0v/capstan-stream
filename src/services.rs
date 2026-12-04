// SPDX-License-Identifier: MIT
//! Per-service sign-in / offline state for the `{"cmd":"services"}` daemon call.
//!
//! The reply carries booleans and a fixed error code only: never a token, refresh token, app secret, user id,
//! email, session-file path or upstream error text. Evaluating it reads two small local session files (bounded size,
//! no network), so the daemon answers in well under 10 ms.

use std::collections::BTreeMap;
use std::fs;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::time::UNIX_EPOCH;

use serde::Serialize;

use crate::error::StreamError;
use crate::provider::ServiceId;

/// Session files larger than this are treated as not signed in (they are a few hundred bytes).
const MAX_SESSION_BYTES: u64 = 64 * 1024;

/// The only error values the call may return.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ServiceErrorCode {
    AuthExpired,
    Network,
    Unavailable,
    Config,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub struct ServiceState {
    pub signed_in: bool,
    pub offline: bool,
    pub error: Option<ServiceErrorCode>,
}

#[derive(Debug, Serialize)]
pub struct ServicesReply {
    pub ok: bool,
    pub services: BTreeMap<&'static str, ServiceState>,
    pub services_rev: u64,
}

pub type Snapshot = BTreeMap<&'static str, ServiceState>;

pub const SERVICES: [ServiceId; 2] = [ServiceId::Tidal, ServiceId::Qobuz];

pub fn key(svc: ServiceId) -> &'static str {
    match svc {
        ServiceId::Tidal => "tidal",
        ServiceId::Qobuz => "qobuz",
    }
}

pub fn session_file(svc: ServiceId) -> &'static str {
    match svc {
        ServiceId::Tidal => "tidal-session.json",
        ServiceId::Qobuz => "qobuz-session.json",
    }
}

fn token_field(svc: ServiceId) -> &'static str {
    match svc {
        ServiceId::Tidal => "access_token",
        ServiceId::Qobuz => "user_auth_token",
    }
}

/// What the session file says, read locally. `fingerprint` (size, mtime ns) lets an `auth_expired` mark expire as
/// soon as a new login rewrites the file.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct SessionProbe {
    pub signed_in: bool,
    pub fingerprint: Option<(u64, u128)>,
}

/// Same rule the UI used to apply: the session file parses and its token field is a non-empty string.
/// The token value itself is never copied out of this function.
pub fn probe_session(config_dir: &Path, svc: ServiceId) -> SessionProbe {
    let path: PathBuf = config_dir.join(session_file(svc));
    let Ok(meta) = fs::metadata(&path) else {
        return SessionProbe::default();
    };
    let mtime = meta
        .modified()
        .ok()
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let fingerprint = Some((meta.len(), mtime));
    if !meta.is_file() || meta.len() > MAX_SESSION_BYTES {
        return SessionProbe {
            signed_in: false,
            fingerprint,
        };
    }
    let mut text = String::new();
    let ok = fs::File::open(&path)
        .and_then(|f| f.take(MAX_SESSION_BYTES).read_to_string(&mut text))
        .is_ok();
    let signed_in = ok
        && serde_json::from_str::<serde_json::Value>(&text)
            .ok()
            .and_then(|v| {
                v.get(token_field(svc))
                    .and_then(|t| t.as_str())
                    .map(|t| !t.trim().is_empty())
            })
            .unwrap_or(false);
    SessionProbe {
        signed_in,
        fingerprint,
    }
}

/// What the daemon learned from its own API / stream calls.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Health {
    /// Last call failed on connect, DNS or timeout. Cleared by the next success.
    pub offline: bool,
    /// Last call failed for a non-network reason we can name (unavailable / config).
    pub error: Option<ServiceErrorCode>,
    /// A refresh or API call said the session needs a new login; valid while the session file is unchanged.
    pub auth_expired_for: Option<Option<(u64, u128)>>,
}

fn is_network_error(err: &StreamError) -> bool {
    if matches!(err, StreamError::Network(_)) {
        return true;
    }
    if !matches!(
        err,
        StreamError::Http(_) | StreamError::Auth(_) | StreamError::Io(_)
    ) {
        return false;
    }
    let lower = err.to_string().to_ascii_lowercase();
    [
        "dns failed",
        "connection failed",
        "connection reset",
        "connection refused",
        "network error",
        "network is unreachable",
        "proxy connect failed",
        "timed out",
        "unexpected eof",
        "tls",
    ]
    .iter()
    .any(|m| lower.contains(m))
}

fn is_auth_expired_http(msg: &str) -> bool {
    if msg.contains("HTTP 401") {
        return true;
    }
    if msg.contains("HTTP 403") {
        let lower = msg.to_ascii_lowercase();
        return [
            "session",
            "token",
            "expired",
            "unauthorized",
            "invalid_grant",
            "invalid credentials",
            "authentication",
            "not authenticated",
            "not logged in",
            "login",
        ]
        .iter()
        .any(|m| lower.contains(m));
    }
    false
}

/// True when an error indicates a single track is permanently unavailable/unstreamable
/// (removed, geo-blocked, restricted, preview-only, or encrypted/unsupported manifest),
/// as opposed to a service-wide outage, expired session, network failure, or DAC/output error.
pub fn is_track_unavailable(err: &StreamError) -> bool {
    if is_network_error(err) {
        return false;
    }
    match err {
        StreamError::Manifest(_) => true,
        StreamError::Http(m) => {
            if is_auth_expired_http(m) {
                return false;
            }
            // Never treat 5xx server outages or 429 rate limits as per-track unavailability.
            if m.contains("HTTP 5") || m.contains("HTTP 429") {
                return false;
            }
            if m.contains("HTTP 404")
                || m.contains("HTTP 410")
                || m.contains("HTTP 451")
                || m.contains("HTTP 403")
            {
                return true;
            }
            let lower = m.to_ascii_lowercase();
            [
                "not available",
                "unavailable in",
                "track unavailable",
                "geo-block",
                "geoblock",
                "geo block",
                "region",
                "preview",
                "not ready for playback",
                "not streamable",
                "no playable",
                "not entitled",
                "restricted",
            ]
            .iter()
            .any(|marker| lower.contains(marker))
        }
        _ => false,
    }
}

/// Map an error from a service call to a fixed code. Only the error *kind* and well-known transport markers are
/// looked at; the text is never stored or returned.
pub fn classify(err: &StreamError) -> Option<ServiceErrorCode> {
    if is_network_error(err) {
        return Some(ServiceErrorCode::Network);
    }
    match err {
        StreamError::Network(_) => Some(ServiceErrorCode::Network),
        StreamError::Auth(_) => Some(ServiceErrorCode::AuthExpired),
        StreamError::Http(m) if is_auth_expired_http(m) => Some(ServiceErrorCode::AuthExpired),
        // Per-track unavailability (404/410/451/track-level 403/geo-block/unstreamable manifest)
        // does not mean the service itself is down or signed out.
        _ if is_track_unavailable(err) => None,
        StreamError::Http(_) | StreamError::Manifest(_) => Some(ServiceErrorCode::Unavailable),
        StreamError::Config(_) => Some(ServiceErrorCode::Config),
        // Decode / output / busy / local I/O / JSON: not about the service's reachability or sign-in.
        _ => None,
    }
}

impl Health {
    pub fn record_ok(&mut self) {
        *self = Health::default();
    }

    pub fn record_err(&mut self, code: Option<ServiceErrorCode>, probe: &SessionProbe) {
        match code {
            Some(ServiceErrorCode::Network) => {
                self.offline = true;
                self.error = Some(ServiceErrorCode::Network);
            }
            Some(ServiceErrorCode::AuthExpired) => {
                self.offline = false;
                self.error = None;
                self.auth_expired_for = Some(probe.fingerprint);
            }
            Some(c) => {
                self.offline = false;
                self.error = Some(c);
            }
            None => {}
        }
    }
}

/// Combine the file probe and the daemon's health into the public state.
pub fn state(probe: &SessionProbe, health: &Health) -> ServiceState {
    let expired = probe.signed_in && health.auth_expired_for == Some(probe.fingerprint);
    if expired {
        return ServiceState {
            signed_in: false,
            offline: false,
            error: Some(ServiceErrorCode::AuthExpired),
        };
    }
    if !probe.signed_in {
        let error = match health.error {
            Some(ServiceErrorCode::Config) => Some(ServiceErrorCode::Config),
            _ => None,
        };
        return ServiceState {
            signed_in: false,
            offline: false,
            error,
        };
    }
    ServiceState {
        signed_in: true,
        offline: health.offline,
        error: health.error,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{SystemTime, UNIX_EPOCH};

    fn tmpdir(tag: &str) -> PathBuf {
        let n = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let d = std::env::temp_dir().join(format!(
            "capstan-stream-svc-test-{tag}-{}-{n}",
            std::process::id()
        ));
        fs::create_dir_all(&d).unwrap();
        d
    }

    #[test]
    fn probe_rules() {
        let d = tmpdir("probe");
        assert!(!probe_session(&d, ServiceId::Tidal).signed_in, "no file");
        fs::write(
            d.join("tidal-session.json"),
            r#"{"access_token":"FAKE-TOKEN","user_id":42}"#,
        )
        .unwrap();
        assert!(probe_session(&d, ServiceId::Tidal).signed_in);
        fs::write(d.join("tidal-session.json"), r#"{"access_token":"  "}"#).unwrap();
        assert!(
            !probe_session(&d, ServiceId::Tidal).signed_in,
            "blank token"
        );
        fs::write(d.join("tidal-session.json"), "{not json").unwrap();
        assert!(!probe_session(&d, ServiceId::Tidal).signed_in, "bad json");
        fs::write(d.join("qobuz-session.json"), r#"{"access_token":"x"}"#).unwrap();
        assert!(
            !probe_session(&d, ServiceId::Qobuz).signed_in,
            "qobuz uses user_auth_token"
        );
        fs::write(
            d.join("qobuz-session.json"),
            r#"{"user_auth_token":"FAKE-Q"}"#,
        )
        .unwrap();
        assert!(probe_session(&d, ServiceId::Qobuz).signed_in);
        fs::write(
            d.join("qobuz-session.json"),
            vec![b' '; (MAX_SESSION_BYTES + 1) as usize],
        )
        .unwrap();
        assert!(!probe_session(&d, ServiceId::Qobuz).signed_in, "oversized");
        let _ = fs::remove_dir_all(&d);
    }

    #[test]
    fn classify_codes() {
        use ServiceErrorCode::*;
        let http = |s: &str| StreamError::Http(s.into());
        assert_eq!(
            classify(&http("https://api.example/: Dns Failed: resolve")),
            Some(Network)
        );
        assert_eq!(
            classify(&http("https://api.example/: Connection Failed: refused")),
            Some(Network)
        );
        assert_eq!(
            classify(&http("x: Network Error: timed out reading response")),
            Some(Network)
        );
        assert_eq!(
            classify(&StreamError::Auth(
                "token refresh failed: x: Dns Failed".into()
            )),
            Some(Network)
        );
        assert_eq!(
            classify(&StreamError::Auth("token refresh failed: HTTP 400".into())),
            Some(AuthExpired)
        );
        assert_eq!(
            classify(&http(
                "HTTP 401: {\"userMessage\":\"secret upstream text\"}"
            )),
            Some(AuthExpired)
        );
        assert_eq!(
            classify(&http("HTTP 403: session expired")),
            Some(AuthExpired)
        );
        assert_eq!(
            classify(&http("HTTP 403: invalid token")),
            Some(AuthExpired)
        );
        assert_eq!(classify(&http("HTTP 503")), Some(Unavailable));
        assert_eq!(
            classify(&http("HTTP 500: internal error")),
            Some(Unavailable)
        );
        assert_eq!(
            classify(&http("HTTP 429: too many requests")),
            Some(Unavailable)
        );
        assert_eq!(
            classify(&StreamError::Config("missing tidal.toml".into())),
            Some(Config)
        );
        assert_eq!(classify(&StreamError::Busy("dac".into())), None);
        assert_eq!(classify(&StreamError::Decode("bad frame".into())), None);
        assert_eq!(classify(&StreamError::Output("ALSA failed".into())), None);
    }

    #[test]
    fn track_unavailable_classification_separates_per_track_from_service_errors() {
        use ServiceErrorCode::*;
        let http = |s: &str| StreamError::Http(s.into());

        // Per-track permanent unavailability: classify -> None, is_track_unavailable -> true
        for err in [
            http("playbackinfopostpaywall failed: HTTP 404: Asset not found"),
            http("HTTP 410 Gone"),
            http("HTTP 451 Unavailable For Legal Reasons"),
            http("HTTP 403: Track is geo-blocked in this territory"),
            http("HTTP 403 Forbidden"),
            http("Qobuz returned a 30 s preview only — check subscription or region"),
            http("track is not available for streaming"),
            StreamError::Manifest("encrypted BTS streams (OLD_AES) are not supported".into()),
            StreamError::Manifest("DASH MPD contains no supported audio representation".into()),
        ] {
            assert_eq!(
                classify(&err),
                None,
                "per-track error should not mark service unavailable: {err}"
            );
            assert!(
                is_track_unavailable(&err),
                "expected per-track unavailable: {err}"
            );
        }

        // Auth, network, server outages, config, DAC/decode: NEVER per-track unavailable
        for (err, expected) in [
            (http("HTTP 401: expired"), Some(AuthExpired)),
            (http("HTTP 403: session expired"), Some(AuthExpired)),
            (
                StreamError::Auth("token refresh failed: HTTP 400".into()),
                Some(AuthExpired),
            ),
            (StreamError::Network("timed out".into()), Some(Network)),
            (http("https://api.example/: Dns Failed"), Some(Network)),
            (http("HTTP 503 Service Unavailable"), Some(Unavailable)),
            (http("HTTP 500: track not available"), Some(Unavailable)),
            (http("HTTP 429 Too Many Requests"), Some(Unavailable)),
            (StreamError::Config("missing config".into()), Some(Config)),
            (StreamError::Busy("hw:0".into()), None),
            (StreamError::Output("ALSA prepare failed".into()), None),
            (StreamError::Decode("corrupt frame".into()), None),
        ] {
            assert_eq!(classify(&err), expected, "unexpected classify for: {err}");
            assert!(
                !is_track_unavailable(&err),
                "must not be per-track unavailable: {err}"
            );
        }
    }

    #[test]
    fn state_rules() {
        let d = tmpdir("state");
        fs::write(d.join("tidal-session.json"), r#"{"access_token":"FAKE"}"#).unwrap();
        let p = probe_session(&d, ServiceId::Tidal);
        let mut h = Health::default();
        assert_eq!(
            state(&p, &h),
            ServiceState {
                signed_in: true,
                offline: false,
                error: None
            }
        );
        h.record_err(Some(ServiceErrorCode::Network), &p);
        assert_eq!(
            state(&p, &h),
            ServiceState {
                signed_in: true,
                offline: true,
                error: Some(ServiceErrorCode::Network)
            }
        );
        h.record_ok();
        assert!(!state(&p, &h).offline, "cleared on success");
        h.record_err(Some(ServiceErrorCode::AuthExpired), &p);
        assert_eq!(
            state(&p, &h),
            ServiceState {
                signed_in: false,
                offline: false,
                error: Some(ServiceErrorCode::AuthExpired)
            }
        );
        // A new login rewrites the file: the expired mark no longer applies.
        std::thread::sleep(std::time::Duration::from_millis(5));
        fs::write(
            d.join("tidal-session.json"),
            r#"{"access_token":"FAKE-NEW-LOGIN"}"#,
        )
        .unwrap();
        let p2 = probe_session(&d, ServiceId::Tidal);
        assert_eq!(
            state(&p2, &h),
            ServiceState {
                signed_in: true,
                offline: false,
                error: None
            }
        );
        // Offline is false when not signed in.
        let none = SessionProbe::default();
        let off = Health {
            offline: true,
            error: Some(ServiceErrorCode::Network),
            auth_expired_for: None,
        };
        assert_eq!(
            state(&none, &off),
            ServiceState {
                signed_in: false,
                offline: false,
                error: None
            }
        );
        let _ = fs::remove_dir_all(&d);
    }

    #[test]
    fn reply_shape_has_no_secrets() {
        let d = tmpdir("shape");
        fs::write(
            d.join("tidal-session.json"),
            r#"{"access_token":"FAKE-SECRET-TOKEN","refresh_token":"FAKE-REFRESH","user_id":987654,"country_code":"PT"}"#,
        )
        .unwrap();
        let mut services = BTreeMap::new();
        for svc in SERVICES {
            services.insert(key(svc), state(&probe_session(&d, svc), &Health::default()));
        }
        let out = serde_json::to_string(&ServicesReply {
            ok: true,
            services,
            services_rev: 3,
        })
        .unwrap();
        assert_eq!(
            out,
            r#"{"ok":true,"services":{"qobuz":{"signed_in":false,"offline":false,"error":null},"tidal":{"signed_in":true,"offline":false,"error":null}},"services_rev":3}"#
        );
        for leak in ["FAKE", "987654", "PT", "session", "/"] {
            assert!(!out.contains(leak), "reply leaks {leak}");
        }
        let _ = fs::remove_dir_all(&d);
    }
}
