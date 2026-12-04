// SPDX-License-Identifier: MIT
use std::fs;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use md5::{Digest, Md5};
use serde::{Deserialize, Serialize};

use crate::error::{Result, StreamError};
use crate::http_pool::shared_agent;
use crate::provider::{
    AlbumMeta, AudioQuality, MusicProvider, PlaylistMeta, ServiceId, StreamPlan, StreamSource,
    TrackMeta,
};
use crate::tidal::{config_dir, write_secret_file};

const DEFAULT_QOBUZ_API_BASE: &str = "https://www.qobuz.com/api.json/0.2";

/// User-supplied Qobuz app config (kept strictly out of git).
/// Loaded from `$XDG_CONFIG_HOME/capstan-stream/qobuz.toml` (or `~/.config/capstan-stream/qobuz.toml`)
/// with environment overrides `QOBUZ_APP_ID`, `QOBUZ_APP_SECRET`, `QOBUZ_API_BASE`.
#[derive(Debug, Clone, Deserialize)]
pub struct QobuzAppConfig {
    pub app_id: String,
    pub app_secret: String,
    #[serde(default = "default_api_base")]
    pub api_base: String,
}

fn default_api_base() -> String {
    DEFAULT_QOBUZ_API_BASE.to_string()
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct QobuzSession {
    pub user_auth_token: String,
    pub user_id: Option<u64>,
    pub country_code: String,
    pub subscription: Option<String>,
}

#[derive(Debug, Deserialize)]
struct LoginResponse {
    user_auth_token: String,
    user: Option<QobuzUser>,
}

#[derive(Debug, Deserialize)]
struct QobuzUser {
    id: Option<u64>,
    country_code: Option<String>,
    credential: Option<QobuzCredential>,
    display_name: Option<String>,
    login: Option<String>,
    email: Option<String>,
}

impl QobuzUser {
    fn name(&self) -> Option<String> {
        let v = serde_json::json!({ "display_name": self.display_name, "login": self.login, "email": self.email });
        crate::tidal::display_name_from(&v, &["display_name", "login", "email"], &[])
    }
}

#[derive(Debug, Deserialize)]
struct QobuzCredential {
    label: Option<String>,
}

#[derive(Debug, Deserialize)]
struct SearchResponse {
    tracks: Option<TrackList>,
}

#[derive(Debug, Deserialize)]
struct TrackList {
    items: Vec<QobuzTrack>,
}

#[derive(Debug, Deserialize)]
struct QobuzTrack {
    id: u64,
    #[serde(default)]
    title: String,
    #[serde(default)]
    duration: u64,
    track_number: Option<u32>,
    maximum_bit_depth: Option<u32>,
    maximum_sampling_rate: Option<f64>,
    hires_streamable: Option<bool>,
    performer: Option<QobuzPerformer>,
    album: Option<QobuzAlbumBrief>,
}

#[derive(Debug, Deserialize)]
struct QobuzPerformer {
    #[serde(default)]
    name: String,
}

#[derive(Debug, Deserialize)]
struct QobuzAlbumBrief {
    #[serde(default)]
    id: Option<String>,
    #[serde(default)]
    title: String,
    tracks_count: Option<u64>,
    duration: Option<u64>,
    hires_streamable: Option<bool>,
    maximum_bit_depth: Option<u32>,
    maximum_sampling_rate: Option<f64>,
    image: Option<QobuzImage>,
    artist: Option<QobuzPerformer>,
}

#[derive(Debug, Deserialize)]
struct AlbumSearchResponse {
    albums: Option<AlbumList>,
}

#[derive(Debug, Deserialize)]
struct AlbumList {
    items: Vec<QobuzAlbumBrief>,
}

#[derive(Debug, Deserialize)]
struct UserFavoritesResponse {
    tracks: Option<TrackList>,
    albums: Option<AlbumList>,
}

#[derive(Debug, Deserialize)]
struct QobuzImage {
    large: Option<String>,
    small: Option<String>,
    thumbnail: Option<String>,
}

#[derive(Debug, Deserialize)]
struct QobuzAlbumDetail {
    title: String,
    image: Option<QobuzImage>,
    artist: Option<QobuzPerformer>,
    tracks: Option<TrackList>,
}

#[derive(Debug, Deserialize)]
struct UserPlaylistsResponse {
    playlists: Option<PlaylistList>,
}

#[derive(Debug, Deserialize)]
struct PlaylistList {
    items: Vec<QobuzPlaylist>,
}

#[derive(Debug, Deserialize)]
struct QobuzPlaylist {
    id: u64,
    name: String,
    description: Option<String>,
    tracks_count: Option<u64>,
    duration: Option<u64>,
    tracks: Option<TrackList>,
}

#[derive(Debug, Deserialize)]
struct FileUrlResponse {
    url: Option<String>,
    format_id: Option<u32>,
    mime_type: Option<String>,
    sampling_rate: Option<f64>,
    bit_depth: Option<u32>,
    sample: Option<bool>,
}

pub fn load_app_config(dir: Option<&Path>) -> Result<QobuzAppConfig> {
    let base = dir.map(PathBuf::from).unwrap_or_else(config_dir);
    let user_path = base.join("qobuz.toml");
    let etc_path = PathBuf::from("/etc/capstan-stream/qobuz.toml");
    let path = if user_path.is_file() {
        user_path.clone()
    } else if dir.is_none() && etc_path.is_file() {
        etc_path
    } else {
        user_path.clone()
    };

    let mut cfg = if path.is_file() {
        let text = fs::read_to_string(&path)?;
        toml::from_str::<QobuzAppConfig>(&text)
            .map_err(|e| StreamError::Config(format!("{}: {e}", path.display())))?
    } else {
        QobuzAppConfig {
            app_id: String::new(),
            app_secret: String::new(),
            api_base: default_api_base(),
        }
    };

    if let Ok(v) = std::env::var("QOBUZ_APP_ID") {
        if !v.trim().is_empty() {
            cfg.app_id = v.trim().to_string();
        }
    }
    if let Ok(v) = std::env::var("QOBUZ_APP_SECRET") {
        if !v.trim().is_empty() {
            cfg.app_secret = v.trim().to_string();
        }
    }
    if let Ok(v) = std::env::var("QOBUZ_API_BASE") {
        if !v.trim().is_empty() {
            cfg.api_base = v.trim().trim_end_matches('/').to_string();
        }
    }

    if cfg.app_id.trim().is_empty() || cfg.app_secret.trim().is_empty() {
        return Err(StreamError::Config(format!(
            "Qobuz app_id and app_secret not configured. Set QOBUZ_APP_ID/QOBUZ_APP_SECRET or create {}",
            path.display()
        )));
    }
    Ok(cfg)
}

/// Format IDs ordered from highest requested quality downward:
/// 27 = FLAC 24-bit up to 192 kHz, 7 = FLAC 24-bit up to 96 kHz, 6 = FLAC 16/44.1, 5 = MP3 320.
pub fn qobuz_format_ids(quality: AudioQuality) -> &'static [u32] {
    match quality {
        AudioQuality::HiRes => &[27, 7, 6, 5],
        AudioQuality::Lossless => &[6, 5],
        AudioQuality::High | AudioQuality::Low => &[5],
    }
}

