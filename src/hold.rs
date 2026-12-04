// SPDX-License-Identifier: MIT
//! capstan-stream's entry in the generic playback hook `/run/capstan/playback.d/` (capstan-sys 0.6.0-9.4+).
//!
//! The contract is capstan-sys's, not ours: any player that plays without MPD keeps one regular file there, named
//! after itself, whose first line is its PID. While the PID is alive capstan-sys holds off auto-suspend, exactly as
//! for MPD "play". capstan-sys never names a player and never deletes entries; a crashed player's entry is ignored
//! because its PID is gone, and `capstan-stream cleanup` (the unit's ExecStopPost) removes ours.
//!
//! capstan-stream holds its entry while playing or buffering, and for `PAUSE_GRACE` after a pause (then releases
//! the entry and the DAC). Without the directory (older capstan-sys) there is no hold and nothing else changes; it
//! never falls back to /run/capstan/idle-inhibit (that one also stops the screen timeout).

use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::Duration;

pub const ENTRY_NAME: &str = "capstan-stream";
pub const PAUSE_GRACE: Duration = Duration::from_secs(30);

pub fn playback_dir() -> PathBuf {
    std::env::var("CAPSTAN_PLAYBACK_DIR")
        .ok()
        .filter(|s| !s.trim().is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("/run/capstan/playback.d"))
}

#[derive(Debug)]
pub struct PlaybackHold {
    dir: PathBuf,
    held: bool,
    warned: bool,
}

impl PlaybackHold {
    pub fn new(dir: PathBuf) -> Self {
        Self {
            dir,
            held: false,
            warned: false,
        }
    }

    pub fn entry(&self) -> PathBuf {
        self.dir.join(ENTRY_NAME)
    }

    pub fn is_held(&self) -> bool {
        self.held
    }

    /// Create (or refresh) our entry. Returns whether the hold is in place.
    pub fn acquire(&mut self) -> bool {
        if self.held && self.entry().is_file() {
            return true;
        }
        if !self.dir.is_dir() {
            if !self.warned {
                eprintln!(
                    "capstan-stream: {} missing (capstan-sys < 0.6.0-9.4?): auto-suspend is not held while streaming",
                    self.dir.display()
                );
                self.warned = true;
            }
            return false;
        }
        let tmp = self
            .dir
            .join(format!(".{ENTRY_NAME}.{}.tmp", std::process::id()));
        let res = (|| -> std::io::Result<()> {
            let mut f = fs::File::create(&tmp)?;
            writeln!(f, "{}", std::process::id())?;
            writeln!(f, "capstan-stream")?;
            f.sync_all().ok();
            fs::rename(&tmp, self.entry())
        })();
        match res {
            Ok(()) => {
                self.held = true;
                true
            }
            Err(e) => {
                let _ = fs::remove_file(&tmp);
                if !self.warned {
                    eprintln!(
                        "capstan-stream: playback hold {}: {e}",
                        self.entry().display()
                    );
                    self.warned = true;
                }
                false
            }
        }
    }

    /// Remove our entry (only if it still names this process).
    pub fn release(&mut self) {
        if self.held {
            remove_if_owned(&self.entry(), |pid| pid == std::process::id());
        }
        self.held = false;
    }
}

impl Drop for PlaybackHold {
    fn drop(&mut self) {
        self.release();
    }
}

fn remove_if_owned(entry: &Path, owned: impl Fn(u32) -> bool) -> bool {
    let Ok(text) = fs::read_to_string(entry) else {
        return false;
    };
    let pid: Option<u32> = text.lines().next().and_then(|l| l.trim().parse().ok());
    match pid {
        Some(p) if owned(p) => fs::remove_file(entry).is_ok(),
        _ => false,
    }
}

pub fn pid_alive(pid: u32) -> bool {
    pid > 0 && Path::new(&format!("/proc/{pid}")).exists()
}

/// `capstan-stream cleanup` (ExecStopPost): remove our entry if the PID in it is no longer running.
pub fn cleanup_stale(dir: &Path) -> bool {
    remove_if_owned(&dir.join(ENTRY_NAME), |pid| !pid_alive(pid))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tmpdir(tag: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("cs-hold-{tag}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&d);
        fs::create_dir_all(&d).unwrap();
        d
    }

    #[test]
    fn acquire_writes_pid_and_release_removes() {
        let d = tmpdir("a");
        let mut h = PlaybackHold::new(d.clone());
        assert!(h.acquire());
        let text = fs::read_to_string(d.join(ENTRY_NAME)).unwrap();
        assert_eq!(text.lines().next().unwrap(), std::process::id().to_string());
        assert!(h.acquire(), "idempotent");
        h.release();
        assert!(!d.join(ENTRY_NAME).exists());
        assert_eq!(fs::read_dir(&d).unwrap().count(), 0, "no temp files left");
        let _ = fs::remove_dir_all(&d);
    }

    #[test]
    fn missing_dir_is_no_hold() {
        let mut h = PlaybackHold::new(PathBuf::from("/nonexistent/capstan/playback.d"));
        assert!(!h.acquire());
        assert!(!h.is_held());
        h.release();
    }

    #[test]
    fn drop_releases() {
        let d = tmpdir("b");
        {
            let mut h = PlaybackHold::new(d.clone());
            h.acquire();
        }
        assert!(!d.join(ENTRY_NAME).exists());
        let _ = fs::remove_dir_all(&d);
    }

    #[test]
    fn release_leaves_foreign_entry() {
        let d = tmpdir("c");
        fs::write(d.join(ENTRY_NAME), "1\n").unwrap();
        let mut h = PlaybackHold::new(d.clone());
        h.held = true;
        h.release();
        assert!(
            d.join(ENTRY_NAME).exists(),
            "an entry naming another PID is not ours"
        );
        let _ = fs::remove_dir_all(&d);
    }

    #[test]
    fn cleanup_only_removes_dead_pid() {
        let d = tmpdir("d");
        fs::write(d.join(ENTRY_NAME), format!("{}\n", std::process::id())).unwrap();
        assert!(!cleanup_stale(&d));
        let mut child = std::process::Command::new("true").spawn().unwrap();
        let dead = child.id();
        child.wait().unwrap();
        fs::write(d.join(ENTRY_NAME), format!("{dead}\n")).unwrap();
        assert!(cleanup_stale(&d));
        assert!(!d.join(ENTRY_NAME).exists());
        let _ = fs::remove_dir_all(&d);
    }
}
