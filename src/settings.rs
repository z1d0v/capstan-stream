// SPDX-License-Identifier: MIT
//! capstan-stream's own playback settings, persisted in `settings.json` in its state directory
//! (`$CAPSTAN_STREAM_STATE_DIR`, else `$XDG_STATE_HOME/capstan-stream`, else `~/.local/state/capstan-stream`).
//! Never in the config directory, which holds the service sessions. A missing or unreadable file means the
//! defaults; unknown keys are ignored, so an older or newer file still loads.
//!
//! Over stream.sock: `{"cmd":"get_settings"}` and `{"cmd":"set_settings","dsee":true}` or
//! `{"cmd":"set_settings","quality":{"tidal":"cd"}}` (any subset of the keys), both answered with
//! `{"ok":true,"settings":{"dsee":false,"quality":{"tidal":"hi_res","qobuz":"hi_res"}},"settings_rev":N}`. `settings_rev` is also in
//! stream.json and goes up on every change. A change applies from the next track (or a resume after the pause grace).

use std::fs;
use std::path::{Path, PathBuf};

use serde::de::DeserializeOwned;
use serde::{Deserialize, Deserializer, Serialize};

use crate::error::Result;
use crate::provider::{AudioQuality, ServiceId};

/// Streaming quality a service plays at when a play request names none: `hi_res` (up to 24-bit/192 kHz),
/// `cd` (16-bit/44.1 kHz lossless) or `lossy` (AAC / MP3 320). The service still falls back downward per track.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum StreamQuality {
    #[default]
    HiRes,
    Cd,
    Lossy,
}