/// Compute Qobuz `track/getFileUrl` MD5 request signature.
pub fn compute_file_url_sig(
    track_id: &str,
    format_id: u32,
    intent: &str,
    request_ts: u64,
    app_secret: &str,
) -> String {
    let raw = format!(
        "trackgetFileUrlformat_id{format_id}intent{intent}track_id{track_id}{request_ts}{app_secret}"
    );
    md5_hex(raw.as_bytes())
}

pub fn md5_hex(bytes: &[u8]) -> String {
    let digest = Md5::digest(bytes);
    let mut out = String::with_capacity(32);
    for b in digest {
        out.push_str(&format!("{b:02x}"));
    }
    out
}

pub struct QobuzClient {
    agent: ureq::Agent,
    app: QobuzAppConfig,
    session_path: PathBuf,
    session: Option<QobuzSession>,
}

impl QobuzClient {
    pub fn new(app: QobuzAppConfig, config_root: Option<&Path>) -> Result<Self> {
        let root = config_root.map(PathBuf::from).unwrap_or_else(config_dir);
        let session_path = root.join("qobuz-session.json");
        let session = if session_path.is_file() {
            let text = fs::read_to_string(&session_path)?;
            Some(serde_json::from_str::<QobuzSession>(&text)?)
        } else {
            None
        };
        let agent = shared_agent();
        Ok(Self {
            agent,
            app,
            session_path,
            session,
        })
    }

