// SPDX-License-Identifier: MIT
use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};

use base64::Engine;
use serde::Deserialize;

use crate::error::{Result, StreamError};
use crate::http_pool::shared_agent;
use crate::manifest::{parse_dash_mpd, parse_tidal_manifest};
use crate::provider::{
    AlbumMeta, AudioQuality, MusicProvider, ServiceId, StreamPlan, StreamSource, TrackMeta,
};

pub use crate::provider::PlaylistMeta;

pub(crate) use crate::tidal_auth::write_secret_file;
pub use crate::tidal_auth::{
    ApiMode, DeviceAuthResponse, DevicePoll, PkceChallenge, TidalAppConfig, TidalSession,
    config_dir, load_app_config,
};

/// First non-empty string among `keys`, else the non-empty parts of `name_parts` joined by a space. Trimmed and
/// capped at 80 chars; control characters dropped.
pub fn display_name_from(
    v: &serde_json::Value,
    keys: &[&str],
    name_parts: &[&str],
) -> Option<String> {
    let get = |k: &str| {
        v.get(k)
            .and_then(|x| x.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty())
    };
    let raw = keys
        .iter()
        .find_map(|k| get(k))
        .map(str::to_string)
        .or_else(|| {
            let parts: Vec<&str> = name_parts.iter().filter_map(|k| get(k)).collect();
            (!parts.is_empty()).then(|| parts.join(" "))
        })?;
    let clean: String = raw.chars().filter(|c| !c.is_control()).take(80).collect();
    (!clean.is_empty()).then_some(clean)
}

#[derive(Debug, Deserialize)]
struct PlaybackInfoResponse {
    #[serde(rename = "audioQuality")]
    audio_quality: String,
    #[serde(rename = "manifestMimeType")]
    manifest_mime_type: String,
    manifest: String,
    #[serde(rename = "bitDepth")]
    bit_depth: Option<u32>,
    #[serde(rename = "sampleRate")]
    sample_rate: Option<u32>,
    #[serde(rename = "trackReplayGain")]
    track_replay_gain: Option<f32>,
    #[serde(rename = "trackPeakAmplitude")]
    track_peak_amplitude: Option<f32>,
}

#[derive(Debug, Deserialize)]
struct ApiTrack {
    id: u64,
    title: String,
    duration: u64,
    #[serde(rename = "trackNumber")]
    track_number: Option<u32>,
    #[serde(rename = "audioQuality")]
    audio_quality: Option<String>,
    artist: Option<ApiArtist>,
    artists: Option<Vec<ApiArtist>>,
    album: Option<ApiAlbum>,
}

#[derive(Debug, Deserialize)]
struct ApiArtist {
    name: String,
}

#[derive(Debug, Deserialize)]
struct ApiAlbum {
    title: String,
    cover: Option<String>,
}

#[derive(Debug, Deserialize)]
struct SearchTracksResponse {
    items: Vec<ApiTrack>,
}

pub struct TidalClient {
    pub(crate) agent: ureq::Agent,
    pub(crate) app: TidalAppConfig,
    pub(crate) session_path: PathBuf,
    pub(crate) session: Option<TidalSession>,
}

impl TidalClient {
    pub fn new(app: TidalAppConfig, config_root: Option<&Path>) -> Result<Self> {
        let root = config_root.map(PathBuf::from).unwrap_or_else(config_dir);
        let session_path = root.join("tidal-session.json");
        let session = if session_path.is_file() {
            let text = fs::read_to_string(&session_path)?;
            Some(serde_json::from_str::<TidalSession>(&text)?)
        } else {
            None
        };
        Ok(Self {
            agent: shared_agent(),
            app,
            session_path,
            session,
        })
    }

    pub fn app(&self) -> &TidalAppConfig {
        &self.app
    }

    pub fn is_logged_in(&self) -> bool {
        self.session.is_some()
    }

    pub fn session(&self) -> Option<&TidalSession> {
        self.session.as_ref()
    }

    /// The account's own name for "Signed in as": TIDAL's username (usually the e-mail), else first + last name.
    /// One API call with the current session; `Ok(None)` when the service has no name for it.
    pub fn fetch_display_name(&mut self) -> Result<Option<String>> {
        let sess = self.ensure_valid_session()?;
        let auth = format!("{} {}", sess.token_type, sess.access_token);
        let v: serde_json::Value = match self.active_mode(&sess) {
            ApiMode::V2 => {
                let url = format!("{}/users/me", self.app.openapi_base.trim_end_matches('/'));
                let resp = self
                    .agent
                    .get(&url)
                    .set("Authorization", &auth)
                    .set("Accept", "application/vnd.api+json")
                    .call()
                    .map_err(|e| StreamError::Http(format_ureq_err(e)))?;
                let v: serde_json::Value = resp
                    .into_json()
                    .map_err(|e| StreamError::Http(format!("bad /users/me JSON: {e}")))?;
                v.pointer("/data/attributes").cloned().unwrap_or_default()
            }
            ApiMode::V1 => {
                let Some(uid) = sess.user_id else {
                    return Ok(None);
                };
                let url = format!("{}/users/{uid}", self.app.api_base.trim_end_matches('/'));
                let resp = self
                    .agent
                    .get(&url)
                    .set("Authorization", &auth)
                    .query("countryCode", &sess.country_code)
                    .call()
                    .map_err(|e| StreamError::Http(format_ureq_err(e)))?;
                resp.into_json()
                    .map_err(|e| StreamError::Http(format!("bad user JSON: {e}")))?
            }
        };
        Ok(display_name_from(
            &v,
            &["username", "email"],
            &["firstName", "lastName"],
        ))
    }

    fn active_mode(&self, sess: &TidalSession) -> ApiMode {
        sess.api_mode.unwrap_or_else(|| self.app.effective_mode())
    }

    pub fn search_tracks(&mut self, query: &str, limit: usize) -> Result<Vec<TrackMeta>> {
        self.with_auth_retry(|this, sess| match this.active_mode(sess) {
            ApiMode::V2 => this.search_tracks_v2(sess, query, limit),
            ApiMode::V1 => this.search_tracks_v1(sess, query, limit),
        })
    }

    pub fn search_albums(&mut self, query: &str, limit: usize) -> Result<Vec<AlbumMeta>> {
        self.with_auth_retry(|this, sess| match this.active_mode(sess) {
            ApiMode::V2 => this.search_albums_v2(sess, query, limit),
            ApiMode::V1 => this.search_albums_v1(sess, query, limit),
        })
    }

    fn search_tracks_v1(
        &self,
        sess: &TidalSession,
        query: &str,
        limit: usize,
    ) -> Result<Vec<TrackMeta>> {
        let url = format!("{}/search/tracks", self.app.api_base.trim_end_matches('/'));
        let resp = self
            .agent
            .get(&url)
            .set(
                "Authorization",
                &format!("{} {}", sess.token_type, sess.access_token),
            )
            .query("query", query)
            .query("limit", &limit.clamp(1, 50).to_string())
            .query("countryCode", &sess.country_code)
            .call()
            .map_err(|e| {
                StreamError::Http(format!("TIDAL v1 search failed: {}", format_ureq_err(e)))
            })?;
        let parsed: SearchTracksResponse = resp
            .into_json()
            .map_err(|e| StreamError::Http(format!("bad search JSON: {e}")))?;
        Ok(parsed.items.into_iter().map(api_track_to_meta).collect())
    }

    fn search_albums_v1(
        &self,
        sess: &TidalSession,
        query: &str,
        limit: usize,
    ) -> Result<Vec<AlbumMeta>> {
        let url = format!("{}/search/albums", self.app.api_base.trim_end_matches('/'));
        let resp = self
            .agent
            .get(&url)
            .set(
                "Authorization",
                &format!("{} {}", sess.token_type, sess.access_token),
            )
            .query("query", query)
            .query("limit", &limit.clamp(1, 50).to_string())
            .query("countryCode", &sess.country_code)
            .call()
            .map_err(|e| {
                StreamError::Http(format!(
                    "TIDAL v1 album search failed: {}",
                    format_ureq_err(e)
                ))
            })?;
        let doc: serde_json::Value = resp
            .into_json()
            .map_err(|e| StreamError::Http(format!("bad album search JSON: {e}")))?;
        Ok(parse_v1_albums_list(&doc))
    }