impl StreamQuality {
    pub fn audio(self) -> AudioQuality {
        match self {
            StreamQuality::HiRes => AudioQuality::HiRes,
            StreamQuality::Cd => AudioQuality::Lossless,
            StreamQuality::Lossy => AudioQuality::High,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct ServiceQuality {
    #[serde(deserialize_with = "lenient")]
    pub tidal: StreamQuality,
    #[serde(deserialize_with = "lenient")]
    pub qobuz: StreamQuality,
}

impl ServiceQuality {
    pub fn get(&self, svc: ServiceId) -> StreamQuality {
        match svc {
            ServiceId::Tidal => self.tidal,
            ServiceId::Qobuz => self.qobuz,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct StreamSettings {
    /// DSEE on streams: 44.1/48 kHz stereo PCM goes through capstan-dsp with DSEE; hi-res and everything else
    /// stays bit-perfect. Off by default.
    #[serde(deserialize_with = "lenient")]
    pub dsee: bool,
    /// Per-service default streaming quality (`hi_res` by default).
    #[serde(deserialize_with = "lenient")]
    pub quality: ServiceQuality,
}

/// A key with a wrong type or value in settings.json is its default; the other keys still load.
fn lenient<'de, D: Deserializer<'de>, T: DeserializeOwned + Default>(
    d: D,
) -> std::result::Result<T, D::Error> {
    let v = serde_json::Value::deserialize(d)?;
    Ok(serde_json::from_value(v).unwrap_or_default())
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct QualityPatch {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tidal: Option<StreamQuality>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub qobuz: Option<StreamQuality>,
}

/// A change: only the keys present are set.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SettingsPatch {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dsee: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub quality: Option<QualityPatch>,
}

impl StreamSettings {
    pub fn apply(&mut self, p: &SettingsPatch) -> bool {
        let before = *self;
        if let Some(v) = p.dsee {
            self.dsee = v;
        }
        if let Some(q) = p.quality {
            if let Some(v) = q.tidal {
                self.quality.tidal = v;
            }
            if let Some(v) = q.qobuz {
                self.quality.qobuz = v;
            }
        }
        before != *self
    }
}

pub fn state_dir() -> PathBuf {
    let env = |k: &str| std::env::var(k).ok().filter(|v| !v.trim().is_empty());
    if let Some(d) = env("CAPSTAN_STREAM_STATE_DIR") {
        return PathBuf::from(d);
    }
    if let Some(d) = env("XDG_STATE_HOME") {
        return PathBuf::from(d).join("capstan-stream");
    }
    let home = env("HOME").unwrap_or_else(|| "/tmp".into());
    PathBuf::from(home).join(".local/state/capstan-stream")
}

pub fn settings_path(dir: &Path) -> PathBuf {
    dir.join("settings.json")
}

pub fn load(dir: &Path) -> StreamSettings {
    fs::read_to_string(settings_path(dir))
        .ok()
        .and_then(|t| serde_json::from_str(&t).ok())
        .unwrap_or_default()
}

/// tmp + rename, so a reader never sees half a file.
pub fn save(dir: &Path, s: &StreamSettings) -> Result<()> {
    fs::create_dir_all(dir)?;
    let path = settings_path(dir);
    let tmp = path.with_extension("json.tmp");
    fs::write(&tmp, serde_json::to_string_pretty(s)? + "\n")?;
    fs::rename(&tmp, &path)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn dir(tag: &str) -> PathBuf {
        let n = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        std::env::temp_dir().join(format!(
            "capstan-stream-settings-{tag}-{}-{n}",
            std::process::id()
        ))
    }

    #[test]
    fn default_is_off_and_round_trips() {
        let d = dir("rt");
        assert_eq!(load(&d), StreamSettings::default(), "no file: defaults");
        assert_eq!(
            load(&d).quality,
            ServiceQuality {
                tidal: StreamQuality::HiRes,
                qobuz: StreamQuality::HiRes
            }
        );
        save(
            &d,
            &StreamSettings {
                dsee: true,
                ..Default::default()
            },
        )
        .unwrap();
        assert!(load(&d).dsee);
        assert!(!settings_path(&d).with_extension("json.tmp").exists());
        let _ = fs::remove_dir_all(&d);
    }

    #[test]
    fn garbage_or_unknown_keys_load() {
        let d = dir("junk");
        fs::create_dir_all(&d).unwrap();
        fs::write(settings_path(&d), "{not json").unwrap();
        assert_eq!(load(&d), StreamSettings::default());
        fs::write(settings_path(&d), r#"{"dsee": true, "future_key": 3}"#).unwrap();
        assert!(load(&d).dsee);
        fs::write(settings_path(&d), r#"{"dsee": "yes"}"#).unwrap();
        assert!(!load(&d).dsee, "a wrong type is the default, not an error");
        fs::write(
            settings_path(&d),
            r#"{"dsee": true, "quality": {"tidal": "ultra", "qobuz": "lossy"}}"#,
        )
        .unwrap();
        let s = load(&d);
        assert!(s.dsee, "one bad key does not reset the others");
        assert_eq!(
            s.quality,
            ServiceQuality {
                tidal: StreamQuality::HiRes,
                qobuz: StreamQuality::Lossy
            }
        );
        let _ = fs::remove_dir_all(&d);
    }

    #[test]
    fn patch_sets_only_given_keys() {
        let mut s = StreamSettings::default();
        assert!(!s.apply(&SettingsPatch::default()));
        assert!(s.apply(&SettingsPatch {
            dsee: Some(true),
            quality: None
        }));
        assert!(
            !s.apply(&SettingsPatch {
                dsee: Some(true),
                quality: None
            }),
            "same value: no change"
        );
        assert!(s.dsee);
        let q = QualityPatch {
            tidal: Some(StreamQuality::Cd),
            qobuz: None,
        };
        assert!(s.apply(&SettingsPatch {
            dsee: None,
            quality: Some(q)
        }));
        assert_eq!(
            s.quality,
            ServiceQuality {
                tidal: StreamQuality::Cd,
                qobuz: StreamQuality::HiRes
            }
        );
        assert!(s.dsee, "dsee untouched");
    }

    #[test]
    fn quality_names_and_mapping() {
        let s = StreamSettings::default();
        assert_eq!(
            serde_json::to_value(s).unwrap(),
            serde_json::json!({"dsee": false, "quality": {"tidal": "hi_res", "qobuz": "hi_res"}})
        );
        assert_eq!(StreamQuality::HiRes.audio(), AudioQuality::HiRes);
        assert_eq!(StreamQuality::Cd.audio(), AudioQuality::Lossless);
        assert_eq!(StreamQuality::Lossy.audio(), AudioQuality::High);
        let p: SettingsPatch = serde_json::from_str(r#"{"quality":{"qobuz":"cd"}}"#).unwrap();
        assert_eq!(p.quality.unwrap().qobuz, Some(StreamQuality::Cd));
        assert!(serde_json::from_str::<SettingsPatch>(r#"{"quality":{"qobuz":"ultra"}}"#).is_err());
        assert!(serde_json::from_str::<SettingsPatch>(r#"{"quality":{"spotify":"cd"}}"#).is_err());
    }

    #[test]
    fn state_dir_is_not_the_config_dir() {
        // SAFETY: test-local env use.
        unsafe {
            std::env::remove_var("CAPSTAN_STREAM_STATE_DIR");
            std::env::set_var("XDG_STATE_HOME", "/home/u/.local/state");
        }
        assert_eq!(
            state_dir(),
            PathBuf::from("/home/u/.local/state/capstan-stream")
        );
        unsafe {
            std::env::set_var("CAPSTAN_STREAM_STATE_DIR", "/x/y");
        }
        assert_eq!(state_dir(), PathBuf::from("/x/y"));
        unsafe {
            std::env::remove_var("CAPSTAN_STREAM_STATE_DIR");
        }
    }
}