    pub fn session(&self) -> Option<&QobuzSession> {
        self.session.as_ref()
    }

    /// Log in with Qobuz email + password (hashed to MD5 hex as required by `user/login`) and save `0600`.
    pub fn login_email(&mut self, email: &str, password: &str) -> Result<QobuzSession> {
        let pw_md5 = md5_hex(password.as_bytes());
        self.login_email_md5(email, &pw_md5).map(|(s, _)| s)
    }

    /// Same, with the password already as the MD5 hex `user/login` wants (so the clear password never has to
    /// reach this process). Accepts either an email address or a Qobuz username.
    pub fn login_email_md5(
        &mut self,
        email_or_user: &str,
        pw_md5: &str,
    ) -> Result<(QobuzSession, Option<String>)> {
        let url = format!("{}/user/login", self.app.api_base.trim_end_matches('/'));
        let ident = email_or_user.trim();
        let ident_field = if ident.contains('@') {
            "email"
        } else {
            "username"
        };
        let resp = self
            .agent
            .post(&url)
            .set("X-App-Id", &self.app.app_id)
            .send_form(&[
                (ident_field, ident),
                ("password", pw_md5),
                ("app_id", self.app.app_id.as_str()),
            ])
            .map_err(|e| {
                StreamError::Auth(format!("Qobuz login failed: {}", format_ureq_err(e)))
            })?;
        let parsed: LoginResponse = resp
            .into_json()
            .map_err(|e| StreamError::Auth(format!("bad Qobuz login JSON: {e}")))?;
        let name = parsed.user.as_ref().and_then(|u| u.name());
        let sess = QobuzSession {
            user_auth_token: parsed.user_auth_token,
            user_id: parsed.user.as_ref().and_then(|u| u.id),
            country_code: parsed
                .user
                .as_ref()
                .and_then(|u| u.country_code.clone())
                .unwrap_or_else(|| "US".into()),
            subscription: parsed.user.and_then(|u| u.credential).and_then(|c| c.label),
        };
        self.save_session(&sess)?;
        self.session = Some(sess.clone());
        Ok((sess, name))
    }

    /// Validate a user_auth_token against `user/get` and persist the session (`0600`).
    pub fn login_token_validated(
        &mut self,
        user_auth_token: &str,
    ) -> Result<(QobuzSession, Option<String>)> {
        let tok = user_auth_token.trim();
        if tok.is_empty() {
            return Err(StreamError::Auth("empty user_auth_token".into()));
        }
        let url = format!("{}/user/get", self.app.api_base.trim_end_matches('/'));
        let resp = self
            .agent
            .get(&url)
            .set("X-App-Id", &self.app.app_id)
            .set("X-User-Auth-Token", tok)
            .call()
            .map_err(|e| {
                StreamError::Auth(format!("Qobuz token login failed: {}", format_ureq_err(e)))
            })?;
        let user: QobuzUser = resp
            .into_json()
            .map_err(|e| StreamError::Auth(format!("bad Qobuz user JSON: {e}")))?;
        let name = user.name();
        let sess = QobuzSession {
            user_auth_token: tok.to_string(),
            user_id: user.id,
            country_code: user.country_code.unwrap_or_else(|| "US".into()),
            subscription: user.credential.and_then(|c| c.label),
        };
        self.save_session(&sess)?;
        self.session = Some(sess.clone());
        Ok((sess, name))
    }