    fn search_albums_v2(
        &self,
        sess: &TidalSession,
        query: &str,
        limit: usize,
    ) -> Result<Vec<AlbumMeta>> {
        let url = format!(
            "{}/searchResults",
            self.app.openapi_base.trim_end_matches('/')
        );
        let resp = self
            .agent
            .get(&url)
            .set(
                "Authorization",
                &format!("{} {}", sess.token_type, sess.access_token),
            )
            .set("Accept", "application/vnd.api+json")
            .query("filter[query]", query)
            .query("countryCode", &sess.country_code)
            .query("include", "albums,albums.artists,albums.coverArt")
            .call()
            .map_err(|e| {
                StreamError::Http(format!(
                    "TIDAL v2 album search failed: {}",
                    format_ureq_err(e)
                ))
            })?;
        let doc: serde_json::Value = resp
            .into_json()
            .map_err(|e| StreamError::Http(format!("bad v2 album search JSON: {e}")))?;
        Ok(parse_v2_search_albums(&doc, limit))
    }

    fn search_tracks_v2(
        &self,
        sess: &TidalSession,
        query: &str,
        limit: usize,
    ) -> Result<Vec<TrackMeta>> {
        let url = format!(
            "{}/searchResults",
            self.app.openapi_base.trim_end_matches('/')
        );
        let resp = self
            .agent
            .get(&url)
            .set(
                "Authorization",
                &format!("{} {}", sess.token_type, sess.access_token),
            )
            .set("Accept", "application/vnd.api+json")
            .query("filter[query]", query)
            .query("countryCode", &sess.country_code)
            .query(
                "include",
                "tracks,tracks.artists,tracks.albums,tracks.albums.coverArt",
            )
            .call()
            .map_err(|e| {
                StreamError::Http(format!("TIDAL v2 search failed: {}", format_ureq_err(e)))
            })?;
        let doc: serde_json::Value = resp
            .into_json()
            .map_err(|e| StreamError::Http(format!("bad v2 search JSON: {e}")))?;
        Ok(parse_v2_search_tracks(&doc, limit))
    }

    pub fn list_playlists(&mut self) -> Result<Vec<PlaylistMeta>> {
        self.with_auth_retry(|this, sess| match this.active_mode(sess) {
            ApiMode::V1 => this.list_playlists_v1(sess),
            ApiMode::V2 => this.list_playlists_v2(sess),
        })
    }

    fn list_playlists_v1(&self, sess: &TidalSession) -> Result<Vec<PlaylistMeta>> {
        let uid = sess
            .user_id
            .ok_or_else(|| StreamError::Auth("session missing user_id".into()))?;
        let base = self.app.api_base.trim_end_matches('/');
        let auth = format!("{} {}", sess.token_type, sess.access_token);
        let mut out = Vec::new();
        let mut seen: HashSet<String> = HashSet::new();

        // User-created playlists.
        let owned_url = format!("{base}/users/{uid}/playlists");
        let resp = self
            .agent
            .get(&owned_url)
            .set("Authorization", &auth)
            .query("limit", "50")
            .query("countryCode", &sess.country_code)
            .call()
            .map_err(|e| {
                StreamError::Http(format!("TIDAL v1 playlists failed: {}", format_ureq_err(e)))
            })?;
        let doc: serde_json::Value = resp
            .into_json()
            .map_err(|e| StreamError::Http(format!("bad v1 playlists JSON: {e}")))?;
        for pl in parse_v1_playlists(&doc) {
            if seen.insert(pl.id.clone()) {
                out.push(pl);
            }
        }

        // Favorited playlists (best-effort so owned playlists still show if this returns 404).
        let fav_url = format!("{base}/users/{uid}/favorites/playlists");
        if let Ok(resp) = self
            .agent
            .get(&fav_url)
            .set("Authorization", &auth)
            .query("limit", "50")
            .query("countryCode", &sess.country_code)
            .call()
        {
            if let Ok(doc) = resp.into_json::<serde_json::Value>() {
                for pl in parse_v1_playlists(&doc) {
                    if seen.insert(pl.id.clone()) {
                        out.push(pl);
                    }
                }
            }
        }
        Ok(out)
    }

    fn list_playlists_v2(&self, sess: &TidalSession) -> Result<Vec<PlaylistMeta>> {
        let uid = sess
            .user_id
            .ok_or_else(|| StreamError::Auth("session missing user_id".into()))?;
        let url = format!("{}/playlists", self.app.openapi_base.trim_end_matches('/'));
        let resp = self
            .agent
            .get(&url)
            .set(
                "Authorization",
                &format!("{} {}", sess.token_type, sess.access_token),
            )
            .set("Accept", "application/vnd.api+json")
            .query("filter[owners.id]", &uid.to_string())
            .query("countryCode", &sess.country_code)
            .call()
            .map_err(|e| {
                StreamError::Http(format!("TIDAL v2 playlists failed: {}", format_ureq_err(e)))
            })?;
        let doc: serde_json::Value = resp
            .into_json()
            .map_err(|e| StreamError::Http(format!("bad v2 playlists JSON: {e}")))?;
        let mut out = Vec::new();
        if let Some(arr) = doc.get("data").and_then(|v| v.as_array()) {
            for item in arr {
                if let (Some(id), Some(attrs)) = (
                    item.get("id").and_then(|v| v.as_str()),
                    item.get("attributes"),
                ) {
                    out.push(PlaylistMeta {
                        id: id.to_string(),
                        name: attrs
                            .get("name")
                            .and_then(|v| v.as_str())
                            .unwrap_or("Untitled")
                            .to_string(),
                        description: attrs
                            .get("description")
                            .and_then(|v| v.as_str())
                            .unwrap_or("")
                            .to_string(),
                        track_count: attrs
                            .get("numberOfTrackItems")
                            .and_then(|v| v.as_u64())
                            .unwrap_or(0),
                        duration_s: attrs
                            .get("duration")
                            .and_then(|v| v.as_str())
                            .map(parse_iso8601_duration)
                            .unwrap_or(0),
                    });
                }
            }
        }
        Ok(out)
    }

    pub fn get_playlist_tracks(&mut self, playlist_id: &str) -> Result<Vec<TrackMeta>> {
        self.with_auth_retry(|this, sess| match this.active_mode(sess) {
            ApiMode::V1 => this.get_playlist_tracks_v1(sess, playlist_id),
            ApiMode::V2 => this.get_playlist_tracks_v2(sess, playlist_id),
        })
    }

    fn get_playlist_tracks_v1(
        &self,
        sess: &TidalSession,
        playlist_id: &str,
    ) -> Result<Vec<TrackMeta>> {
        let url = format!(
            "{}/playlists/{}/tracks",
            self.app.api_base.trim_end_matches('/'),
            playlist_id
        );
        let resp = self
            .agent
            .get(&url)
            .set(
                "Authorization",
                &format!("{} {}", sess.token_type, sess.access_token),
            )
            .query("limit", "100")
            .query("countryCode", &sess.country_code)
            .call()
            .map_err(|e| {
                StreamError::Http(format!(
                    "TIDAL v1 playlist tracks failed: {}",
                    format_ureq_err(e)
                ))
            })?;
        let parsed: SearchTracksResponse = resp
            .into_json()
            .map_err(|e| StreamError::Http(format!("bad v1 playlist tracks JSON: {e}")))?;
        Ok(parsed.items.into_iter().map(api_track_to_meta).collect())
    }

    fn get_playlist_tracks_v2(
        &self,
        sess: &TidalSession,
        playlist_id: &str,
    ) -> Result<Vec<TrackMeta>> {
        let url = format!(
            "{}/playlists/{}",
            self.app.openapi_base.trim_end_matches('/'),
            playlist_id
        );
        let resp = self
            .agent
            .get(&url)
            .set(
                "Authorization",
                &format!("{} {}", sess.token_type, sess.access_token),
            )
            .set("Accept", "application/vnd.api+json")
            .query("countryCode", &sess.country_code)
            .query(
                "include",
                "items,items.artists,items.albums,items.albums.coverArt",
            )
            .call()
            .map_err(|e| {
                StreamError::Http(format!(
                    "TIDAL v2 playlist items failed: {}",
                    format_ureq_err(e)
                ))
            })?;
        let doc: serde_json::Value = resp
            .into_json()
            .map_err(|e| StreamError::Http(format!("bad v2 playlist JSON: {e}")))?;
        Ok(parse_v2_collection_tracks(
            &doc,
            "/data/relationships/items/data",
            200,
        ))
    }

    pub fn get_album_tracks(&mut self, album_id: &str) -> Result<Vec<TrackMeta>> {
        self.with_auth_retry(|this, sess| match this.active_mode(sess) {
            ApiMode::V1 => this.get_album_tracks_v1(sess, album_id),
            ApiMode::V2 => this.get_album_tracks_v2(sess, album_id),
        })
    }

