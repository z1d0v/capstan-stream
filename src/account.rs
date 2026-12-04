// SPDX-License-Identifier: MIT
//! In-app sign-in, sign-out and the "Signed in as" name, over stream.sock.
//!
//! What crosses the socket: per-service signed-in state, the account's display name, the device code and its URL
//! while a TIDAL device login waits, and fixed error codes. Never a token, refresh token, app secret, user id,
//! password, session-file path or upstream error text. The one secret a client sends *in* is Qobuz's
//! `password_md5` (Qobuz has no device flow); it is used for one `user/login` call and dropped: never stored,
//! logged or echoed. Only the resulting session token is saved, by the daemon, in its own `0600` session file.
//!
//! Display names are cached in `accounts.json` in the state directory (`0600`), keyed to the session file's size
//! and mtime, so a login from the CLI (a new session file) fetches a fresh name.

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::time::Instant;

use serde::{Deserialize, Deserializer, Serialize, Serializer};

use crate::error::{Result, StreamError};
use crate::services::{ServiceErrorCode, ServiceState, SessionProbe};

/// A secret string from a request: deserialises like a plain string, but never prints. `Serialize` exists only so
/// `send_request` clients can send it.
#[derive(Clone, Default, PartialEq, Eq)]
pub struct Secret(String);

impl Secret {
    pub fn new(s: impl Into<String>) -> Self {
        Secret(s.into())
    }
    pub fn expose(&self) -> &str {
        &self.0
    }
}

impl std::fmt::Debug for Secret {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Secret([redacted])")
    }
}

impl Serialize for Secret {
    fn serialize<S: Serializer>(&self, s: S) -> std::result::Result<S::Ok, S::Error> {
        s.serialize_str(&self.0)
    }
}

impl<'de> Deserialize<'de> for Secret {
    fn deserialize<D: Deserializer<'de>>(d: D) -> std::result::Result<Self, D::Error> {
        String::deserialize(d).map(Secret)
    }
}

/// `password_md5` must be the 32-char hex MD5 of the password (what Qobuz's `user/login` takes).
pub fn valid_md5_hex(s: &str) -> bool {
    s.len() == 32 && s.bytes().all(|b| b.is_ascii_hexdigit())
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum LoginPhase {
    /// Asking TIDAL for a device code.
    Starting,
    /// Code shown; waiting for the user to approve it on another device.
    Waiting,
    /// Qobuz: the e-mail + password call is in flight.
    SigningIn,
    SignedIn,
    Failed,
    Cancelled,
}

impl LoginPhase {
    pub fn in_progress(self) -> bool {
        matches!(
            self,
            LoginPhase::Starting | LoginPhase::Waiting | LoginPhase::SigningIn
        )
    }
}

/// Why a login ended without a session. Fixed values only.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum LoginError {
    /// The device code ran out before it was approved.
    Expired,
    /// The user declined on the approval page.
    Denied,
    /// Wrong e-mail or password (Qobuz), or the service refused the login.
    Auth,
    Network,
    Unavailable,
    Config,
}

pub fn login_error_for(err: &StreamError) -> LoginError {
    match crate::services::classify(err) {
        Some(ServiceErrorCode::Network) => LoginError::Network,
        Some(ServiceErrorCode::Config) => LoginError::Config,
        Some(ServiceErrorCode::AuthExpired) => LoginError::Auth,
        _ => LoginError::Unavailable,
    }
}

/// One service's login attempt, as the daemon holds it.
#[derive(Debug, Clone)]
pub struct LoginSlot {
    /// Bumped on every start / cancel / sign-out; a worker thread whose generation is stale stops.
    pub generation: u64,
    pub phase: LoginPhase,
    pub user_code: Option<String>,
    pub verification_uri: Option<String>,
    pub verification_uri_complete: Option<String>,
    pub deadline: Option<Instant>,
    pub error: Option<LoginError>,
}

impl LoginSlot {
    pub fn new(generation: u64, phase: LoginPhase) -> Self {
        LoginSlot {
            generation,
            phase,
            user_code: None,
            verification_uri: None,
            verification_uri_complete: None,
            deadline: None,
            error: None,
        }
    }