    /// The signed-in account's display name (`user/get`), for "Signed in as". `Ok(None)` if Qobuz has none.
    pub fn fetch_display_name(&self) -> Result<Option<String>> {
        let sess = self.require_session()?;
        let url = format!("{}/user/get", self.app.api_base.trim_end_matches('/'));
        let mut req = self
            .agent
            .get(&url)
            .set("X-App-Id", &self.app.app_id)
            .set("X-User-Auth-Token", &sess.user_auth_token);
        if let Some(uid) = sess.user_id {
            req = req.query("user_id", &uid.to_string());
        }
        let resp = req
            .call()
            .map_err(|e| StreamError::Http(format!("Qobuz user failed: {}", format_ureq_err(e))))?;
        let user: QobuzUser = resp
            .into_json()
            .map_err(|e| StreamError::Http(format!("bad Qobuz user JSON: {e}")))?;
        Ok(user.name())
    }

    /// Save an existing Qobuz `user_auth_token` directly (`0600`) without sending a password.
    pub fn login_token(
        &mut self,
        user_auth_token: &str,
        country_code: &str,
    ) -> Result<QobuzSession> {
        let tok = user_auth_token.trim();
        if tok.is_empty() {
            return Err(StreamError::Auth("empty user_auth_token".into()));
        }
        let sess = QobuzSession {
            user_auth_token: tok.to_string(),
            user_id: None,
            country_code: if country_code.trim().is_empty() {
                "US".into()
            } else {
                country_code.trim().to_uppercase()
            },
            subscription: None,
        };
        self.save_session(&sess)?;
        self.session = Some(sess.clone());
        Ok(sess)
    }

    pub fn save_session(&self, session: &QobuzSession) -> Result<()> {
        let data = serde_json::to_string_pretty(session)?;
        write_secret_file(&self.session_path, &data)
    }

    fn require_session(&self) -> Result<&QobuzSession> {
        self.session.as_ref().ok_or_else(|| {
            StreamError::Auth("not logged in — sign in via Settings -> Streaming".into())
        })
    }

    pub fn search_tracks(&self, query: &str, limit: usize) -> Result<Vec<TrackMeta>> {
        let sess = self.require_session()?;
        let url = format!("{}/track/search", self.app.api_base.trim_end_matches('/'));
        let resp = self
            .agent
            .get(&url)
            .set("X-App-Id", &self.app.app_id)
            .set("X-User-Auth-Token", &sess.user_auth_token)
            .query("query", query)
            .query("limit", &limit.clamp(1, 50).to_string())
            .call()
            .map_err(|e| {
                StreamError::Http(format!("Qobuz search failed: {}", format_ureq_err(e)))
            })?;
        let parsed: SearchResponse = resp
            .into_json()
            .map_err(|e| StreamError::Http(format!("bad Qobuz search JSON: {e}")))?;
        Ok(parsed
            .tracks
            .map(|t| {
                t.items
                    .into_iter()
                    .map(|x| qobuz_track_to_meta(x, None, None, None))
                    .collect()
            })
            .unwrap_or_default())
    }

    pub fn search_albums(&self, query: &str, limit: usize) -> Result<Vec<AlbumMeta>> {
        let sess = self.require_session()?;
        let url = format!("{}/album/search", self.app.api_base.trim_end_matches('/'));
        let resp = self
            .agent
            .get(&url)
            .set("X-App-Id", &self.app.app_id)
            .set("X-User-Auth-Token", &sess.user_auth_token)
            .query("query", query)
            .query("limit", &limit.clamp(1, 50).to_string())
            .call()
            .map_err(|e| {
                StreamError::Http(format!("Qobuz album search failed: {}", format_ureq_err(e)))
            })?;
        let parsed: AlbumSearchResponse = resp
            .into_json()
            .map_err(|e| StreamError::Http(format!("bad Qobuz album search JSON: {e}")))?;
        Ok(parsed
            .albums
            .map(|a| {
                a.items
                    .into_iter()
                    .filter_map(qobuz_album_to_meta)
                    .collect()
            })
            .unwrap_or_default())
    }