    fn get_album_tracks_v1(&self, sess: &TidalSession, album_id: &str) -> Result<Vec<TrackMeta>> {
        let url = format!(
            "{}/albums/{}/tracks",
            self.app.api_base.trim_end_matches('/'),
            album_id
        );
        let resp = self
            .agent
            .get(&url)
            .set(
                "Authorization",
                &format!("{} {}", sess.token_type, sess.access_token),
            )
            .query("limit", "100")
            .query("countryCode", &sess.country_code)
            .call()
            .map_err(|e| {
                StreamError::Http(format!(
                    "TIDAL v1 album tracks failed: {}",
                    format_ureq_err(e)
                ))
            })?;
        let parsed: SearchTracksResponse = resp
            .into_json()
            .map_err(|e| StreamError::Http(format!("bad v1 album tracks JSON: {e}")))?;
        Ok(parsed.items.into_iter().map(api_track_to_meta).collect())
    }

    fn get_album_tracks_v2(&self, sess: &TidalSession, album_id: &str) -> Result<Vec<TrackMeta>> {
        let url = format!(
            "{}/albums/{}",
            self.app.openapi_base.trim_end_matches('/'),
            album_id
        );
        let resp = self
            .agent
            .get(&url)
            .set(
                "Authorization",
                &format!("{} {}", sess.token_type, sess.access_token),
            )
            .set("Accept", "application/vnd.api+json")
            .query("countryCode", &sess.country_code)
            .query("include", "items,items.artists,coverArt")
            .call()
            .map_err(|e| {
                StreamError::Http(format!(
                    "TIDAL v2 album items failed: {}",
                    format_ureq_err(e)
                ))
            })?;
        let doc: serde_json::Value = resp
            .into_json()
            .map_err(|e| StreamError::Http(format!("bad v2 album JSON: {e}")))?;
        Ok(parse_v2_album_tracks(&doc))
    }

    pub fn favorite_tracks(&mut self, limit: usize) -> Result<Vec<TrackMeta>> {
        self.with_auth_retry(|this, sess| match this.active_mode(sess) {
            ApiMode::V1 => this.favorite_tracks_v1(sess, limit),
            ApiMode::V2 => this.favorite_tracks_v2(sess, limit),
        })
    }

    fn favorite_tracks_v1(&self, sess: &TidalSession, limit: usize) -> Result<Vec<TrackMeta>> {
        let uid = sess
            .user_id
            .ok_or_else(|| StreamError::Auth("session missing user_id".into()))?;
        let url = format!(
            "{}/users/{uid}/favorites/tracks",
            self.app.api_base.trim_end_matches('/')
        );
        let resp = self
            .agent
            .get(&url)
            .set(
                "Authorization",
                &format!("{} {}", sess.token_type, sess.access_token),
            )
            .query("limit", &limit.clamp(1, 100).to_string())
            .query("order", "DATE")
            .query("orderDirection", "DESC")
            .query("countryCode", &sess.country_code)
            .call()
            .map_err(|e| {
                StreamError::Http(format!(
                    "TIDAL v1 favorite tracks failed: {}",
                    format_ureq_err(e)
                ))
            })?;
        let doc: serde_json::Value = resp
            .into_json()
            .map_err(|e| StreamError::Http(format!("bad v1 favorite tracks JSON: {e}")))?;
        Ok(parse_v1_favorite_tracks(&doc))
    }

    #[allow(clippy::result_large_err)]
    fn v2_get_json(
        &self,
        sess: &TidalSession,
        path: &str,
        params: &[(&str, &str)],
    ) -> std::result::Result<serde_json::Value, ureq::Error> {
        let url = format!("{}{}", self.app.openapi_base.trim_end_matches('/'), path);
        let mut req = self
            .agent
            .get(&url)
            .set(
                "Authorization",
                &format!("{} {}", sess.token_type, sess.access_token),
            )
            .set("Accept", "application/vnd.api+json");
        for (k, v) in params {
            req = req.query(k, v);
        }
        let resp = req.call()?;
        resp.into_json()
            .map_err(|e| ureq::Error::from(std::io::Error::new(std::io::ErrorKind::InvalidData, e)))
    }

