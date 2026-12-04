// SPDX-License-Identifier: MIT
use std::io::Write;

use serde::{Deserialize, Serialize};

use crate::account::Secret;
use crate::provider::{
    AlbumMeta, AudioQuality, PlayState, PlaylistMeta, ServiceId, StreamStatus, TrackMeta,
};
use crate::settings::{QualityPatch, StreamSettings};

/// Maximum incoming JSON-RPC request line length (512 KiB).
pub const MAX_REQ_BYTES: u64 = 512 * 1024;

#[derive(Debug, Deserialize, Serialize)]
#[serde(tag = "cmd", rename_all = "snake_case")]
pub enum DaemonRequest {
    Status,
    Play {
        service: ServiceId,
        track_id: String,
        /// Omitted: the service's `quality` setting.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        quality: Option<AudioQuality>,
    },
    PlayQueue {
        service: ServiceId,
        track_ids: Vec<String>,
        #[serde(default)]
        index: usize,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        quality: Option<AudioQuality>,
        /// Optional metadata for each track in `track_ids` (speeds up buffering UI and populates `get_queue`).
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        tracks: Vec<TrackMeta>,
    },
    /// Jump directly to an index in the active queue.
    PlayIndex {
        index: usize,
    },
    /// Seek within the active track to `position_s` (seconds from start).
    Seek {
        position_s: f64,
    },
    /// Return the active queue (service, current index, and track metadata).
    GetQueue,
    /// Remove a single track from the active queue by index.
    RemoveQueueIndex {
        index: usize,
    },
    /// Clear the active queue and stop playback.
    ClearQueue,
    /// Browse / search TIDAL or Qobuz directly over stream.sock without forking a CLI subprocess.
    /// `kind`: "playlists" | "playlist_tracks" | "album_tracks" | "favorite_tracks" | "favorite_albums"
    ///       | "search_tracks" | "search_albums".
    Browse {
        service: ServiceId,
        kind: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        id: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        query: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        limit: Option<usize>,
    },
    Pause,
    Resume,
    Next,
    Prev,
    Stop,
    /// Read-only: per-service signed_in / offline / error code, plus services_rev. Never tokens or upstream text.
    Services,
    /// Sent by `capstan-stream tidal|qobuz login` after it saved a session: re-check and bump services_rev.
    ReloadSessions,
    /// capstan-stream's own settings (`settings::StreamSettings`): `{"settings":{"dsee":false},"settings_rev":N}`.
    GetSettings,
    /// Set any subset of the settings, e.g. `{"cmd":"set_settings","dsee":true}`; saved, then answered like
    /// `get_settings`. Applies from the next track.
    SetSettings {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        dsee: Option<bool>,
        /// Per-service default quality, e.g. `{"quality":{"tidal":"cd"}}` (hi_res / cd / lossy).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        quality: Option<QualityPatch>,
    },
    /// Per service: signed_in / offline / error, the display name and any in-app login's progress
    /// (`account::AccountReply`). Never tokens, ids or upstream text.
    Account,
    /// Same reply as `account` (the name a login dialog polls).
    LoginStatus,
    /// Start an in-app sign-in. TIDAL: `{"cmd":"login_start","service":"tidal"}`, a device code to approve on a
    /// phone. Qobuz: `{"cmd":"login_start","service":"qobuz","email":"...","password_md5":"<md5 hex>"}` or
    /// `{"cmd":"login_start","service":"qobuz","user_auth_token":"<token>"}`.
    /// Answered at once like `account`; progress shows in `login` and `account_rev`.
    LoginStart {
        service: ServiceId,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        email: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        password_md5: Option<Secret>,
        /// Optional Qobuz `user_auth_token` sign-in (for SSO accounts that cannot use email/password).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        user_auth_token: Option<Secret>,
        /// Refused: a clear password must not cross the socket. Only here so it can be named in the error.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        password: Option<Secret>,
    },
    LoginCancel {
        service: ServiceId,
    },
    /// Sign out: stops that service's playback and removes its session (and cached name).
    Logout {
        service: ServiceId,
    },
}