    pub fn favorite_tracks(&self, limit: usize) -> Result<Vec<TrackMeta>> {
        let sess = self.require_session()?;
        let url = format!(
            "{}/favorite/getUserFavorites",
            self.app.api_base.trim_end_matches('/')
        );
        let resp = self
            .agent
            .get(&url)
            .set("X-App-Id", &self.app.app_id)
            .set("X-User-Auth-Token", &sess.user_auth_token)
            .query("type", "tracks")
            .query("limit", &limit.clamp(1, 100).to_string())
            .call()
            .map_err(|e| {
                StreamError::Http(format!(
                    "Qobuz favorite tracks failed: {}",
                    format_ureq_err(e)
                ))
            })?;
        let parsed: UserFavoritesResponse = resp
            .into_json()
            .map_err(|e| StreamError::Http(format!("bad Qobuz favorite tracks JSON: {e}")))?;
        Ok(parsed
            .tracks
            .map(|t| {
                t.items
                    .into_iter()
                    .map(|x| qobuz_track_to_meta(x, None, None, None))
                    .collect()
            })
            .unwrap_or_default())
    }

    pub fn favorite_albums(&self, limit: usize) -> Result<Vec<AlbumMeta>> {
        let sess = self.require_session()?;
        let url = format!(
            "{}/favorite/getUserFavorites",
            self.app.api_base.trim_end_matches('/')
        );
        let resp = self
            .agent
            .get(&url)
            .set("X-App-Id", &self.app.app_id)
            .set("X-User-Auth-Token", &sess.user_auth_token)
            .query("type", "albums")
            .query("limit", &limit.clamp(1, 100).to_string())
            .call()
            .map_err(|e| {
                StreamError::Http(format!(
                    "Qobuz favorite albums failed: {}",
                    format_ureq_err(e)
                ))
            })?;
        let parsed: UserFavoritesResponse = resp
            .into_json()
            .map_err(|e| StreamError::Http(format!("bad Qobuz favorite albums JSON: {e}")))?;
        Ok(parsed
            .albums
            .map(|a| {
                a.items
                    .into_iter()
                    .filter_map(qobuz_album_to_meta)
                    .collect()
            })
            .unwrap_or_default())
    }

    pub fn get_track(&self, track_id: &str) -> Result<TrackMeta> {
        let sess = self.require_session()?;
        let url = format!("{}/track/get", self.app.api_base.trim_end_matches('/'));
        let resp = self
            .agent
            .get(&url)
            .set("X-App-Id", &self.app.app_id)
            .set("X-User-Auth-Token", &sess.user_auth_token)
            .query("track_id", track_id)
            .call()
            .map_err(|e| {
                StreamError::Http(format!("Qobuz track/get failed: {}", format_ureq_err(e)))
            })?;
        let t: QobuzTrack = resp
            .into_json()
            .map_err(|e| StreamError::Http(format!("bad Qobuz track JSON: {e}")))?;
        Ok(qobuz_track_to_meta(t, None, None, None))
    }

    pub fn get_album_tracks(&self, album_id: &str) -> Result<Vec<TrackMeta>> {
        let sess = self.require_session()?;
        let url = format!("{}/album/get", self.app.api_base.trim_end_matches('/'));
        let resp = self
            .agent
            .get(&url)
            .set("X-App-Id", &self.app.app_id)
            .set("X-User-Auth-Token", &sess.user_auth_token)
            .query("album_id", album_id)
            .call()
            .map_err(|e| {
                StreamError::Http(format!("Qobuz album/get failed: {}", format_ureq_err(e)))
            })?;
        let al: QobuzAlbumDetail = resp
            .into_json()
            .map_err(|e| StreamError::Http(format!("bad Qobuz album JSON: {e}")))?;
        let cover = pick_image(al.image.as_ref());
        let artist = al.artist.map(|a| a.name);
        let title = Some(al.title);
        Ok(al
            .tracks
            .map(|tl| {
                tl.items
                    .into_iter()
                    .map(|t| {
                        qobuz_track_to_meta(
                            t,
                            artist.as_deref(),
                            title.as_deref(),
                            cover.as_deref(),
                        )
                    })
                    .collect()
            })
            .unwrap_or_default())
    }