    fn v2_fetch_collection_doc(
        &self,
        sess: &TidalSession,
        candidates: &[(&str, &str, &str)],
        label: &str,
    ) -> Result<(serde_json::Value, &'static str)> {
        let mut last_err: Option<ureq::Error> = None;
        for &(path, include, pointer) in candidates {
            let params = [
                ("countryCode", sess.country_code.as_str()),
                ("include", include),
            ];
            match self.v2_get_json(sess, path, &params) {
                Ok(doc) => {
                    let ptr: &'static str = if pointer == "/data" {
                        "/data"
                    } else if pointer == "/data/relationships/tracks/data" {
                        "/data/relationships/tracks/data"
                    } else {
                        "/data/relationships/albums/data"
                    };
                    return Ok((doc, ptr));
                }
                Err(ureq::Error::Status(code, resp)) if matches!(code, 400 | 404 | 405) => {
                    last_err = Some(ureq::Error::Status(code, resp));
                }
                Err(e) => {
                    return Err(StreamError::Http(format!(
                        "{label}: {}",
                        format_ureq_err(e)
                    )));
                }
            }
        }
        let detail = last_err
            .map(format_ureq_err)
            .unwrap_or_else(|| "no collection endpoint matched".into());
        Err(StreamError::Http(format!("{label}: {detail}")))
    }

    fn hydrate_tracks_v2(&self, sess: &TidalSession, ids: &[String]) -> HashMap<String, TrackMeta> {
        let mut out = HashMap::new();
        for chunk in ids.chunks(20) {
            if chunk.is_empty() {
                continue;
            }
            let joined = chunk.join(",");
            let params = [
                ("filter[id]", joined.as_str()),
                ("countryCode", sess.country_code.as_str()),
                ("include", "artists,albums,albums.coverArt"),
            ];
            let Ok(doc) = self.v2_get_json(sess, "/tracks", &params) else {
                continue;
            };
            for tm in parse_v2_data_tracks(&doc) {
                out.insert(tm.id.clone(), tm);
            }
        }
        out
    }

    fn hydrate_albums_v2(&self, sess: &TidalSession, ids: &[String]) -> HashMap<String, AlbumMeta> {
        let mut out = HashMap::new();
        for chunk in ids.chunks(20) {
            if chunk.is_empty() {
                continue;
            }
            let joined = chunk.join(",");
            let params = [
                ("filter[id]", joined.as_str()),
                ("countryCode", sess.country_code.as_str()),
                ("include", "artists,coverArt"),
            ];
            let Ok(doc) = self.v2_get_json(sess, "/albums", &params) else {
                continue;
            };
            for am in parse_v2_data_albums(&doc) {
                out.insert(am.id.clone(), am);
            }
        }
        out
    }

    fn favorite_tracks_v2(&self, sess: &TidalSession, limit: usize) -> Result<Vec<TrackMeta>> {
        let uid_str = sess.user_id.map(|u| u.to_string());
        let p_rel = uid_str
            .as_deref()
            .map(|u| format!("/userCollections/{u}/relationships/tracks"));
        let p_res = uid_str.as_deref().map(|u| format!("/userCollections/{u}"));
        let mut candidates: Vec<(&str, &str, &str)> = vec![(
            "/userCollectionTracks/me/relationships/items",
            "items",
            "/data",
        )];
        if let Some(ref p) = p_rel {
            candidates.push((p.as_str(), "tracks", "/data"));
        }
        if let Some(ref p) = p_res {
            candidates.push((p.as_str(), "tracks", "/data/relationships/tracks/data"));
        }
        let (doc, pointer) =
            self.v2_fetch_collection_doc(sess, &candidates, "TIDAL favorite tracks")?;
        let ids = extract_v2_ref_ids(&doc, pointer, limit);
        let parsed = parse_v2_collection_tracks(&doc, pointer, limit);
        let need_hydrate = !ids.is_empty()
            && (parsed.len() < ids.len()
                || parsed.iter().any(|t| {
                    t.artist == "Unknown" || t.album == "Unknown" || t.cover_url.is_none()
                }));
        if !need_hydrate {
            return Ok(parsed);
        }
        let mut hydrated = self.hydrate_tracks_v2(sess, &ids);
        let mut fallback: HashMap<String, TrackMeta> =
            parsed.into_iter().map(|t| (t.id.clone(), t)).collect();
        let mut out = Vec::with_capacity(ids.len());
        for id in ids {
            if let Some(tm) = hydrated.remove(&id).or_else(|| fallback.remove(&id)) {
                out.push(tm);
            }
        }
        Ok(out)
    }

    pub fn favorite_albums(&mut self, limit: usize) -> Result<Vec<AlbumMeta>> {
        self.with_auth_retry(|this, sess| match this.active_mode(sess) {
            ApiMode::V1 => this.favorite_albums_v1(sess, limit),
            ApiMode::V2 => this.favorite_albums_v2(sess, limit),
        })
    }

    fn favorite_albums_v1(&self, sess: &TidalSession, limit: usize) -> Result<Vec<AlbumMeta>> {
        let uid = sess
            .user_id
            .ok_or_else(|| StreamError::Auth("session missing user_id".into()))?;
        let url = format!(
            "{}/users/{uid}/favorites/albums",
            self.app.api_base.trim_end_matches('/')
        );
        let resp = self
            .agent
            .get(&url)
            .set(
                "Authorization",
                &format!("{} {}", sess.token_type, sess.access_token),
            )
            .query("limit", &limit.clamp(1, 100).to_string())
            .query("order", "DATE")
            .query("orderDirection", "DESC")
            .query("countryCode", &sess.country_code)
            .call()
            .map_err(|e| {
                StreamError::Http(format!(
                    "TIDAL v1 favorite albums failed: {}",
                    format_ureq_err(e)
                ))
            })?;
        let doc: serde_json::Value = resp
            .into_json()
            .map_err(|e| StreamError::Http(format!("bad v1 favorite albums JSON: {e}")))?;
        Ok(parse_v1_albums_list(&doc))
    }

    fn favorite_albums_v2(&self, sess: &TidalSession, limit: usize) -> Result<Vec<AlbumMeta>> {
        let uid_str = sess.user_id.map(|u| u.to_string());
        let p_rel = uid_str
            .as_deref()
            .map(|u| format!("/userCollections/{u}/relationships/albums"));
        let p_res = uid_str.as_deref().map(|u| format!("/userCollections/{u}"));
        let mut candidates: Vec<(&str, &str, &str)> = vec![(
            "/userCollectionAlbums/me/relationships/items",
            "items",
            "/data",
        )];
        if let Some(ref p) = p_rel {
            candidates.push((p.as_str(), "albums", "/data"));
        }
        if let Some(ref p) = p_res {
            candidates.push((p.as_str(), "albums", "/data/relationships/albums/data"));
        }
        let (doc, pointer) =
            self.v2_fetch_collection_doc(sess, &candidates, "TIDAL favorite albums")?;
        let ids = extract_v2_ref_ids(&doc, pointer, limit);
        let parsed = parse_v2_albums_from_refs(&doc, pointer, limit);
        let need_hydrate = !ids.is_empty()
            && (parsed.len() < ids.len()
                || parsed
                    .iter()
                    .any(|a| a.artist == "Unknown" || a.cover_url.is_none()));
        if !need_hydrate {
            return Ok(parsed);
        }
        let mut hydrated = self.hydrate_albums_v2(sess, &ids);
        let mut fallback: HashMap<String, AlbumMeta> =
            parsed.into_iter().map(|a| (a.id.clone(), a)).collect();
        let mut out = Vec::with_capacity(ids.len());
        for id in ids {
            if let Some(am) = hydrated.remove(&id).or_else(|| fallback.remove(&id)) {
                out.push(am);
            }
        }
        Ok(out)
    }

    pub fn get_track(&mut self, track_id: &str) -> Result<TrackMeta> {
        self.with_auth_retry(|this, sess| match this.active_mode(sess) {
            ApiMode::V2 => this.get_track_v2(sess, track_id),
            ApiMode::V1 => this.get_track_v1(sess, track_id),
        })
    }

    fn get_track_v1(&self, sess: &TidalSession, track_id: &str) -> Result<TrackMeta> {
        let url = format!(
            "{}/tracks/{}",
            self.app.api_base.trim_end_matches('/'),
            track_id
        );
        let resp = self
            .agent
            .get(&url)
            .set(
                "Authorization",
                &format!("{} {}", sess.token_type, sess.access_token),
            )
            .query("countryCode", &sess.country_code)
            .call()
            .map_err(|e| {
                StreamError::Http(format!(
                    "TIDAL v1 track lookup failed: {}",
                    format_ureq_err(e)
                ))
            })?;
        let t: ApiTrack = resp
            .into_json()
            .map_err(|e| StreamError::Http(format!("bad track JSON: {e}")))?;
        Ok(api_track_to_meta(t))
    }

    fn get_track_v2(&self, sess: &TidalSession, track_id: &str) -> Result<TrackMeta> {
        let url = format!(
            "{}/tracks/{}",
            self.app.openapi_base.trim_end_matches('/'),
            track_id
        );
        let resp = self
            .agent
            .get(&url)
            .set(
                "Authorization",
                &format!("{} {}", sess.token_type, sess.access_token),
            )
            .set("Accept", "application/vnd.api+json")
            .query("countryCode", &sess.country_code)
            .query("include", "artists,albums,albums.coverArt")
            .call()
            .map_err(|e| {
                StreamError::Http(format!(
                    "TIDAL v2 track lookup failed: {}",
                    format_ureq_err(e)
                ))
            })?;
        let doc: serde_json::Value = resp
            .into_json()
            .map_err(|e| StreamError::Http(format!("bad v2 track JSON: {e}")))?;
        parse_v2_single_track(&doc)
            .ok_or_else(|| StreamError::Http(format!("track {track_id} missing in v2 response")))
    }

    /// Resolve a playable stream (official v2 `/trackManifests/{id}` or v1 `playbackinfopostpaywall`).
    pub fn resolve_stream(&mut self, track_id: &str, quality: AudioQuality) -> Result<StreamPlan> {
        let track = self.get_track(track_id)?;
        self.with_auth_retry(|this, sess| match this.active_mode(sess) {
            ApiMode::V2 => this.resolve_stream_v2(sess, track.clone(), quality),
            ApiMode::V1 => this.resolve_stream_v1(sess, track.clone(), quality),
        })
    }

    fn resolve_stream_v2(
        &self,
        sess: &TidalSession,
        mut track: TrackMeta,
        quality: AudioQuality,
    ) -> Result<StreamPlan> {
        let formats = match quality {
            AudioQuality::HiRes => "FLAC_HIRES,FLAC,AACLC",
            AudioQuality::Lossless => "FLAC,AACLC",
            AudioQuality::High => "AACLC,HEAACV1",
            AudioQuality::Low => "HEAACV1",
        };
        let url = format!(
            "{}/trackManifests/{}",
            self.app.openapi_base.trim_end_matches('/'),
            track.id
        );
        let resp = self
            .agent
            .get(&url)
            .set(
                "Authorization",
                &format!("{} {}", sess.token_type, sess.access_token),
            )
            .set("Accept", "application/vnd.api+json")
            .query("manifestType", "MPEG_DASH")
            .query("formats", formats)
            .query("uriScheme", "DATA")
            .query("usage", "PLAYBACK")
            .query("adaptive", "false")
            .call()
            .map_err(|e| StreamError::Http(format!("TIDAL stream: {}", format_ureq_err(e))))?;

        let doc: serde_json::Value = resp
            .into_json()
            .map_err(|e| StreamError::Manifest(format!("bad v2 trackManifests JSON: {e}")))?;
        let attrs = doc.pointer("/data/attributes").ok_or_else(|| {
            StreamError::Manifest("v2 trackManifests missing data.attributes".into())
        })?;
        let uri = attrs.get("uri").and_then(|v| v.as_str()).ok_or_else(|| {
            StreamError::Manifest("v2 trackManifests missing attributes.uri".into())
        })?;

        let source = resolve_v2_manifest_uri(&self.agent, uri)?;
        let mut got_formats = attrs
            .get("formats")
            .and_then(|v| v.as_array())
            .and_then(|arr| arr.first())
            .and_then(|v| v.as_str())
            .unwrap_or(quality.tidal_api_name())
            .to_string();

        let presentation = attrs
            .get("trackPresentation")
            .and_then(|v| v.as_str())
            .unwrap_or("FULL");
        if presentation.eq_ignore_ascii_case("PREVIEW") {
            let preview_s = dash_duration_s(&source).unwrap_or(30);
            eprintln!(
                "capstan-stream: TIDAL v2 served PREVIEW ({preview_s}s) for track {} ({})",
                track.id, track.title
            );
            if track.duration_s == 0 || preview_s < track.duration_s {
                track.duration_s = preview_s;
            }
            if !got_formats.to_ascii_uppercase().contains("PREVIEW") {
                got_formats = format!("{got_formats} · PREVIEW");
            }
        }

        Ok(StreamPlan {
            track,
            source,
            quality: got_formats,
            sample_rate_hint: None,
            bit_depth_hint: None,
            replaygain_db: attrs
                .pointer("/trackAudioNormalizationData/replayGain")
                .and_then(|v| v.as_f64())
                .map(|x| x as f32),
            peak: attrs
                .pointer("/trackAudioNormalizationData/peakAmplitude")
                .and_then(|v| v.as_f64())
                .map(|x| x as f32),
        })
    }

    fn resolve_stream_v1(
        &self,
        sess: &TidalSession,
        track: TrackMeta,
        quality: AudioQuality,
    ) -> Result<StreamPlan> {
        let mut last_err = None;
        for q in quality.fallback_chain() {
            let url = format!(
                "{}/tracks/{}/playbackinfopostpaywall",
                self.app.api_base.trim_end_matches('/'),
                track.id
            );
            let res = self
                .agent
                .get(&url)
                .set(
                    "Authorization",
                    &format!("{} {}", sess.token_type, sess.access_token),
                )
                .query("playbackmode", "STREAM")
                .query("assetpresentation", "FULL")
                .query("audioquality", q.tidal_api_name())
                .query("countryCode", &sess.country_code)
                .call();

            match res {
                Ok(resp) => {
                    let info: PlaybackInfoResponse = match resp.into_json() {
                        Ok(v) => v,
                        Err(e) => {
                            last_err =
                                Some(StreamError::Manifest(format!("bad playbackinfo JSON: {e}")));
                            continue;
                        }
                    };
                    match parse_tidal_manifest(&info.manifest_mime_type, &info.manifest) {
                        Ok(source) => {
                            return Ok(StreamPlan {
                                track,
                                source,
                                quality: info.audio_quality,
                                sample_rate_hint: info.sample_rate,
                                bit_depth_hint: info.bit_depth,
                                replaygain_db: info.track_replay_gain,
                                peak: info.track_peak_amplitude,
                            });
                        }
                        Err(e) => {
                            // Try next lower quality tier if a manifest is encrypted/unsupported.
                            last_err = Some(e);
                            continue;
                        }
                    }
                }
                Err(e) => {
                    let msg = format_ureq_err(e);
                    let fatal = msg.contains("HTTP 401")
                        || msg.contains("HTTP 404")
                        || is_transport_err(&msg);
                    let err = StreamError::Http(format!(
                        "playbackinfopostpaywall ({}) failed: {msg}",
                        q.tidal_api_name()
                    ));
                    if fatal {
                        return Err(err);
                    }
                    last_err = Some(err);
                }
            }
        }
        Err(last_err.unwrap_or_else(|| StreamError::Http("no playback quality succeeded".into())))
    }
}

