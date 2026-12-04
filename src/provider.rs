// SPDX-License-Identifier: MIT
use std::path::Path;

use serde::{Deserialize, Serialize};

use crate::error::Result;

/// Streaming service identifier.
/// `label()` is the canonical short uppercase badge name rendered in gold in the main Capstan player.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ServiceId {
    Tidal,
    Qobuz,
}

impl ServiceId {
    pub fn as_str(&self) -> &'static str {
        match self {
            ServiceId::Tidal => "tidal",
            ServiceId::Qobuz => "qobuz",
        }
    }

    pub fn label(&self) -> &'static str {
        match self {
            ServiceId::Tidal => "TIDAL",
            ServiceId::Qobuz => "QOBUZ",
        }
    }
}

/// Requested streaming audio quality tier.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum AudioQuality {
    HiRes,
    Lossless,
    High,
    Low,
}

impl AudioQuality {
    pub fn tidal_api_name(&self) -> &'static str {
        match self {
            AudioQuality::HiRes => "HI_RES_LOSSLESS",
            AudioQuality::Lossless => "LOSSLESS",
            AudioQuality::High => "HIGH",
            AudioQuality::Low => "LOW",
        }
    }

    /// Fallback order from requested tier downward if a track isn't available in Hi-Res.
    pub fn fallback_chain(&self) -> &'static [AudioQuality] {
        match self {
            AudioQuality::HiRes => &[
                AudioQuality::HiRes,
                AudioQuality::Lossless,
                AudioQuality::High,
                AudioQuality::Low,
            ],
            AudioQuality::Lossless => &[
                AudioQuality::Lossless,
                AudioQuality::High,
                AudioQuality::Low,
            ],
            AudioQuality::High => &[AudioQuality::High, AudioQuality::Low],
            AudioQuality::Low => &[AudioQuality::Low],
        }
    }
}

/// Track metadata shared across all providers and emitted in `/run/capstan/stream.json`.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct TrackMeta {
    pub service: ServiceId,
    pub id: String,
    pub title: String,
    pub artist: String,
    pub album: String,
    pub duration_s: u64,
    pub cover_url: Option<String>,
    pub quality_tag: Option<String>,
    pub track_number: Option<u32>,
}

/// Album metadata shared across all providers for search, library, and album detail views.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct AlbumMeta {
    pub service: ServiceId,
    pub id: String,
    pub title: String,
    pub artist: String,
    pub track_count: u64,
    pub duration_s: u64,
    pub cover_url: Option<String>,
    pub quality_tag: Option<String>,
}

/// Playlist metadata shared across all providers.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct PlaylistMeta {
    pub id: String,
    pub name: String,
    pub description: String,
    pub track_count: u64,
    pub duration_s: u64,
}

/// Uniform catalog, search, and playback-resolution interface implemented by
/// every streaming provider backend (`TidalClient`, `QobuzClient`).
pub trait MusicProvider: Send {
    fn service_id(&self) -> ServiceId;
    fn list_playlists(&mut self) -> Result<Vec<PlaylistMeta>>;
    fn get_playlist_tracks(&mut self, playlist_id: &str) -> Result<Vec<TrackMeta>>;
    fn get_album_tracks(&mut self, album_id: &str) -> Result<Vec<TrackMeta>>;
    fn favorite_tracks(&mut self, limit: usize) -> Result<Vec<TrackMeta>>;
    fn favorite_albums(&mut self, limit: usize) -> Result<Vec<AlbumMeta>>;
    fn search_tracks(&mut self, query: &str, limit: usize) -> Result<Vec<TrackMeta>>;
    fn search_albums(&mut self, query: &str, limit: usize) -> Result<Vec<AlbumMeta>>;
    fn get_track(&mut self, track_id: &str) -> Result<TrackMeta>;
    fn resolve_stream(&mut self, track_id: &str, quality: AudioQuality) -> Result<StreamPlan>;
    fn fetch_display_name(&mut self) -> Result<Option<String>>;
}

/// Open a provider client for `service` using its local app config and persisted session.
pub fn open_provider(service: ServiceId, cfg_dir: Option<&Path>) -> Result<Box<dyn MusicProvider>> {
    match service {
        ServiceId::Tidal => {
            let app = crate::tidal::load_app_config(cfg_dir)?;
            Ok(Box::new(crate::tidal::TidalClient::new(app, cfg_dir)?))
        }
        ServiceId::Qobuz => {
            let app = crate::qobuz::load_app_config(cfg_dir)?;
            Ok(Box::new(crate::qobuz::QobuzClient::new(app, cfg_dir)?))
        }
    }
}