    pub fn list_playlists(&self) -> Result<Vec<PlaylistMeta>> {
        let sess = self.require_session()?;
        let url = format!(
            "{}/playlist/getUserPlaylists",
            self.app.api_base.trim_end_matches('/')
        );
        let resp = self
            .agent
            .get(&url)
            .set("X-App-Id", &self.app.app_id)
            .set("X-User-Auth-Token", &sess.user_auth_token)
            .query("limit", "50")
            .call()
            .map_err(|e| {
                StreamError::Http(format!("Qobuz playlists failed: {}", format_ureq_err(e)))
            })?;
        let parsed: UserPlaylistsResponse = resp
            .into_json()
            .map_err(|e| StreamError::Http(format!("bad Qobuz playlists JSON: {e}")))?;
        Ok(parsed
            .playlists
            .map(|pl| {
                pl.items
                    .into_iter()
                    .map(|p| PlaylistMeta {
                        id: p.id.to_string(),
                        name: p.name,
                        description: p.description.unwrap_or_default(),
                        track_count: p.tracks_count.unwrap_or(0),
                        duration_s: p.duration.unwrap_or(0),
                    })
                    .collect()
            })
            .unwrap_or_default())
    }

    pub fn get_playlist_tracks(&self, playlist_id: &str) -> Result<Vec<TrackMeta>> {
        let sess = self.require_session()?;
        let url = format!("{}/playlist/get", self.app.api_base.trim_end_matches('/'));
        let resp = self
            .agent
            .get(&url)
            .set("X-App-Id", &self.app.app_id)
            .set("X-User-Auth-Token", &sess.user_auth_token)
            .query("playlist_id", playlist_id)
            .query("extra", "tracks")
            .query("limit", "200")
            .call()
            .map_err(|e| {
                StreamError::Http(format!("Qobuz playlist/get failed: {}", format_ureq_err(e)))
            })?;
        let pl: QobuzPlaylist = resp
            .into_json()
            .map_err(|e| StreamError::Http(format!("bad Qobuz playlist JSON: {e}")))?;
        Ok(pl
            .tracks
            .map(|tl| {
                tl.items
                    .into_iter()
                    .map(|t| qobuz_track_to_meta(t, None, None, None))
                    .collect()
            })
            .unwrap_or_default())
    }