    pub fn view(&self) -> LoginView {
        let waiting = self.phase == LoginPhase::Waiting;
        LoginView {
            state: self.phase,
            user_code: self.user_code.clone().filter(|_| waiting),
            verification_uri: self.verification_uri.clone().filter(|_| waiting),
            verification_uri_complete: self.verification_uri_complete.clone().filter(|_| waiting),
            expires_in: self
                .deadline
                .filter(|_| waiting)
                .map(|d| d.saturating_duration_since(Instant::now()).as_secs()),
            error: self.error,
        }
    }
}

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct LoginView {
    pub state: LoginPhase,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub user_code: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub verification_uri: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub verification_uri_complete: Option<String>,
    /// Seconds left on the device code.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub expires_in: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<LoginError>,
}

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct AccountView {
    pub signed_in: bool,
    pub offline: bool,
    pub error: Option<ServiceErrorCode>,
    /// "Signed in as ...": TIDAL's username (usually the e-mail) or Qobuz's display name. Null while unknown.
    pub display_name: Option<String>,
    /// The current or last in-app login, null if none since the daemon started (or since sign-out).
    pub login: Option<LoginView>,
}

impl AccountView {
    pub fn new(
        state: ServiceState,
        display_name: Option<String>,
        login: Option<LoginView>,
    ) -> Self {
        AccountView {
            signed_in: state.signed_in,
            offline: state.offline,
            error: state.error,
            display_name: display_name.filter(|_| state.signed_in),
            login,
        }
    }
}

#[derive(Debug, Serialize)]
pub struct AccountReply {
    pub ok: bool,
    pub accounts: BTreeMap<&'static str, AccountView>,
    pub services_rev: u64,
    pub account_rev: u64,
}

/// accounts.json: `{"tidal":{"display_name":"...","session":"<size>-<mtime_ns>"}}`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct NameEntry {
    pub display_name: Option<String>,
    pub session: String,
}

pub type Names = BTreeMap<String, NameEntry>;

pub fn session_tag(p: &SessionProbe) -> Option<String> {
    p.fingerprint.map(|(size, mtime)| format!("{size}-{mtime}"))
}

pub fn names_path(state_dir: &Path) -> PathBuf {
    state_dir.join("accounts.json")
}

pub fn load_names(state_dir: &Path) -> Names {
    fs::read_to_string(names_path(state_dir))
        .ok()
        .and_then(|t| serde_json::from_str(&t).ok())
        .unwrap_or_default()
}

pub fn save_names(state_dir: &Path, names: &Names) -> Result<()> {
    let body = serde_json::to_string_pretty(names)? + "\n";
    crate::tidal::write_secret_file(&names_path(state_dir), &body)
}

/// The cached name, if it belongs to the session file as it is now.
pub fn cached_name<'a>(names: &'a Names, key: &str, probe: &SessionProbe) -> Option<&'a NameEntry> {
    let tag = session_tag(probe)?;
    names.get(key).filter(|e| e.session == tag)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    #[test]
    fn secret_never_prints() {
        let s: Secret = serde_json::from_str("\"FAKE-not-a-password\"").unwrap();
        assert_eq!(s.expose(), "FAKE-not-a-password");
        assert!(!format!("{s:?}").contains("FAKE"));
    }

    #[test]
    fn md5_shape() {
        assert!(valid_md5_hex("0123456789abcdef0123456789ABCDEF"));
        assert!(!valid_md5_hex("hunter2"));
        assert!(!valid_md5_hex("0123456789abcdef0123456789abcdeg"));
    }

    #[test]
    fn view_shows_code_only_while_waiting() {
        let mut s = LoginSlot::new(1, LoginPhase::Waiting);
        s.user_code = Some("ABCDE".into());
        s.verification_uri = Some("link.example/".into());
        s.deadline = Some(Instant::now() + std::time::Duration::from_secs(300));
        let v = s.view();
        assert_eq!(v.user_code.as_deref(), Some("ABCDE"));
        assert!(v.expires_in.unwrap() > 290);
        s.phase = LoginPhase::SignedIn;
        let v = serde_json::to_value(s.view()).unwrap();
        assert_eq!(v, serde_json::json!({"state": "signed_in"}));
    }

    #[test]
    fn names_round_trip_0600_and_follow_the_session_file() {
        let n = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let d =
            std::env::temp_dir().join(format!("capstan-stream-names-{}-{n}", std::process::id()));
        let mut names = Names::new();
        names.insert(
            "tidal".into(),
            NameEntry {
                display_name: Some("listener@example.com".into()),
                session: "10-5".into(),
            },
        );
        save_names(&d, &names).unwrap();
        assert_eq!(
            fs::metadata(names_path(&d)).unwrap().permissions().mode() & 0o777,
            0o600
        );
        let back = load_names(&d);
        assert_eq!(back, names);
        let same = SessionProbe {
            signed_in: true,
            fingerprint: Some((10, 5)),
        };
        let newer = SessionProbe {
            signed_in: true,
            fingerprint: Some((10, 6)),
        };
        assert!(cached_name(&back, "tidal", &same).is_some());
        assert!(
            cached_name(&back, "tidal", &newer).is_none(),
            "a new session file: name is stale"
        );
        let _ = fs::remove_dir_all(&d);
    }
}
