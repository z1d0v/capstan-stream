// SPDX-License-Identifier: MIT
use std::collections::HashMap;
use std::fs;
use std::io::{BufRead, BufReader, Write};
use std::net::TcpListener;
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use base64::Engine;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::error::{Result, StreamError};
use crate::tidal::{TidalClient, format_ureq_err};

static TMP_SEQ: AtomicU64 = AtomicU64::new(0);

/// Process-wide lock serializing TIDAL OAuth2 token refreshes so concurrent 401s
/// or expiry checks never issue duplicate `refresh_token` grants or falsely mark
/// the account as `auth_expired` when another thread has already rotated the token.
static TIDAL_REFRESH_LOCK: Mutex<()> = Mutex::new(());

/// Atomically write sensitive JSON (session/account) with `0600` from creation and a unique temp name.
pub(crate) fn write_secret_file(path: &Path, data: &str) -> Result<()> {
    if let Some(parent) = path.parent() {
        if !parent.exists() {
            fs::create_dir_all(parent)?;
            let _ = fs::set_permissions(parent, fs::Permissions::from_mode(0o700));
        }
    }
    let seq = TMP_SEQ.fetch_add(1, Ordering::Relaxed);
    let name = path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("secret");
    let tmp = path.with_file_name(format!(".{name}.{}.{seq}.tmp", std::process::id()));
    let mut f = fs::OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .mode(0o600)
        .open(&tmp)?;
    f.write_all(data.as_bytes())?;
    f.sync_all()?;
    drop(f);
    fs::rename(&tmp, path)?;
    Ok(())
}

pub(crate) const DEFAULT_LOGIN_BASE: &str = "https://login.tidal.com";
pub(crate) const DEFAULT_AUTH_BASE: &str = "https://auth.tidal.com/v1/oauth2";
pub(crate) const DEFAULT_API_V1_BASE: &str = "https://api.tidal.com/v1";
pub(crate) const DEFAULT_API_V2_BASE: &str = "https://openapi.tidal.com/v2";
pub(crate) const DEFAULT_REDIRECT_URI: &str = "http://127.0.0.1:8765/callback";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum ApiMode {
    /// Official TIDAL Developer Platform (`openapi.tidal.com/v2` + OAuth2 PKCE).
    V2,
    /// Legacy v1 (`api.tidal.com/v1` + OAuth2 device code).
    V1,
}

/// User-supplied TIDAL OAuth app config (kept strictly out of git).
/// Loaded from `$XDG_CONFIG_HOME/capstan-stream/tidal.toml` (or `~/.config/capstan-stream/tidal.toml`)
/// with environment overrides `TIDAL_CLIENT_ID`, `TIDAL_CLIENT_SECRET`, `TIDAL_REDIRECT_URI`.
#[derive(Debug, Clone, Deserialize)]
pub struct TidalAppConfig {
    pub client_id: String,
    #[serde(default)]
    pub client_secret: String,
    #[serde(default)]
    pub redirect_uri: Option<String>,
    #[serde(default)]
    pub api_mode: Option<ApiMode>,
    #[serde(default)]
    pub scope: Option<String>,
    #[serde(default = "default_login_base")]
    pub login_base: String,
    #[serde(default = "default_auth_base")]
    pub auth_base: String,
    #[serde(default = "default_api_v1_base")]
    pub api_base: String,
    #[serde(default = "default_api_v2_base")]
    pub openapi_base: String,
}

impl TidalAppConfig {
    pub fn effective_mode(&self) -> ApiMode {
        if let Some(m) = self.api_mode {
            return m;
        }
        if self
            .redirect_uri
            .as_deref()
            .is_some_and(|s| !s.trim().is_empty())
        {
            ApiMode::V2
        } else {
            ApiMode::V1
        }
    }

    pub fn effective_redirect_uri(&self) -> &str {
        self.redirect_uri
            .as_deref()
            .filter(|s| !s.trim().is_empty())
            .unwrap_or(DEFAULT_REDIRECT_URI)
    }

    pub fn effective_scope(&self) -> &str {
        if let Some(ref s) = self.scope {
            if !s.trim().is_empty() {
                return s.as_str();
            }
        }
        match self.effective_mode() {
            ApiMode::V2 => {
                "user.read collection.read playlists.read search.read entitlements.read playback"
            }
            ApiMode::V1 => "r_usr+w_usr+w_sub",
        }
    }
}

fn default_login_base() -> String {
    DEFAULT_LOGIN_BASE.to_string()
}

fn default_auth_base() -> String {
    DEFAULT_AUTH_BASE.to_string()
}

fn default_api_v1_base() -> String {
    DEFAULT_API_V1_BASE.to_string()
}