impl MusicProvider for TidalClient {
    fn service_id(&self) -> ServiceId {
        ServiceId::Tidal
    }

    fn list_playlists(&mut self) -> Result<Vec<PlaylistMeta>> {
        TidalClient::list_playlists(self)
    }

    fn get_playlist_tracks(&mut self, playlist_id: &str) -> Result<Vec<TrackMeta>> {
        TidalClient::get_playlist_tracks(self, playlist_id)
    }

    fn get_album_tracks(&mut self, album_id: &str) -> Result<Vec<TrackMeta>> {
        TidalClient::get_album_tracks(self, album_id)
    }

    fn favorite_tracks(&mut self, limit: usize) -> Result<Vec<TrackMeta>> {
        TidalClient::favorite_tracks(self, limit)
    }

    fn favorite_albums(&mut self, limit: usize) -> Result<Vec<AlbumMeta>> {
        TidalClient::favorite_albums(self, limit)
    }

    fn search_tracks(&mut self, query: &str, limit: usize) -> Result<Vec<TrackMeta>> {
        TidalClient::search_tracks(self, query, limit)
    }

    fn search_albums(&mut self, query: &str, limit: usize) -> Result<Vec<AlbumMeta>> {
        TidalClient::search_albums(self, query, limit)
    }

    fn get_track(&mut self, track_id: &str) -> Result<TrackMeta> {
        TidalClient::get_track(self, track_id)
    }

    fn resolve_stream(&mut self, track_id: &str, quality: AudioQuality) -> Result<StreamPlan> {
        TidalClient::resolve_stream(self, track_id, quality)
    }

    fn fetch_display_name(&mut self) -> Result<Option<String>> {
        TidalClient::fetch_display_name(self)
    }
}

fn is_transport_err(msg: &str) -> bool {
    let lower = msg.to_ascii_lowercase();
    [
        "dns failed",
        "connection failed",
        "connection refused",
        "timed out",
        "network error",
    ]
    .iter()
    .any(|m| lower.contains(m))
}