#[derive(Debug, Serialize, Deserialize)]
pub struct QueueReply {
    pub ok: bool,
    pub service: Option<ServiceId>,
    pub index: usize,
    pub tracks: Vec<TrackMeta>,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct BrowseReply {
    pub ok: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub playlists: Option<Vec<PlaylistMeta>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub albums: Option<Vec<AlbumMeta>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tracks: Option<Vec<TrackMeta>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct SettingsReply {
    pub ok: bool,
    pub settings: StreamSettings,
    pub settings_rev: u64,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct DaemonReply {
    pub ok: bool,
    pub status: StreamStatus,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

/// Lossy bitrate from the service's quality label (TIDAL v1 HIGH/LOW, v2 AACLC/HEAACV1, Qobuz MP3_320).
pub fn kbps_for_quality(q: &str) -> Option<u32> {
    match q.trim_end_matches("_PREVIEW") {
        "HIGH" | "AACLC" | "MP3_320" => Some(320),
        "LOW" | "HEAACV1" => Some(96),
        _ => None,
    }
}

/// Should capstan-sys hold off auto-suspend? Playing/buffering, or paused while the DAC is still ours (the pause
/// grace: the decoder closes the device after `hold::PAUSE_GRACE`, and the hold goes with it).
pub fn wants_hold(state: PlayState, device_held: bool) -> bool {
    match state {
        PlayState::Playing | PlayState::Buffering => true,
        PlayState::Paused => device_held,
        PlayState::Stopped | PlayState::Error => false,
    }
}

/// Parse a JSON-RPC request line, redacting serde diagnostics if the raw line may contain secrets.
pub fn parse_request_line(line: &str) -> std::result::Result<DaemonRequest, String> {
    serde_json::from_str::<DaemonRequest>(line.trim()).map_err(|e| {
        // A malformed login request may carry a secret, and serde can quote the value it choked on.
        let lower = line.to_ascii_lowercase();
        if lower.contains("password") || lower.contains("token") || lower.contains("secret") {
            "invalid request".to_string()
        } else {
            format!("invalid request: {e}")
        }
    })
}

/// Validate a seek target position in seconds: must be finite and non-negative.
/// Clamps to `duration_s` when a positive track duration is known.
pub fn validate_seek_position(
    position_s: f64,
    duration_s: f64,
) -> std::result::Result<f64, String> {
    if !position_s.is_finite() || position_s < 0.0 {
        return Err("seek position_s must be a finite non-negative number".into());
    }
    if duration_s.is_finite() && duration_s > 0.0 {
        Ok(position_s.min(duration_s))
    } else {
        Ok(position_s)
    }
}

/// Serialize `v` as a single newline-delimited JSON line and write it to `stream`.
pub fn write_json<T: Serialize, W: Write>(stream: &mut W, v: &T) {
    if let Ok(mut out) = serde_json::to_string(v) {
        out.push('\n');
        let _ = stream.write_all(out.as_bytes());
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_seek_command_and_validates_bounds() {
        let req = parse_request_line(r#"{"cmd":"seek","position_s":42.5}"#).unwrap();
        match req {
            DaemonRequest::Seek { position_s } => assert!((position_s - 42.5).abs() < 1e-9),
            other => panic!("expected Seek, got {other:?}"),
        }
        assert!(parse_request_line(r#"{"cmd":"seek"}"#).is_err());
        assert_eq!(validate_seek_position(12.5, 100.0).unwrap(), 12.5);
        assert_eq!(validate_seek_position(150.0, 100.0).unwrap(), 100.0);
        assert_eq!(validate_seek_position(30.0, 0.0).unwrap(), 30.0);
        assert!(validate_seek_position(-1.0, 100.0).is_err());
        assert!(validate_seek_position(f64::NAN, 100.0).is_err());
        assert!(validate_seek_position(f64::INFINITY, 100.0).is_err());
    }

    #[test]
    fn malformed_secret_request_redacts_serde_error() {
        let err =
            parse_request_line(r#"{"cmd":"login_start","service":"qobuz","password_md5":123}"#)
                .unwrap_err();
        assert_eq!(err, "invalid request");
    }
}