fn default_api_v2_base() -> String {
    DEFAULT_API_V2_BASE.to_string()
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TidalSession {
    pub access_token: String,
    pub refresh_token: Option<String>,
    pub token_type: String,
    pub expires_at: u64,
    pub user_id: Option<u64>,
    pub country_code: String,
    #[serde(default)]
    pub api_mode: Option<ApiMode>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct DeviceAuthResponse {
    #[serde(rename = "deviceCode")]
    pub device_code: String,
    #[serde(rename = "userCode")]
    pub user_code: String,
    #[serde(rename = "verificationUri")]
    pub verification_uri: String,
    #[serde(rename = "verificationUriComplete")]
    pub verification_uri_complete: String,
    #[serde(rename = "expiresIn")]
    pub expires_in: u64,
    pub interval: u64,
}

/// One step of the device-code poll.
#[derive(Debug)]
pub enum DevicePoll {
    Pending,
    SlowDown,
    Expired,
    Denied,
    Done(Box<TidalSession>),
}

#[derive(Debug, Clone)]
pub struct PkceChallenge {
    pub code_verifier: String,
    pub code_challenge: String,
    pub state: String,
    pub authorize_url: String,
    pub redirect_uri: String,
}

#[derive(Debug, Deserialize)]
struct TokenResponse {
    access_token: String,
    refresh_token: Option<String>,
    token_type: Option<String>,
    expires_in: u64,
    user: Option<TokenUser>,
    user_id: Option<u64>,
}

#[derive(Debug, Deserialize)]
struct TokenUser {
    #[serde(rename = "userId")]
    user_id: Option<u64>,
    #[serde(rename = "countryCode")]
    country_code: Option<String>,
}

pub fn config_dir() -> PathBuf {
    if let Ok(xdg) = std::env::var("XDG_CONFIG_HOME") {
        if !xdg.trim().is_empty() {
            return PathBuf::from(xdg).join("capstan-stream");
        }
    }
    let home = std::env::var("HOME").unwrap_or_else(|_| "/tmp".to_string());
    PathBuf::from(home).join(".config").join("capstan-stream")
}

pub fn load_app_config(dir: Option<&Path>) -> Result<TidalAppConfig> {
    let base = dir.map(PathBuf::from).unwrap_or_else(config_dir);
    let user_path = base.join("tidal.toml");
    let etc_path = PathBuf::from("/etc/capstan-stream/tidal.toml");
    let path = if user_path.is_file() {
        user_path.clone()
    } else if dir.is_none() && etc_path.is_file() {
        etc_path
    } else {
        user_path.clone()
    };

    let mut cfg = if path.is_file() {
        let text = fs::read_to_string(&path)?;
        toml::from_str::<TidalAppConfig>(&text)
            .map_err(|e| StreamError::Config(format!("{}: {e}", path.display())))?
    } else {
        TidalAppConfig {
            client_id: String::new(),
            client_secret: String::new(),
            redirect_uri: None,
            api_mode: None,
            scope: None,
            login_base: default_login_base(),
            auth_base: default_auth_base(),
            api_base: default_api_v1_base(),
            openapi_base: default_api_v2_base(),
        }
    };

    if let Ok(v) = std::env::var("TIDAL_CLIENT_ID") {
        if !v.trim().is_empty() {
            cfg.client_id = v.trim().to_string();
        }
    }
    if let Ok(v) = std::env::var("TIDAL_CLIENT_SECRET") {
        if !v.trim().is_empty() {
            cfg.client_secret = v.trim().to_string();
        }
    }
    if let Ok(v) = std::env::var("TIDAL_REDIRECT_URI") {
        if !v.trim().is_empty() {
            cfg.redirect_uri = Some(v.trim().to_string());
        }
    }
    if let Ok(v) = std::env::var("TIDAL_API_BASE") {
        if !v.trim().is_empty() {
            cfg.api_base = v.trim().trim_end_matches('/').to_string();
        }
    }
    if let Ok(v) = std::env::var("TIDAL_OPENAPI_BASE") {
        if !v.trim().is_empty() {
            cfg.openapi_base = v.trim().trim_end_matches('/').to_string();
        }
    }
    if let Ok(v) = std::env::var("TIDAL_AUTH_BASE") {
        if !v.trim().is_empty() {
            cfg.auth_base = v.trim().trim_end_matches('/').to_string();
        }
    }

    if cfg.client_id.trim().is_empty() {
        return Err(StreamError::Config(format!(
            "TIDAL client_id not configured. Set TIDAL_CLIENT_ID or create {}",
            path.display()
        )));
    }
    if cfg.effective_mode() == ApiMode::V1 && cfg.client_secret.trim().is_empty() {
        return Err(StreamError::Config(format!(
            "TIDAL v1 device login requires client_secret in {}",
            path.display()
        )));
    }
    Ok(cfg)
}

impl TidalClient {
    /// Build an OAuth 2.0 Authorization Code + PKCE (S256) challenge for `developer.tidal.com` apps.
    pub fn begin_pkce_login(&self) -> Result<PkceChallenge> {
        let verifier = random_urlsafe(48)?;
        let digest = Sha256::digest(verifier.as_bytes());
        let challenge = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(digest);
        let state = random_urlsafe(24)?;
        let redirect = self.app.effective_redirect_uri().to_string();
        let scope = self.app.effective_scope();

        let authorize_url = format!(
            "{}/authorize?response_type=code&client_id={}&redirect_uri={}&scope={}&code_challenge={}&code_challenge_method=S256&state={}",
            self.app.login_base.trim_end_matches('/'),
            url_encode(&self.app.client_id),
            url_encode(&redirect),
            url_encode(scope),
            url_encode(&challenge),
            url_encode(&state),
        );

        Ok(PkceChallenge {
            code_verifier: verifier,
            code_challenge: challenge,
            state,
            authorize_url,
            redirect_uri: redirect,
        })
    }

    /// Wait for the OAuth 2.0 redirect on the loopback host:port parsed from `challenge.redirect_uri`,
    /// validate `state`, and exchange `code` + `code_verifier` for tokens.
    pub fn complete_pkce_login_via_loopback(
        &mut self,
        challenge: &PkceChallenge,
    ) -> Result<TidalSession> {
        let bind_addr = parse_loopback_bind(&challenge.redirect_uri)?;
        let listener = TcpListener::bind(&bind_addr)
            .map_err(|e| StreamError::Auth(format!("cannot bind callback {bind_addr}: {e}")))?;

        let (mut sock, params) = loop {
            let (mut sock, _) = listener
                .accept()
                .map_err(|e| StreamError::Auth(format!("callback accept failed: {e}")))?;
            let mut reader = BufReader::new(sock.try_clone()?);
            let mut req_line = String::new();
            if reader.read_line(&mut req_line).unwrap_or(0) == 0 {
                continue;
            }
            let target = req_line.split_whitespace().nth(1).unwrap_or("/");
            if target.starts_with("/favicon.ico") {
                let _ = write_html_response(&mut sock, "404 Not Found", "");
                continue;
            }
            let query = target.split_once('?').map(|(_, q)| q).unwrap_or("");
            let params = parse_query(query);
            if params.is_empty() {
                let _ = write_html_response(
                    &mut sock,
                    "400 Bad Request",
                    "Waiting for OAuth callback.",
                );
                continue;
            }
            break (sock, params);
        };

        let code = match validate_pkce_callback(&params, &challenge.state) {
            Ok(code) => code,
            Err(err) => {
                let _ = write_html_response(
                    &mut sock,
                    "400 Bad Request",
                    "TIDAL login callback rejected (missing or mismatched state). Please open the latest login link.",
                );
                return Err(err);
            }
        };

        let session = self.exchange_pkce_code(challenge, &code)?;
        let _ = write_html_response(
            &mut sock,
            "200 OK",
            "Signed in to TIDAL for Capstan! You can close this browser tab.",
        );
        Ok(session)
    }

    /// Exchange an OAuth 2.0 PKCE authorization code for access + refresh tokens and persist (`0600`).
    pub fn exchange_pkce_code(
        &mut self,
        challenge: &PkceChallenge,
        code: &str,
    ) -> Result<TidalSession> {
        let url = format!("{}/token", self.app.auth_base.trim_end_matches('/'));
        let mut form: Vec<(&str, &str)> = vec![
            ("grant_type", "authorization_code"),
            ("client_id", self.app.client_id.as_str()),
            ("code", code),
            ("redirect_uri", challenge.redirect_uri.as_str()),
            ("code_verifier", challenge.code_verifier.as_str()),
        ];
        if !self.app.client_secret.trim().is_empty() {
            form.push(("client_secret", self.app.client_secret.as_str()));
        }

        let resp = self.agent.post(&url).send_form(&form).map_err(|e| {
            StreamError::Auth(format!(
                "PKCE token exchange failed: {}",
                format_ureq_err(e)
            ))
        })?;
        let tok: TokenResponse = resp
            .into_json()
            .map_err(|e| StreamError::Auth(format!("bad PKCE token JSON: {e}")))?;

        let mut session = TidalSession {
            access_token: tok.access_token,
            refresh_token: tok.refresh_token,
            token_type: tok.token_type.unwrap_or_else(|| "Bearer".into()),
            expires_at: now_secs() + tok.expires_in,
            user_id: tok
                .user_id
                .or_else(|| tok.user.as_ref().and_then(|u| u.user_id)),
            country_code: tok
                .user
                .and_then(|u| u.country_code)
                .unwrap_or_else(|| "US".into()),
            api_mode: Some(ApiMode::V2),
        };

        // Best-effort lookup of the user's real countryCode on /v2/users/me
        if let Ok((uid, cc)) = self.fetch_v2_me(&session) {
            if uid.is_some() {
                session.user_id = uid;
            }
            if let Some(c) = cc {
                session.country_code = c;
            }
        }

        self.save_session(&session)?;
        self.session = Some(session.clone());
        Ok(session)
    }

    fn fetch_v2_me(&self, sess: &TidalSession) -> Result<(Option<u64>, Option<String>)> {
        let url = format!("{}/users/me", self.app.openapi_base.trim_end_matches('/'));
        let resp = self
            .agent
            .get(&url)
            .set(
                "Authorization",
                &format!("{} {}", sess.token_type, sess.access_token),
            )
            .set("Accept", "application/vnd.api+json")
            .call()
            .map_err(|e| StreamError::Http(format_ureq_err(e)))?;
        let v: serde_json::Value = resp
            .into_json()
            .map_err(|e| StreamError::Http(format!("bad /users/me JSON: {e}")))?;
        let uid = v
            .pointer("/data/id")
            .and_then(|x| x.as_str())
            .and_then(|s| s.parse::<u64>().ok());
        let cc = v
            .pointer("/data/attributes/country")
            .and_then(|x| x.as_str())
            .map(|s| s.to_string());
        Ok((uid, cc))
    }

    /// Step 1 of OAuth 2.0 Device Code login (v1): returns the code & URL to approve on a phone.
    pub fn start_device_login(&self) -> Result<DeviceAuthResponse> {
        let url = format!(
            "{}/device_authorization",
            self.app.auth_base.trim_end_matches('/')
        );
        let resp = self
            .agent
            .post(&url)
            .send_form(&[
                ("client_id", self.app.client_id.as_str()),
                ("scope", self.app.effective_scope()),
            ])
            .map_err(|e| {
                StreamError::Auth(format!(
                    "device_authorization failed: {}",
                    format_ureq_err(e)
                ))
            })?;
        let auth: DeviceAuthResponse = resp
            .into_json()
            .map_err(|e| StreamError::Auth(format!("bad device_authorization JSON: {e}")))?;
        Ok(auth)
    }

    /// Step 2 of OAuth 2.0 Device Code login (v1): poll until approved or expired, then persist (`0600`).
    pub fn poll_device_login(&mut self, auth: &DeviceAuthResponse) -> Result<TidalSession> {
        let deadline = now_secs() + auth.expires_in;
        let interval = Duration::from_secs(auth.interval.max(2));
        loop {
            if now_secs() >= deadline {
                return Err(StreamError::Auth("device login timed out".into()));
            }
            match self.poll_device_login_once(auth)? {
                DevicePoll::Done(session) => return Ok(*session),
                DevicePoll::Pending => std::thread::sleep(interval),
                DevicePoll::SlowDown => std::thread::sleep(interval + Duration::from_secs(2)),
                DevicePoll::Expired => {
                    return Err(StreamError::Auth("device login timed out".into()));
                }
                DevicePoll::Denied => {
                    return Err(StreamError::Auth("device login was declined".into()));
                }
            }
        }
    }

    /// One token request of the device flow. On approval the session is saved (`0600`) before this returns.
    /// Never returns the upstream body for the expected outcomes, so a caller can report a fixed code.
    pub fn poll_device_login_once(&mut self, auth: &DeviceAuthResponse) -> Result<DevicePoll> {
        let url = format!("{}/token", self.app.auth_base.trim_end_matches('/'));
        let res = self.agent.post(&url).send_form(&[
            ("client_id", self.app.client_id.as_str()),
            ("client_secret", self.app.client_secret.as_str()),
            ("device_code", auth.device_code.as_str()),
            ("grant_type", "urn:ietf:params:oauth:grant-type:device_code"),
            ("scope", self.app.effective_scope()),
        ]);
        match res {
            Ok(resp) => {
                let tok: TokenResponse = resp
                    .into_json()
                    .map_err(|e| StreamError::Auth(format!("bad token JSON: {e}")))?;
                let session = TidalSession {
                    access_token: tok.access_token,
                    refresh_token: tok.refresh_token,
                    token_type: tok.token_type.unwrap_or_else(|| "Bearer".into()),
                    expires_at: now_secs() + tok.expires_in,
                    user_id: tok.user.as_ref().and_then(|u| u.user_id).or(tok.user_id),
                    country_code: tok
                        .user
                        .and_then(|u| u.country_code)
                        .unwrap_or_else(|| "US".into()),
                    api_mode: Some(ApiMode::V1),
                };
                self.save_session(&session)?;
                self.session = Some(session.clone());
                Ok(DevicePoll::Done(Box::new(session)))
            }
            Err(ureq::Error::Status(400, resp)) => {
                let body = resp.into_string().unwrap_or_default();
                if body.contains("authorization_pending") {
                    Ok(DevicePoll::Pending)
                } else if body.contains("slow_down") {
                    Ok(DevicePoll::SlowDown)
                } else if body.contains("expired_token") {
                    Ok(DevicePoll::Expired)
                } else if body.contains("access_denied") {
                    Ok(DevicePoll::Denied)
                } else {
                    Err(StreamError::Auth(format!("token poll rejected: {body}")))
                }
            }
            Err(e) => Err(StreamError::Auth(format!(
                "token poll failed: {}",
                format_ureq_err(e)
            ))),
        }
    }

    pub fn ensure_valid_session(&mut self) -> Result<TidalSession> {
        let sess = self.session.clone().ok_or_else(|| {
            StreamError::Auth("not logged in — sign in via Settings -> Streaming".into())
        })?;
        if now_secs() + 60 < sess.expires_at {
            return Ok(sess);
        }
        self.refresh_session_locked(Some(&sess.access_token), true)
    }

    /// Force an OAuth2 `refresh_token` grant regardless of local clock/`expires_at` (used on expiry or HTTP 401).
    ///
    /// Serialized across the process via [`TIDAL_REFRESH_LOCK`]: if another thread already refreshed
    /// and persisted a newer `access_token` on disk, this adopts the fresh session immediately
    /// without issuing a duplicate refresh call.
    pub fn force_refresh_session(&mut self) -> Result<TidalSession> {
        let failed = self.session.as_ref().map(|s| s.access_token.clone());
        self.refresh_session_locked(failed.as_deref(), false)
    }

    pub(crate) fn refresh_after_401(&mut self, failed_access_token: &str) -> Result<TidalSession> {
        self.refresh_session_locked(Some(failed_access_token), false)
    }

    fn read_persisted_session(&self) -> Option<TidalSession> {
        if !self.session_path.is_file() {
            return None;
        }
        let text = fs::read_to_string(&self.session_path).ok()?;
        serde_json::from_str::<TidalSession>(&text).ok()
    }

    fn refresh_session_locked(
        &mut self,
        failed_access_token: Option<&str>,
        allow_unexpired_adopt: bool,
    ) -> Result<TidalSession> {
        let _guard = TIDAL_REFRESH_LOCK.lock().unwrap_or_else(|e| e.into_inner());

        // Re-read the persisted session under the lock: another thread may have just refreshed.
        let disk_sess = self.read_persisted_session();
        if let Some(ref disk) = disk_sess {
            if !disk.access_token.is_empty() {
                if failed_access_token.is_some_and(|failed| disk.access_token != failed) {
                    self.session = Some(disk.clone());
                    return Ok(disk.clone());
                }
                if allow_unexpired_adopt && now_secs() + 60 < disk.expires_at {
                    self.session = Some(disk.clone());
                    return Ok(disk.clone());
                }
            }
        }

        let sess = disk_sess.or_else(|| self.session.clone()).ok_or_else(|| {
            StreamError::Auth("not logged in — sign in via Settings -> Streaming".into())
        })?;
        let refresh = sess.refresh_token.as_deref().ok_or_else(|| {
            StreamError::Auth("session expired and no refresh_token available".into())
        })?;
        let url = format!("{}/token", self.app.auth_base.trim_end_matches('/'));
        let mut form: Vec<(&str, &str)> = vec![
            ("client_id", self.app.client_id.as_str()),
            ("refresh_token", refresh),
            ("grant_type", "refresh_token"),
        ];
        if !self.app.client_secret.trim().is_empty() {
            form.push(("client_secret", self.app.client_secret.as_str()));
        }
        let resp = self.agent.post(&url).send_form(&form).map_err(|e| {
            StreamError::Auth(format!("token refresh failed: {}", format_ureq_err(e)))
        })?;
        let tok: TokenResponse = resp
            .into_json()
            .map_err(|e| StreamError::Auth(format!("bad refresh token JSON: {e}")))?;
        let updated = TidalSession {
            access_token: tok.access_token,
            refresh_token: tok.refresh_token.or(sess.refresh_token),
            token_type: tok.token_type.unwrap_or(sess.token_type),
            expires_at: now_secs() + tok.expires_in,
            user_id: tok
                .user
                .as_ref()
                .and_then(|u| u.user_id)
                .or(tok.user_id)
                .or(sess.user_id),
            country_code: tok
                .user
                .and_then(|u| u.country_code)
                .filter(|c| !c.trim().is_empty())
                .unwrap_or(sess.country_code),
            api_mode: sess.api_mode,
        };
        self.save_session(&updated)?;
        self.session = Some(updated.clone());
        Ok(updated)
    }

    pub(crate) fn with_auth_retry<T, F>(&mut self, mut f: F) -> Result<T>
    where
        F: FnMut(&Self, &TidalSession) -> Result<T>,
    {
        let sess = self.ensure_valid_session()?;
        match f(self, &sess) {
            Ok(v) => Ok(v),
            Err(err) if is_http_401(&err) && sess.refresh_token.is_some() => {
                let refreshed = self.refresh_after_401(&sess.access_token)?;
                f(self, &refreshed)
            }
            Err(err) => Err(err),
        }
    }

    pub fn save_session(&self, session: &TidalSession) -> Result<()> {
        let data = serde_json::to_string_pretty(session)?;
        write_secret_file(&self.session_path, &data)
    }
}

fn is_http_401(err: &StreamError) -> bool {
    matches!(err, StreamError::Http(m) if m.contains("HTTP 401"))
}

fn random_urlsafe(bytes_len: usize) -> Result<String> {
    let mut buf = vec![0u8; bytes_len];
    getrandom::getrandom(&mut buf).map_err(|e| StreamError::Auth(format!("CSPRNG failed: {e}")))?;
    Ok(base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(buf))
}

fn url_encode(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for b in s.bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                out.push(b as char);
            }
            _ => out.push_str(&format!("%{b:02X}")),
        }
    }
    out
}