fn percent_decode(s: &str) -> String {
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            if let (Some(hi), Some(lo)) = (
                (bytes[i + 1] as char).to_digit(16),
                (bytes[i + 2] as char).to_digit(16),
            ) {
                out.push(((hi << 4) | lo) as u8);
                i += 3;
                continue;
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn resolve_v2_manifest_uri(agent: &ureq::Agent, uri: &str) -> Result<StreamSource> {
    if let Some(rest) = uri.strip_prefix("data:") {
        let (meta, payload) = rest
            .split_once(',')
            .ok_or_else(|| StreamError::Manifest("malformed data: manifest URI".into()))?;
        let raw_mime = meta.split(';').next().unwrap_or("").trim();
        let mime = if raw_mime.is_empty() {
            "application/dash+xml"
        } else {
            raw_mime
        };
        if meta.contains(";base64") {
            return parse_tidal_manifest(mime, payload);
        }
        let decoded = percent_decode(payload);
        if mime.contains("json") || decoded.trim_start().starts_with('{') {
            let b64 = base64::engine::general_purpose::STANDARD.encode(decoded.as_bytes());
            return parse_tidal_manifest("application/vnd.tidal.bts", &b64);
        }
        return parse_dash_mpd(&decoded);
    }
    if uri.starts_with("http://") || uri.starts_with("https://") {
        let resp = agent.get(uri).call().map_err(|e| {
            StreamError::Manifest(format!(
                "fetching manifest URI failed: {}",
                format_ureq_err(e)
            ))
        })?;
        let ctype = resp.content_type().to_string();
        let body = resp
            .into_string()
            .map_err(|e| StreamError::Manifest(format!("reading manifest URI failed: {e}")))?;
        if ctype.contains("json") || body.trim_start().starts_with('{') {
            let b64 = base64::engine::general_purpose::STANDARD.encode(body.as_bytes());
            return parse_tidal_manifest("application/vnd.tidal.bts", &b64);
        }
        return parse_dash_mpd(&body);
    }
    Err(StreamError::Manifest(format!(
        "unsupported v2 manifest URI scheme: {uri}"
    )))
}

fn parse_v2_search_tracks(doc: &serde_json::Value, limit: usize) -> Vec<TrackMeta> {
    parse_v2_collection_tracks(doc, "/data/0/relationships/tracks/data", limit)
}

fn parse_v2_collection_tracks(
    doc: &serde_json::Value,
    order_pointer: &str,
    limit: usize,
) -> Vec<TrackMeta> {
    let Some(inc) = doc.get("included").and_then(|v| v.as_array()) else {
        return Vec::new();
    };
    let (artists, albums) = index_v2_included(inc);
    let mut by_id: HashMap<String, TrackMeta> = HashMap::new();
    let mut fallback_order = Vec::new();
    for item in inc {
        if item.get("type").and_then(|v| v.as_str()) == Some("tracks") {
            if let Some(tm) = v2_track_obj_to_meta(item, &artists, &albums) {
                fallback_order.push(tm.id.clone());
                by_id.insert(tm.id.clone(), tm);
            }
        }
    }
    let ordered_ids: Vec<String> = doc
        .pointer(order_pointer)
        .and_then(|v| v.as_array())
        .map(|arr| {
            arr.iter()
                .filter_map(|x| x.get("id").and_then(|i| i.as_str()).map(String::from))
                .collect()
        })
        .filter(|v: &Vec<String>| !v.is_empty())
        .unwrap_or(fallback_order);

    let mut out = Vec::new();
    for tid in ordered_ids {
        if let Some(tm) = by_id.remove(&tid) {
            out.push(tm);
            if out.len() >= limit {
                break;
            }
        }
    }
    out
}

fn parse_v2_album_tracks(doc: &serde_json::Value) -> Vec<TrackMeta> {
    let mut tracks = parse_v2_collection_tracks(doc, "/data/relationships/items/data", 200);
    let album_title = doc
        .pointer("/data/attributes/title")
        .and_then(|v| v.as_str())
        .map(String::from);
    let inc = doc
        .get("included")
        .and_then(|v| v.as_array())
        .map(Vec::as_slice)
        .unwrap_or(&[]);
    let artworks = index_v2_artworks(inc);
    let album_cover = doc
        .pointer("/data/relationships/coverArt/data/0/id")
        .and_then(|v| v.as_str())
        .and_then(|aid| artworks.get(aid).cloned());

    for (idx, t) in tracks.iter_mut().enumerate() {
        t.track_number = Some((idx + 1) as u32);
        if let Some(ref title) = album_title {
            if t.album == "Unknown" {
                t.album = title.clone();
            }
        }
        if t.cover_url.is_none() {
            t.cover_url = album_cover.clone();
        }
    }
    tracks
}

fn index_v2_artworks(inc: &[serde_json::Value]) -> HashMap<String, String> {
    let mut artworks = HashMap::new();
    for item in inc {
        if item.get("type").and_then(|v| v.as_str()) != Some("artworks") {
            continue;
        }
        let Some(id) = item.get("id").and_then(|v| v.as_str()) else {
            continue;
        };
        if let Some(files) = item.pointer("/attributes/files").and_then(|v| v.as_array()) {
            // Pick ~640px cover (ideal for 720x1280 portrait screen) or closest available
            let chosen = files
                .iter()
                .filter_map(|f| {
                    let href = f.get("href").and_then(|v| v.as_str())?;
                    let w = f
                        .pointer("/meta/width")
                        .and_then(|v| v.as_u64())
                        .unwrap_or(1080);
                    Some((w, href))
                })
                .min_by_key(|(w, _)| (*w as i64 - 640).abs());
            if let Some((_, href)) = chosen {
                artworks.insert(id.to_string(), href.to_string());
            }
        }
    }
    artworks
}

fn parse_v2_single_track(doc: &serde_json::Value) -> Option<TrackMeta> {
    let data = doc.get("data")?;
    let inc = doc
        .get("included")
        .and_then(|v| v.as_array())
        .map(Vec::as_slice)
        .unwrap_or(&[]);
    let (artists, albums) = index_v2_included(inc);
    v2_track_obj_to_meta(data, &artists, &albums)
}

type V2IncludedIndex = (
    HashMap<String, String>,
    HashMap<String, (String, Option<String>)>,
);

fn index_v2_included(inc: &[serde_json::Value]) -> V2IncludedIndex {
    let artworks = index_v2_artworks(inc);
    let mut artists = HashMap::new();
    let mut albums = HashMap::new();
    for item in inc {
        let kind = item.get("type").and_then(|v| v.as_str()).unwrap_or("");
        let id = item.get("id").and_then(|v| v.as_str()).unwrap_or("");
        if id.is_empty() {
            continue;
        }
        match kind {
            "artists" => {
                if let Some(name) = item.pointer("/attributes/name").and_then(|v| v.as_str()) {
                    artists.insert(id.to_string(), name.to_string());
                }
            }
            "albums" => {
                let title = item
                    .pointer("/attributes/title")
                    .and_then(|v| v.as_str())
                    .unwrap_or("Unknown")
                    .to_string();
                let cover = item
                    .pointer("/relationships/coverArt/data/0/id")
                    .and_then(|v| v.as_str())
                    .and_then(|aid| artworks.get(aid).cloned())
                    .or_else(|| {
                        item.pointer("/attributes/imageLinks")
                            .and_then(|v| v.as_array())
                            .and_then(|arr| arr.last())
                            .and_then(|x| x.get("href"))
                            .and_then(|x| x.as_str())
                            .map(|s| s.to_string())
                    });
                albums.insert(id.to_string(), (title, cover));
            }
            _ => {}
        }
    }
    (artists, albums)
}

fn v2_track_obj_to_meta(
    obj: &serde_json::Value,
    artists: &HashMap<String, String>,
    albums: &HashMap<String, (String, Option<String>)>,
) -> Option<TrackMeta> {
    let id = obj.get("id")?.as_str()?.to_string();
    let attrs = obj.get("attributes")?;
    let title = attrs.get("title")?.as_str()?.to_string();
    let duration_s = attrs
        .get("duration")
        .and_then(|v| v.as_str())
        .map(parse_iso8601_duration)
        .unwrap_or(0);

    let artist_names: Vec<String> = obj
        .pointer("/relationships/artists/data")
        .and_then(|v| v.as_array())
        .map(|arr| {
            arr.iter()
                .filter_map(|x| x.get("id").and_then(|i| i.as_str()))
                .filter_map(|aid| artists.get(aid).cloned())
                .collect()
        })
        .unwrap_or_default();
    let artist = if artist_names.is_empty() {
        "Unknown".to_string()
    } else {
        artist_names.join(", ")
    };

    let (album, cover_url) = obj
        .pointer("/relationships/albums/data")
        .and_then(|v| v.as_array())
        .and_then(|arr| arr.first())
        .and_then(|x| x.get("id").and_then(|i| i.as_str()))
        .and_then(|albid| albums.get(albid).cloned())
        .unwrap_or_else(|| ("Unknown".to_string(), None));

    let quality_tag = attrs
        .get("mediaTags")
        .and_then(|v| v.as_array())
        .map(|arr| {
            arr.iter()
                .filter_map(|x| x.as_str())
                .collect::<Vec<_>>()
                .join(",")
        })
        .filter(|s| !s.is_empty());

    Some(TrackMeta {
        service: ServiceId::Tidal,
        id,
        title,
        artist,
        album,
        duration_s,
        cover_url,
        quality_tag,
        track_number: None,
    })
}

/// Parse ISO-8601 duration strings like `PT6M53S`, `PT1H2M3S`, or `PT3M45.5S` into seconds.
pub fn parse_iso8601_duration(s: &str) -> u64 {
    let s = s.trim().trim_start_matches('P').trim_start_matches('T');
    let mut total = 0u64;
    let mut num = 0u64;
    let mut in_frac = false;
    for ch in s.chars() {
        if let Some(d) = ch.to_digit(10) {
            if !in_frac {
                num = num * 10 + (d as u64);
            }
        } else if ch == '.' || ch == ',' {
            in_frac = true;
        } else {
            match ch {
                'H' => total += num * 3600,
                'M' => total += num * 60,
                'S' => total += num,
                _ => {}
            }
            num = 0;
            in_frac = false;
        }
    }
    total
}

fn tidal_cover_url(uuid: Option<&str>) -> Option<String> {
    let u = uuid?.trim();
    if u.is_empty() {
        return None;
    }
    Some(format!(
        "https://resources.tidal.com/images/{}/640x640.jpg",
        u.replace('-', "/")
    ))
}

fn parse_v1_playlists(doc: &serde_json::Value) -> Vec<PlaylistMeta> {
    let mut out = Vec::new();
    let Some(items) = doc.get("items").and_then(|v| v.as_array()) else {
        return out;
    };
    for entry in items {
        let obj = entry.get("item").unwrap_or(entry);
        let id = obj.get("uuid").or_else(|| obj.get("id")).and_then(|v| {
            v.as_str()
                .map(String::from)
                .or_else(|| v.as_u64().map(|n| n.to_string()))
        });
        let Some(id) = id.filter(|s| !s.is_empty()) else {
            continue;
        };
        out.push(PlaylistMeta {
            id,
            name: obj
                .get("title")
                .or_else(|| obj.get("name"))
                .and_then(|v| v.as_str())
                .unwrap_or("Untitled")
                .to_string(),
            description: obj
                .get("description")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string(),
            track_count: obj
                .get("numberOfTracks")
                .and_then(|v| v.as_u64())
                .unwrap_or(0),
            duration_s: obj.get("duration").and_then(|v| v.as_u64()).unwrap_or(0),
        });
    }
    out
}

fn parse_v1_favorite_tracks(doc: &serde_json::Value) -> Vec<TrackMeta> {
    let mut out = Vec::new();
    let Some(items) = doc.get("items").and_then(|v| v.as_array()) else {
        return out;
    };
    for entry in items {
        let obj = entry.get("item").unwrap_or(entry);
        if let Ok(t) = serde_json::from_value::<ApiTrack>(obj.clone()) {
            out.push(api_track_to_meta(t));
        }
    }
    out
}

fn parse_v1_albums_list(doc: &serde_json::Value) -> Vec<AlbumMeta> {
    let mut out = Vec::new();
    let Some(items) = doc.get("items").and_then(|v| v.as_array()) else {
        return out;
    };
    for entry in items {
        let obj = entry.get("item").unwrap_or(entry);
        let id = obj.get("id").and_then(|v| {
            v.as_u64()
                .map(|n| n.to_string())
                .or_else(|| v.as_str().map(String::from))
        });
        let Some(id) = id.filter(|s| !s.is_empty()) else {
            continue;
        };
        let artist = obj
            .get("artists")
            .and_then(|v| v.as_array())
            .map(|arr| {
                arr.iter()
                    .filter_map(|a| a.get("name").and_then(|n| n.as_str()))
                    .collect::<Vec<_>>()
                    .join(", ")
            })
            .filter(|s| !s.is_empty())
            .or_else(|| {
                obj.pointer("/artist/name")
                    .and_then(|v| v.as_str())
                    .map(String::from)
            })
            .unwrap_or_else(|| "Unknown".into());
        out.push(AlbumMeta {
            service: ServiceId::Tidal,
            id,
            title: obj
                .get("title")
                .and_then(|v| v.as_str())
                .unwrap_or("Untitled")
                .to_string(),
            artist,
            track_count: obj
                .get("numberOfTracks")
                .and_then(|v| v.as_u64())
                .unwrap_or(0),
            duration_s: obj.get("duration").and_then(|v| v.as_u64()).unwrap_or(0),
            cover_url: tidal_cover_url(obj.get("cover").and_then(|v| v.as_str())),
            quality_tag: obj
                .get("audioQuality")
                .and_then(|v| v.as_str())
                .map(String::from),
        });
    }
    out
}

fn dash_duration_s(source: &StreamSource) -> Option<u64> {
    match source {
        StreamSource::DashSegments {
            timescale,
            segment_durations,
            ..
        } if *timescale > 0 && !segment_durations.is_empty() => {
            let total: u128 = segment_durations.iter().map(|&d| d as u128).sum();
            let secs = (total as f64 / *timescale as f64).round() as u64;
            (secs > 0).then_some(secs)
        }
        _ => None,
    }
}

fn extract_v2_ref_ids(doc: &serde_json::Value, pointer: &str, limit: usize) -> Vec<String> {
    let mut seen = HashSet::new();
    let mut out = Vec::new();
    if let Some(arr) = doc.pointer(pointer).and_then(|v| v.as_array()) {
        for r in arr {
            if out.len() >= limit {
                break;
            }
            if let Some(id) = r.get("id").and_then(|v| v.as_str()) {
                if seen.insert(id.to_string()) {
                    out.push(id.to_string());
                }
            }
        }
    }
    out
}

fn parse_v2_data_tracks(doc: &serde_json::Value) -> Vec<TrackMeta> {
    let inc = doc
        .get("included")
        .and_then(|v| v.as_array())
        .map(Vec::as_slice)
        .unwrap_or(&[]);
    let (artists, albums) = index_v2_included(inc);
    let mut out = Vec::new();
    if let Some(arr) = doc.get("data").and_then(|v| v.as_array()) {
        for item in arr {
            if let Some(tm) = v2_track_obj_to_meta(item, &artists, &albums) {
                out.push(tm);
            }
        }
    }
    out
}

fn v2_album_obj_to_meta(
    al: &serde_json::Value,
    artists: &HashMap<String, String>,
    artworks: &HashMap<String, String>,
) -> Option<AlbumMeta> {
    let id = al.get("id").and_then(|v| v.as_str())?;
    let attrs = al.get("attributes");
    let title = attrs
        .and_then(|a| a.get("title"))
        .and_then(|v| v.as_str())
        .unwrap_or("Untitled")
        .to_string();
    let artist = al
        .pointer("/relationships/artists/data")
        .and_then(|v| v.as_array())
        .map(|arr| {
            arr.iter()
                .filter_map(|x| x.get("id").and_then(|i| i.as_str()))
                .filter_map(|aid| artists.get(aid))
                .cloned()
                .collect::<Vec<_>>()
                .join(", ")
        })
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "Unknown".into());
    let cover_url = al
        .pointer("/relationships/coverArt/data/0/id")
        .and_then(|v| v.as_str())
        .and_then(|cid| artworks.get(cid).cloned());
    Some(AlbumMeta {
        service: ServiceId::Tidal,
        id: id.to_string(),
        title,
        artist,
        track_count: attrs
            .and_then(|a| a.get("numberOfItems"))
            .and_then(|v| v.as_u64())
            .unwrap_or(0),
        duration_s: attrs
            .and_then(|a| a.get("duration"))
            .and_then(|v| v.as_str())
            .map(parse_iso8601_duration)
            .unwrap_or(0),
        cover_url,
        quality_tag: attrs
            .and_then(|a| a.get("mediaTags"))
            .and_then(|v| v.as_array())
            .and_then(|arr| arr.first())
            .and_then(|v| v.as_str())
            .map(String::from),
    })
}

fn parse_v2_data_albums(doc: &serde_json::Value) -> Vec<AlbumMeta> {
    let inc = doc
        .get("included")
        .and_then(|v| v.as_array())
        .map(Vec::as_slice)
        .unwrap_or(&[]);
    let (artists, _) = index_v2_included(inc);
    let artworks = index_v2_artworks(inc);
    let mut out = Vec::new();
    if let Some(arr) = doc.get("data").and_then(|v| v.as_array()) {
        for item in arr {
            if let Some(am) = v2_album_obj_to_meta(item, &artists, &artworks) {
                out.push(am);
            }
        }
    }
    out
}

fn parse_v2_search_albums(doc: &serde_json::Value, limit: usize) -> Vec<AlbumMeta> {
    parse_v2_albums_from_refs(doc, "/data/0/relationships/albums/data", limit)
}

fn parse_v2_albums_from_refs(
    doc: &serde_json::Value,
    pointer: &str,
    limit: usize,
) -> Vec<AlbumMeta> {
    let inc = doc
        .get("included")
        .and_then(|v| v.as_array())
        .map(Vec::as_slice)
        .unwrap_or(&[]);
    let (artists, _) = index_v2_included(inc);
    let artworks = index_v2_artworks(inc);
    let mut included_albums: HashMap<&str, &serde_json::Value> = HashMap::new();
    for item in inc {
        if item.get("type").and_then(|v| v.as_str()) == Some("albums") {
            if let Some(id) = item.get("id").and_then(|v| v.as_str()) {
                included_albums.insert(id, item);
            }
        }
    }
    let Some(refs) = doc.pointer(pointer).and_then(|v| v.as_array()) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for r in refs.iter().take(limit) {
        let Some(id) = r.get("id").and_then(|v| v.as_str()) else {
            continue;
        };
        let Some(al) = included_albums.get(id) else {
            continue;
        };
        if let Some(am) = v2_album_obj_to_meta(al, &artists, &artworks) {
            out.push(am);
        }
    }
    out
}

fn api_track_to_meta(t: ApiTrack) -> TrackMeta {
    let artist = if let Some(list) = t.artists {
        let names: Vec<String> = list.into_iter().map(|a| a.name).collect();
        if names.is_empty() {
            t.artist.map(|a| a.name).unwrap_or_else(|| "Unknown".into())
        } else {
            names.join(", ")
        }
    } else {
        t.artist.map(|a| a.name).unwrap_or_else(|| "Unknown".into())
    };
    let (album, cover_url) = match t.album {
        Some(a) => (a.title, tidal_cover_url(a.cover.as_deref())),
        None => ("Unknown".into(), None),
    };
    TrackMeta {
        service: ServiceId::Tidal,
        id: t.id.to_string(),
        title: t.title,
        artist,
        album,
        duration_s: t.duration,
        cover_url,
        quality_tag: t.audio_quality,
        track_number: t.track_number,
    }
}

fn extract_error_detail(body: &str) -> String {
    let trimmed = body.trim();
    if trimmed.is_empty() {
        return String::new();
    }
    if let Ok(v) = serde_json::from_str::<serde_json::Value>(trimmed) {
        if let Some(arr) = v.get("errors").and_then(|e| e.as_array()) {
            if let Some(first) = arr.first() {
                let detail = first
                    .get("detail")
                    .and_then(|s| s.as_str())
                    .or_else(|| first.get("title").and_then(|s| s.as_str()))
                    .or_else(|| first.get("code").and_then(|s| s.as_str()));
                if let Some(msg) = detail.map(str::trim).filter(|s| !s.is_empty()) {
                    return msg.to_string();
                }
            }
        }
        for key in ["userMessage", "error_description", "message", "error"] {
            if let Some(msg) = v
                .get(key)
                .and_then(|s| s.as_str())
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                return msg.to_string();
            }
        }
    }
    trimmed.to_string()
}