/// Resolved playback source ready for the Rust decoder pipeline.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StreamSource {
    /// Single direct HTTP(S) URL (e.g., TIDAL BTS FLAC/AAC or Qobuz FLAC).
    DirectUrl {
        url: String,
        mime: String,
        codec: String,
    },
    /// Ordered sequence of DASH fMP4 URLs: `[init_segment, media_seg_1, media_seg_2, ...]`.
    DashSegments {
        urls: Vec<String>,
        mime: String,
        codec: String,
        /// `SegmentTemplate/@timescale` in ticks per second (`0` if omitted by the MPD).
        timescale: u64,
        /// Per-media-segment durations in `timescale` ticks (matches `urls[1..]`).
        segment_durations: Vec<u64>,
    },
}

/// Complete stream plan returned by a provider for a track.
#[derive(Debug, Clone)]
pub struct StreamPlan {
    pub track: TrackMeta,
    pub source: StreamSource,
    pub quality: String,
    pub sample_rate_hint: Option<u32>,
    pub bit_depth_hint: Option<u32>,
    pub replaygain_db: Option<f32>,
    pub peak: Option<f32>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum PlayState {
    Stopped,
    Buffering,
    Playing,
    Paused,
    Error,
}

/// Atomic status JSON written to `/run/capstan/stream.json` (or `$XDG_RUNTIME_DIR/capstan-stream/stream.json`).
/// Designed so Capstan's main player (`capstan-player-ui`) can render track info,
/// live sample-rate/bit-depth badge, and the gold `service_label` badge ("TIDAL" / "QOBUZ").
///
/// `pid` is the daemon's PID: readers (capstan-player UI) treat a status whose PID is gone as inactive, so a crashed
/// daemon never leaves a stale "playing" overlay. `device_held` is true while capstan-stream has the DAC open.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct StreamStatus {
    pub active: bool,
    pub service: Option<ServiceId>,
    pub service_label: Option<String>,
    pub state: PlayState,
    pub track_id: Option<String>,
    pub title: Option<String>,
    pub artist: Option<String>,
    pub album: Option<String>,
    pub cover_url: Option<String>,
    pub cover_path: Option<String>,
    pub codec: Option<String>,
    pub quality: Option<String>,
    pub sample_rate: Option<u32>,
    pub bits: Option<u32>,
    pub channels: Option<u32>,
    pub elapsed_s: f64,
    pub duration_s: f64,
    pub queue_index: usize,
    pub queue_len: usize,
    pub output_mode: String,
    pub error: Option<String>,
    #[serde(default)]
    pub pid: u32,
    #[serde(default)]
    pub device_held: bool,
    /// Bumped whenever any service's signed-in or offline state changes (`{"cmd":"services"}` has the detail).
    #[serde(default)]
    pub services_rev: u64,
    /// Bumped whenever capstan-stream's own settings change (`{"cmd":"get_settings"}` has them).
    #[serde(default)]
    pub settings_rev: u64,
    /// Bumped whenever an in-app login's progress or an account's display name changes (`{"cmd":"account"}`).
    #[serde(default)]
    pub account_rev: u64,
    /// The current track goes through capstan-dsp with DSEE asked for (the stream DSEE setting is on and the
    /// track is 44.1/48 kHz stereo PCM). False for hi-res and everything bit-perfect.
    #[serde(default)]
    pub dsee_active: bool,
}

impl StreamStatus {
    pub fn idle(output_mode: &str) -> Self {
        Self {
            active: false,
            service: None,
            service_label: None,
            state: PlayState::Stopped,
            track_id: None,
            title: None,
            artist: None,
            album: None,
            cover_url: None,
            cover_path: None,
            codec: None,
            quality: None,
            sample_rate: None,
            bits: None,
            channels: None,
            elapsed_s: 0.0,
            duration_s: 0.0,
            queue_index: 0,
            queue_len: 0,
            output_mode: output_mode.to_string(),
            error: None,
            pid: std::process::id(),
            device_held: false,
            services_rev: 0,
            settings_rev: 0,
            account_rev: 0,
            dsee_active: false,
        }
    }
}