fn url_decode(s: &str) -> String {
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            if let Ok(val) = u8::from_str_radix(&s[i + 1..i + 3], 16) {
                out.push(val);
                i += 3;
                continue;
            }
        } else if bytes[i] == b'+' {
            out.push(b' ');
            i += 1;
            continue;
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn parse_query(q: &str) -> HashMap<String, String> {
    let mut map = HashMap::new();
    for pair in q.split('&') {
        if let Some((k, v)) = pair.split_once('=') {
            map.insert(url_decode(k), url_decode(v));
        }
    }
    map
}

fn parse_loopback_bind(redirect_uri: &str) -> Result<String> {
    let rest = redirect_uri
        .strip_prefix("http://")
        .ok_or_else(|| StreamError::Config("redirect_uri must start with http://127.0.0.1:<port>/... or http://localhost:<port>/...".into()))?;
    let host_port = rest.split('/').next().unwrap_or("");
    let normalized = host_port.replacen("localhost", "127.0.0.1", 1);
    if !normalized.starts_with("127.0.0.1:") {
        return Err(StreamError::Config(format!(
            "loopback redirect_uri must target 127.0.0.1:<port> or localhost:<port> (got {redirect_uri})"
        )));
    }
    Ok(normalized)
}

fn write_html_response(
    sock: &mut std::net::TcpStream,
    status: &str,
    msg: &str,
) -> std::io::Result<()> {
    let body = format!(
        "<!doctype html><html><body style=\"font-family:sans-serif;background:#111;color:#d4af37;padding:2rem\"><h2>Capstan Stream</h2><p>{msg}</p></body></html>"
    );
    let resp = format!(
        "HTTP/1.1 {status}\r\nContent-Type: text/html; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
    sock.write_all(resp.as_bytes())?;
    sock.flush()
}

fn now_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

fn ct_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (&x, &y) in a.iter().zip(b.iter()) {
        diff |= x ^ y;
    }
    diff == 0
}

/// Strictly validate an OAuth 2.0 authorization-code callback query:
/// requires a non-empty `state` matching `expected_state` (RFC 6749 §10.12 CSRF protection)
/// and a non-empty `code`.
fn validate_pkce_callback(
    params: &HashMap<String, String>,
    expected_state: &str,
) -> Result<String> {
    if let Some(err) = params.get("error") {
        let desc = params.get("error_description").cloned().unwrap_or_default();
        return Err(StreamError::Auth(format!(
            "TIDAL authorization error: {err} ({desc})"
        )));
    }
    let got_state = params
        .get("state")
        .map(String::as_str)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| StreamError::Auth("missing OAuth state parameter on callback".into()))?;
    if expected_state.is_empty() || !ct_eq(got_state.as_bytes(), expected_state.as_bytes()) {
        return Err(StreamError::Auth("OAuth state mismatch on callback".into()));
    }
    params
        .get("code")
        .filter(|c| !c.trim().is_empty())
        .cloned()
        .ok_or_else(|| StreamError::Auth("missing ?code= in OAuth callback".into()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Read;
    use std::sync::atomic::AtomicUsize;
    use std::sync::{Arc, Barrier};

    #[test]
    fn pkce_challenge_uses_s256_and_valid_loopback_bind() {
        let app = TidalAppConfig {
            client_id: "my-dev-app".into(),
            client_secret: String::new(),
            redirect_uri: Some("http://localhost:8765/callback".into()),
            api_mode: Some(ApiMode::V2),
            scope: None,
            login_base: DEFAULT_LOGIN_BASE.into(),
            auth_base: DEFAULT_AUTH_BASE.into(),
            api_base: DEFAULT_API_V1_BASE.into(),
            openapi_base: DEFAULT_API_V2_BASE.into(),
        };
        let client = TidalClient::new(app, None).unwrap();
        let ch = client.begin_pkce_login().unwrap();
        assert!(ch.authorize_url.contains("code_challenge_method=S256"));
        assert!(ch.authorize_url.contains("client_id=my-dev-app"));
        assert_eq!(
            parse_loopback_bind(&ch.redirect_uri).unwrap(),
            "127.0.0.1:8765"
        );
    }

    #[test]
    fn pkce_callback_strictly_enforces_oauth_state() {
        let mut p = HashMap::new();
        p.insert("code".into(), "auth-code-123".into());
        assert!(validate_pkce_callback(&p, "expected-state-xyz").is_err());

        p.insert("state".into(), String::new());
        assert!(validate_pkce_callback(&p, "expected-state-xyz").is_err());

        p.insert("state".into(), "wrong-state-abc".into());
        assert!(validate_pkce_callback(&p, "expected-state-xyz").is_err());

        p.insert("state".into(), "expected-state-xyz".into());
        assert_eq!(
            validate_pkce_callback(&p, "expected-state-xyz").unwrap(),
            "auth-code-123"
        );

        p.insert("code".into(), "   ".into());
        assert!(validate_pkce_callback(&p, "expected-state-xyz").is_err());

        let mut err_p = HashMap::new();
        err_p.insert("error".into(), "access_denied".into());
        err_p.insert("error_description".into(), "user declined".into());
        assert!(validate_pkce_callback(&err_p, "expected-state-xyz").is_err());
    }

    #[test]
    fn pkce_loopback_rejects_callback_missing_state() {
        let probe = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = probe.local_addr().unwrap().port();
        drop(probe);

        let app = TidalAppConfig {
            client_id: "my-dev-app".into(),
            client_secret: String::new(),
            redirect_uri: Some(format!("http://127.0.0.1:{port}/callback")),
            api_mode: Some(ApiMode::V2),
            scope: None,
            login_base: DEFAULT_LOGIN_BASE.into(),
            auth_base: DEFAULT_AUTH_BASE.into(),
            api_base: DEFAULT_API_V1_BASE.into(),
            openapi_base: DEFAULT_API_V2_BASE.into(),
        };
        let mut client = TidalClient::new(app, None).unwrap();
        let ch = client.begin_pkce_login().unwrap();

        let sender = std::thread::spawn(move || {
            for _ in 0..40 {
                if let Ok(mut stream) = std::net::TcpStream::connect(("127.0.0.1", port)) {
                    let _ = stream.write_all(
                        b"GET /callback?code=forged-code HTTP/1.1\r\nHost: 127.0.0.1\r\n\r\n",
                    );
                    let _ = stream.flush();
                    let mut resp = String::new();
                    let _ = stream.read_to_string(&mut resp);
                    return resp;
                }
                std::thread::sleep(Duration::from_millis(10));
            }
            String::new()
        });

        let res = client.complete_pkce_login_via_loopback(&ch);
        let http_resp = sender.join().unwrap();
        assert!(
            res.is_err(),
            "loopback callback without state must be rejected"
        );
        assert!(
            http_resp.contains("400 Bad Request"),
            "expected 400 response, got: {http_resp}"
        );
    }

    #[test]
    fn concurrent_401_refresh_serializes_and_adopts_fresh_token_without_duplicate_refresh() {
        let n = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let tmp = std::env::temp_dir().join(format!(
            "capstan-tidal-refresh-lock-{}-{n}",
            std::process::id()
        ));
        fs::create_dir_all(&tmp).unwrap();

        let far = now_secs() + 3600;
        let initial = TidalSession {
            access_token: "stale-tok-1".into(),
            refresh_token: Some("one-shot-refresh-1".into()),
            token_type: "Bearer".into(),
            expires_at: far,
            user_id: Some(7),
            country_code: "US".into(),
            api_mode: Some(ApiMode::V1),
        };
        write_secret_file(
            &tmp.join("tidal-session.json"),
            &serde_json::to_string_pretty(&initial).unwrap(),
        )
        .unwrap();

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let refresh_calls = Arc::new(AtomicUsize::new(0));
        let refresh_srv = Arc::clone(&refresh_calls);

        // Expect 2 initial 401s + 1 refresh + 2 retried 200s = 5 requests.
        let srv = std::thread::spawn(move || {
            for _ in 0..5 {
                let Ok((mut sock, _)) = listener.accept() else {
                    break;
                };
                let mut reader = BufReader::new(sock.try_clone().unwrap());
                let mut req_line = String::new();
                if reader.read_line(&mut req_line).unwrap_or(0) == 0 {
                    continue;
                }
                let mut content_len = 0usize;
                let mut auth_hdr = String::new();
                loop {
                    let mut h = String::new();
                    if reader.read_line(&mut h).unwrap_or(0) == 0 || h == "\r\n" {
                        break;
                    }
                    let lower = h.to_ascii_lowercase();
                    if let Some(v) = lower.strip_prefix("content-length:") {
                        content_len = v.trim().parse().unwrap_or(0);
                    } else if let Some(v) = lower.strip_prefix("authorization:") {
                        auth_hdr = h[h.len() - v.len()..].trim().to_string();
                    }
                }
                if content_len > 0 {
                    let mut body = vec![0u8; content_len];
                    let _ = reader.read_exact(&mut body);
                }
                let path = req_line.split_whitespace().nth(1).unwrap_or("/");
                let (code, body) = if path.starts_with("/oauth2/token") {
                    let count = refresh_srv.fetch_add(1, Ordering::SeqCst);
                    // Simulate slow token server so the second thread races into the mutex.
                    std::thread::sleep(Duration::from_millis(60));
                    if count == 0 {
                        (
                            200,
                            r#"{"access_token":"fresh-tok-2","refresh_token":"rotated-refresh-2","token_type":"Bearer","expires_in":3600,"user":{"userId":7,"countryCode":"US"}}"#,
                        )
                    } else {
                        // A second concurrent refresh with the rotated token would fail with 400 invalid_grant!
                        (400, r#"{"error":"invalid_grant"}"#)
                    }
                } else if path.starts_with("/v1/tracks/42") {
                    if auth_hdr == "Bearer fresh-tok-2" {
                        (
                            200,
                            r#"{"id":42,"title":"Time","duration":413,"artists":[{"name":"Pink Floyd"}],"album":{"title":"DSOTM"}}"#,
                        )
                    } else {
                        (401, r#"{"status":401,"userMessage":"Expired token"}"#)
                    }
                } else {
                    (404, "{}")
                };
                let reason = if code == 200 { "OK" } else { "Error" };
                let resp = format!(
                    "HTTP/1.1 {code} {reason}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = sock.write_all(resp.as_bytes());
                let _ = sock.flush();
            }
        });

        let make_app = || TidalAppConfig {
            client_id: "cid".into(),
            client_secret: "csec".into(),
            redirect_uri: None,
            api_mode: Some(ApiMode::V1),
            scope: None,
            login_base: format!("{base}/login"),
            auth_base: format!("{base}/oauth2"),
            api_base: format!("{base}/v1"),
            openapi_base: format!("{base}/v2"),
        };

        // Both clients load the stale token from disk before racing.
        let mut c1 = TidalClient::new(make_app(), Some(&tmp)).unwrap();
        let mut c2 = TidalClient::new(make_app(), Some(&tmp)).unwrap();
        let barrier = Arc::new(Barrier::new(2));
        let b1 = Arc::clone(&barrier);
        let b2 = Arc::clone(&barrier);

        let t1 = std::thread::spawn(move || {
            b1.wait();
            let tr = c1.get_track("42").unwrap();
            (tr.title, c1.session().unwrap().access_token.clone())
        });
        let t2 = std::thread::spawn(move || {
            b2.wait();
            let tr = c2.get_track("42").unwrap();
            (tr.title, c2.session().unwrap().access_token.clone())
        });

        let (title1, tok1) = t1.join().unwrap();
        let (title2, tok2) = t2.join().unwrap();
        srv.join().unwrap();

        assert_eq!(title1, "Time");
        assert_eq!(title2, "Time");
        assert_eq!(tok1, "fresh-tok-2");
        assert_eq!(tok2, "fresh-tok-2");
        assert_eq!(
            refresh_calls.load(Ordering::SeqCst),
            1,
            "mutex-gated refresh must issue exactly one /oauth2/token call and adopt the fresh token on the second thread"
        );

        let _ = fs::remove_dir_all(&tmp);
    }
}