pub(crate) fn format_ureq_err(e: ureq::Error) -> String {
    match e {
        ureq::Error::Status(code, resp) => {
            let body = resp.into_string().unwrap_or_default();
            let detail = extract_error_detail(&body);
            if detail.is_empty() {
                format!("HTTP {code}")
            } else {
                format!("HTTP {code}: {detail}")
            }
        }
        other => other.to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{BufRead, BufReader, Write};
    use std::net::TcpListener;
    use std::thread;

    #[test]
    fn parses_iso_durations() {
        assert_eq!(parse_iso8601_duration("PT6M53S"), 413);
        assert_eq!(parse_iso8601_duration("PT1H2M3S"), 3723);
        assert_eq!(parse_iso8601_duration("PT45S"), 45);
        assert_eq!(parse_iso8601_duration("PT3M45.5S"), 225);
        assert_eq!(parse_iso8601_duration("PT0M12.9S"), 12);
    }

    #[test]
    fn extracts_json_api_error_detail() {
        let j = r#"{"errors":[{"status":"400","code":"INVALID_PARAMETER","detail":"Invalid include value"}]}"#;
        assert_eq!(extract_error_detail(j), "Invalid include value");
        assert_eq!(
            extract_error_detail(r#"{"userMessage":"Token expired"}"#),
            "Token expired"
        );
        assert_eq!(extract_error_detail("plain error"), "plain error");
    }

    #[test]
    fn v2_favorites_use_collection_items_and_hydrate_metadata() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let srv = thread::spawn(move || {
            for _ in 0..5 {
                let Ok((mut sock, _)) = listener.accept() else {
                    break;
                };
                let mut reader = BufReader::new(sock.try_clone().unwrap());
                let mut req_line = String::new();
                if reader.read_line(&mut req_line).unwrap_or(0) == 0 {
                    continue;
                }
                loop {
                    let mut h = String::new();
                    if reader.read_line(&mut h).unwrap_or(0) == 0 || h == "\r\n" {
                        break;
                    }
                }
                let path = req_line.split_whitespace().nth(1).unwrap_or("/");
                let (status, body) = if path
                    .starts_with("/v2/userCollectionAlbums/me/relationships/items")
                {
                    (
                        "200 OK",
                        r#"{"data":[{"id":"alb-1","type":"albums"}],"included":[{"id":"alb-1","type":"albums","attributes":{"title":"Kind of Blue","numberOfItems":5,"duration":"PT45M"}}]}"#,
                    )
                } else if path.starts_with("/v2/albums?") {
                    (
                        "200 OK",
                        r#"{"data":[{"id":"alb-1","type":"albums","attributes":{"title":"Kind of Blue","numberOfItems":5,"duration":"PT45M","mediaTags":["HIRES_LOSSLESS"]},"relationships":{"artists":{"data":[{"id":"art-1","type":"artists"}]},"coverArt":{"data":[{"id":"cov-1","type":"artworks"}]}}}],"included":[{"id":"art-1","type":"artists","attributes":{"name":"Miles Davis"}},{"id":"cov-1","type":"artworks","attributes":{"files":[{"href":"https://cdn.example/640.jpg","meta":{"width":640}}]}}]}"#,
                    )
                } else if path.starts_with("/v2/userCollectionTracks/me/relationships/items") {
                    // Simulate 404 on /userCollectionTracks/me -> must cleanly fall back to /userCollections/5/relationships/tracks
                    ("404 Not Found", r#"{"errors":[{"detail":"Not found"}]}"#)
                } else if path.starts_with("/v2/userCollections/5/relationships/tracks") {
                    (
                        "200 OK",
                        r#"{"data":[{"id":"trk-1","type":"tracks"}],"included":[{"id":"trk-1","type":"tracks","attributes":{"title":"So What","duration":"PT9M22S"}}]}"#,
                    )
                } else if path.starts_with("/v2/tracks?") {
                    (
                        "200 OK",
                        r#"{"data":[{"id":"trk-1","type":"tracks","attributes":{"title":"So What","duration":"PT9M22S","mediaTags":["HIRES_LOSSLESS"]},"relationships":{"artists":{"data":[{"id":"art-1","type":"artists"}]},"albums":{"data":[{"id":"alb-1","type":"albums"}]}}}],"included":[{"id":"art-1","type":"artists","attributes":{"name":"Miles Davis"}},{"id":"alb-1","type":"albums","attributes":{"title":"Kind of Blue"},"relationships":{"coverArt":{"data":[{"id":"cov-1","type":"artworks"}]}}},{"id":"cov-1","type":"artworks","attributes":{"files":[{"href":"https://cdn.example/640.jpg","meta":{"width":640}}]}}]}"#,
                    )
                } else {
                    ("404 Not Found", "{}")
                };
                let resp = format!(
                    "HTTP/1.1 {status}\r\nContent-Type: application/vnd.api+json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = sock.write_all(resp.as_bytes());
            }
        });

        let dir = std::env::temp_dir().join(format!("capstan-tidal-v2-fav-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let app = TidalAppConfig {
            client_id: "cid".into(),
            client_secret: String::new(),
            redirect_uri: Some("http://127.0.0.1:8765/callback".into()),
            api_mode: Some(ApiMode::V2),
            scope: None,
            login_base: format!("http://{addr}"),
            auth_base: format!("http://{addr}/oauth2"),
            api_base: format!("http://{addr}/v1"),
            openapi_base: format!("http://{addr}/v2"),
        };
        let mut client = TidalClient::new(app, Some(&dir)).unwrap();
        let sess = TidalSession {
            access_token: "tok".into(),
            refresh_token: None,
            token_type: "Bearer".into(),
            expires_at: u64::MAX,
            user_id: Some(5),
            country_code: "PT".into(),
            api_mode: Some(ApiMode::V2),
        };
        client.session = Some(sess);

        let albums = client.favorite_albums(20).unwrap();
        assert_eq!(albums.len(), 1);
        assert_eq!(albums[0].title, "Kind of Blue");
        assert_eq!(albums[0].artist, "Miles Davis");
        assert_eq!(
            albums[0].cover_url.as_deref(),
            Some("https://cdn.example/640.jpg")
        );

        let tracks = client.favorite_tracks(20).unwrap();
        assert_eq!(tracks.len(), 1);
        assert_eq!(tracks[0].title, "So What");
        assert_eq!(tracks[0].artist, "Miles Davis");
        assert_eq!(tracks[0].album, "Kind of Blue");
        assert_eq!(
            tracks[0].cover_url.as_deref(),
            Some("https://cdn.example/640.jpg")
        );

        srv.join().unwrap();
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn v2_resolve_stream_marks_preview_and_clamps_duration() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let mpd = r#"<MPD mediaPresentationDuration="PT30S"><Period><AdaptationSet mimeType="audio/mp4" codecs="flac"><Representation id="1" bandwidth="1000000"><SegmentTemplate timescale="44100" initialization="https://cdn.example/init.mp4" media="https://cdn.example/$Number$.m4s" startNumber="1"><SegmentTimeline><S d="441000" r="2"/></SegmentTimeline></SegmentTemplate></Representation></AdaptationSet></Period></MPD>"#;
        let b64 = base64::engine::general_purpose::STANDARD.encode(mpd);
        let manifest_body = format!(
            r#"{{"data":{{"id":"77","type":"trackManifests","attributes":{{"uri":"data:application/dash+xml;base64,{b64}","formats":["FLAC"],"trackPresentation":"PREVIEW"}}}}}}"#
        );
        let srv = thread::spawn(move || {
            let (mut sock, _) = listener.accept().unwrap();
            let mut reader = BufReader::new(sock.try_clone().unwrap());
            let mut req_line = String::new();
            let _ = reader.read_line(&mut req_line);
            loop {
                let mut h = String::new();
                if reader.read_line(&mut h).unwrap_or(0) == 0 || h == "\r\n" {
                    break;
                }
            }
            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/vnd.api+json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{manifest_body}",
                manifest_body.len()
            );
            let _ = sock.write_all(resp.as_bytes());
        });

        let dir =
            std::env::temp_dir().join(format!("capstan-tidal-v2-prev-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let app = TidalAppConfig {
            client_id: "cid".into(),
            client_secret: String::new(),
            redirect_uri: Some("http://127.0.0.1:8765/callback".into()),
            api_mode: Some(ApiMode::V2),
            scope: None,
            login_base: format!("http://{addr}"),
            auth_base: format!("http://{addr}/oauth2"),
            api_base: format!("http://{addr}/v1"),
            openapi_base: format!("http://{addr}/v2"),
        };
        let client = TidalClient::new(app, Some(&dir)).unwrap();
        let sess = TidalSession {
            access_token: "tok".into(),
            refresh_token: None,
            token_type: "Bearer".into(),
            expires_at: u64::MAX,
            user_id: Some(5),
            country_code: "PT".into(),
            api_mode: Some(ApiMode::V2),
        };
        let track = TrackMeta {
            service: ServiceId::Tidal,
            id: "77".into(),
            title: "Preview Song".into(),
            artist: "Artist".into(),
            album: "Album".into(),
            duration_s: 240,
            cover_url: None,
            quality_tag: None,
            track_number: None,
        };
        let plan = client
            .resolve_stream_v2(&sess, track, AudioQuality::Lossless)
            .unwrap();
        assert_eq!(plan.track.duration_s, 30);
        assert!(plan.quality.contains("PREVIEW"), "got {}", plan.quality);
        srv.join().unwrap();
        let _ = fs::remove_dir_all(&dir);
    }
}