    /// Resolve a direct signed Hi-Res FLAC (24/192 -> 24/96 -> 16/44.1 -> MP3 320) stream URL.
    pub fn resolve_stream(&self, track_id: &str, quality: AudioQuality) -> Result<StreamPlan> {
        let track = self.get_track(track_id)?;
        let sess = self.require_session()?;
        let url = format!(
            "{}/track/getFileUrl",
            self.app.api_base.trim_end_matches('/')
        );

        let mut last_err = None;
        let mut saw_sample = false;
        for &fmt_id in qobuz_format_ids(quality) {
            let ts = now_secs();
            let sig = compute_file_url_sig(track_id, fmt_id, "stream", ts, &self.app.app_secret);
            let res = self
                .agent
                .get(&url)
                .set("X-App-Id", &self.app.app_id)
                .set("X-User-Auth-Token", &sess.user_auth_token)
                .query("track_id", track_id)
                .query("format_id", &fmt_id.to_string())
                .query("intent", "stream")
                .query("request_ts", &ts.to_string())
                .query("request_sig", &sig)
                .call();

            match res {
                Ok(resp) => {
                    let info: FileUrlResponse = resp.into_json().map_err(|e| {
                        StreamError::Manifest(format!("bad Qobuz getFileUrl JSON: {e}"))
                    })?;
                    let Some(stream_url) = info.url.filter(|u| !u.is_empty()) else {
                        last_err = Some(StreamError::Manifest(format!(
                            "Qobuz format_id={fmt_id} returned no stream URL"
                        )));
                        continue;
                    };
                    if info.sample == Some(true) {
                        // A 30 s preview means this format/tier is not entitled; try lower tiers first.
                        saw_sample = true;
                        continue;
                    }
                    let mime = info.mime_type.unwrap_or_else(|| {
                        if fmt_id == 5 {
                            "audio/mpeg".into()
                        } else {
                            "audio/flac".into()
                        }
                    });
                    let codec = if mime.contains("mpeg") || fmt_id == 5 {
                        "MP3".to_string()
                    } else {
                        "FLAC".to_string()
                    };
                    let sr_hz = info.sampling_rate.map(|khz| {
                        if khz > 1000.0 {
                            khz.round() as u32
                        } else {
                            (khz * 1000.0).round() as u32
                        }
                    });
                    let q_label = match info.format_id.unwrap_or(fmt_id) {
                        27 => match sr_hz {
                            Some(sr) if sr > 96_000 => "HI_RES_192",
                            Some(sr) if sr > 48_000 => "HI_RES_96",
                            _ if info.bit_depth.unwrap_or(16) >= 24 => "HI_RES_24",
                            _ => "LOSSLESS",
                        },
                        7 => "HI_RES_96",
                        6 => "LOSSLESS",
                        _ => "MP3_320",
                    };
                    return Ok(StreamPlan {
                        track,
                        source: StreamSource::DirectUrl {
                            url: stream_url,
                            mime,
                            codec,
                        },
                        quality: q_label.to_string(),
                        sample_rate_hint: sr_hz,
                        bit_depth_hint: info.bit_depth,
                        replaygain_db: None,
                        peak: None,
                    });
                }
                Err(e) => {
                    let msg = format_ureq_err(e);
                    let lower = msg.to_ascii_lowercase();
                    let fatal = msg.contains("HTTP 401")
                        || msg.contains("HTTP 404")
                        || [
                            "dns failed",
                            "connection failed",
                            "connection refused",
                            "timed out",
                            "network error",
                        ]
                        .iter()
                        .any(|m| lower.contains(m));
                    let err = StreamError::Http(format!(
                        "Qobuz track/getFileUrl (format_id={fmt_id}) failed: {msg}"
                    ));
                    if fatal {
                        return Err(err);
                    }
                    last_err = Some(err);
                }
            }
        }
        if saw_sample {
            return Err(StreamError::Manifest(
                "Qobuz returned a 30 s preview only — check subscription or region".into(),
            ));
        }
        Err(last_err.unwrap_or_else(|| StreamError::Http("no Qobuz format_id succeeded".into())))
    }
}

impl MusicProvider for QobuzClient {
    fn service_id(&self) -> ServiceId {
        ServiceId::Qobuz
    }

    fn list_playlists(&mut self) -> Result<Vec<PlaylistMeta>> {
        QobuzClient::list_playlists(self)
    }

    fn get_playlist_tracks(&mut self, playlist_id: &str) -> Result<Vec<TrackMeta>> {
        QobuzClient::get_playlist_tracks(self, playlist_id)
    }

    fn get_album_tracks(&mut self, album_id: &str) -> Result<Vec<TrackMeta>> {
        QobuzClient::get_album_tracks(self, album_id)
    }

    fn favorite_tracks(&mut self, limit: usize) -> Result<Vec<TrackMeta>> {
        QobuzClient::favorite_tracks(self, limit)
    }

    fn favorite_albums(&mut self, limit: usize) -> Result<Vec<AlbumMeta>> {
        QobuzClient::favorite_albums(self, limit)
    }

    fn search_tracks(&mut self, query: &str, limit: usize) -> Result<Vec<TrackMeta>> {
        QobuzClient::search_tracks(self, query, limit)
    }

    fn search_albums(&mut self, query: &str, limit: usize) -> Result<Vec<AlbumMeta>> {
        QobuzClient::search_albums(self, query, limit)
    }

    fn get_track(&mut self, track_id: &str) -> Result<TrackMeta> {
        QobuzClient::get_track(self, track_id)
    }

    fn resolve_stream(&mut self, track_id: &str, quality: AudioQuality) -> Result<StreamPlan> {
        QobuzClient::resolve_stream(self, track_id, quality)
    }

    fn fetch_display_name(&mut self) -> Result<Option<String>> {
        QobuzClient::fetch_display_name(self)
    }
}

fn qobuz_album_to_meta(a: QobuzAlbumBrief) -> Option<AlbumMeta> {
    let id = a.id.filter(|s| !s.trim().is_empty())?;
    let qtag = if a.hires_streamable == Some(true)
        || a.maximum_bit_depth.unwrap_or(16) >= 24
        || a.maximum_sampling_rate.unwrap_or(44.1) > 48.0
    {
        Some("HIRES_LOSSLESS".into())
    } else {
        Some("LOSSLESS".into())
    };
    Some(AlbumMeta {
        service: ServiceId::Qobuz,
        id,
        title: if a.title.is_empty() {
            "Untitled".into()
        } else {
            a.title
        },
        artist: a
            .artist
            .map(|ar| ar.name)
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| "Unknown".into()),
        track_count: a.tracks_count.unwrap_or(0),
        duration_s: a.duration.unwrap_or(0),
        cover_url: pick_image(a.image.as_ref()),
        quality_tag: qtag,
    })
}

fn pick_image(img: Option<&QobuzImage>) -> Option<String> {
    let i = img?;
    i.large
        .clone()
        .or_else(|| i.small.clone())
        .or_else(|| i.thumbnail.clone())
}

fn qobuz_track_to_meta(
    t: QobuzTrack,
    fallback_artist: Option<&str>,
    fallback_album: Option<&str>,
    fallback_cover: Option<&str>,
) -> TrackMeta {
    let artist = t
        .performer
        .map(|p| p.name)
        .or_else(|| {
            t.album
                .as_ref()
                .and_then(|a| a.artist.as_ref())
                .map(|a| a.name.clone())
        })
        .or_else(|| fallback_artist.map(String::from))
        .unwrap_or_else(|| "Unknown".into());
    let (album, cover_url) = match t.album {
        Some(a) => (
            a.title,
            pick_image(a.image.as_ref()).or_else(|| fallback_cover.map(String::from)),
        ),
        None => (
            fallback_album.unwrap_or("Unknown").into(),
            fallback_cover.map(String::from),
        ),
    };
    let hires = t.hires_streamable == Some(true)
        || t.maximum_bit_depth.unwrap_or(16) > 16
        || t.maximum_sampling_rate.unwrap_or(44.1) > 48.0;
    let quality_tag = Some(if hires {
        "HIRES_LOSSLESS".to_string()
    } else {
        "LOSSLESS".to_string()
    });
    TrackMeta {
        service: ServiceId::Qobuz,
        id: t.id.to_string(),
        title: t.title,
        artist,
        album,
        duration_s: t.duration,
        cover_url,
        quality_tag,
        track_number: t.track_number,
    }
}

fn format_ureq_err(e: ureq::Error) -> String {
    match e {
        ureq::Error::Status(code, resp) => {
            let body = resp.into_string().unwrap_or_default();
            if body.is_empty() {
                format!("HTTP {code}")
            } else {
                format!("HTTP {code}: {body}")
            }
        }
        other => other.to_string(),
    }
}

fn now_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn md5_request_sig_matches_spec() {
        let sig = compute_file_url_sig("12345678", 27, "stream", 1700000000, "testsecret");
        let expected =
            md5_hex(b"trackgetFileUrlformat_id27intentstreamtrack_id123456781700000000testsecret");
        assert_eq!(sig, expected);
        assert_eq!(sig.len(), 32);
    }

    #[test]
    fn format_fallback_order_starts_at_24_192() {
        assert_eq!(qobuz_format_ids(AudioQuality::HiRes), &[27, 7, 6, 5]);
        assert_eq!(qobuz_format_ids(AudioQuality::Lossless), &[6, 5]);
        assert_eq!(qobuz_format_ids(AudioQuality::High), &[5]);
    }
}
