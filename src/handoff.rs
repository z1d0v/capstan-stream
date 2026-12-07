// SPDX-License-Identifier: MIT
//! DAC handoff between local MPD and capstan-stream. Lives entirely in capstan-stream: MPD and capstan-sys are not
//! changed and know nothing about streaming.
//!
//! Before capstan-stream opens the DAC (directly, or through capstan-dsp, which opens it itself):
//! 1. If MPD is playing, send `pause 1`. MPD's alsa and pipe outputs close the device when paused (unless an
//!    output has `always_on`), and capstan-dsp exits when its pipe closes.
//! 2. Wait until the kernel says the PCM substream is closed (`/proc/asound/<card>/pcm<dev>p/sub0/status`).
//! 3. If it is still open after `PAUSE_WAIT`, ask MPD to `stop` (releases even an `always_on` output), wait again.
//! 4. Still open: give up with `StreamError::Busy`; nothing is opened, so nobody is ever cut off mid-buffer.
//!
//! The open itself is non-blocking (a blocking open of a busy hw PCM waits forever), and an `EBUSY` at open is
//! retried for a short while, then reported as `Busy`. When streaming stops (or stays paused past the grace
//! period), capstan-stream closes the device; MPD reclaims it on its next play. capstan-stream never resumes MPD
//! by itself.

use std::path::PathBuf;
use std::time::Duration;

use crate::error::{Result, StreamError};
use crate::mpd;

pub const PAUSE_WAIT: Duration = Duration::from_millis(2500);
pub const STOP_WAIT: Duration = Duration::from_millis(2000);
pub const POLL: Duration = Duration::from_millis(50);
/// Settle after the Cortex-M7 LPA substream (`pcm2p`) closes so M7 finishes releasing SAI3 before A53 opens it.
pub const M7_RELEASE_SETTLE: Duration = Duration::from_millis(200);
/// ALSA playback devices on the Walkman CXD3778GF card that share the SAI3 bus:
/// 0 = direct hi-res (`pcm0p`), 2 = Cortex-M7 LPA (`pcm2p`), 3 = FPGA DSD Remaster (`pcm3p`).
const SAI3_DEVICES: [u32; 3] = [0, 2, 3];

/// `hw:CARD,DEV`, `hw:CARD=x,DEV=n`, `plughw:...` -> (card id or index, device number).
pub fn parse_hw_device(dev: &str) -> Option<(String, u32)> {
    let rest = dev
        .strip_prefix("hw:")
        .or_else(|| dev.strip_prefix("plughw:"))?;
    let mut card = None;
    let mut device = 0u32;
    for (i, part) in rest.split(',').enumerate() {
        let (k, v) = match part.split_once('=') {
            Some((k, v)) => (k.trim().to_ascii_uppercase(), v.trim()),
            None => (
                if i == 0 { "CARD".into() } else { "DEV".into() },
                part.trim(),
            ),
        };
        match k.as_str() {
            "CARD" => card = Some(v.to_string()),
            "DEV" => device = v.parse().ok()?,
            _ => {}
        }
    }
    card.filter(|c| !c.is_empty()).map(|c| (c, device))
}

fn proc_root() -> PathBuf {
    std::env::var("CAPSTAN_STREAM_PROC_ASOUND")
        .ok()
        .filter(|s| !s.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("/proc/asound"))
}

/// Path of the playback substream status for an ALSA card + device number.
fn status_file_for(card: &str, device: u32) -> PathBuf {
    let card_dir = if card.chars().all(|c| c.is_ascii_digit()) {
        format!("card{card}")
    } else {
        card.to_string()
    };
    proc_root()
        .join(card_dir)
        .join(format!("pcm{device}p"))
        .join("sub0")
        .join("status")
}

/// Path of the playback substream status for an ALSA device string, if it is a hw device.
pub fn status_file(dev: &str) -> Option<PathBuf> {
    let (card, d) = parse_hw_device(dev)?;
    Some(status_file_for(&card, d))
}

fn substream_closed(path: &std::path::Path) -> Option<bool> {
    let s = std::fs::read_to_string(path).ok()?;
    Some(s.trim() == "closed")
}

/// True when the Cortex-M7 LPA substream (`pcm2p`) on this card exists and is currently open.
pub fn m7_substream_open(dev: &str) -> bool {
    let Some((card, d)) = parse_hw_device(dev) else {
        return false;
    };
    if !SAI3_DEVICES.contains(&d) {
        return false;
    }
    substream_closed(&status_file_for(&card, 2)) == Some(false)
}

/// Some(true) = closed (free), Some(false) = open by someone, None = unknown (not a hw device / no procfs).
///
/// For SAI3-sharing devices (`pcm0p`, `pcm2p` M7 LPA, `pcm3p` FPGA Remaster), also verifies that any existing
/// sibling SAI3 substream on the same card is closed so opening `hw:<card>,0` never races an M7 release.
pub fn device_free(dev: &str) -> Option<bool> {
    let (card, d) = parse_hw_device(dev)?;
    if !substream_closed(&status_file_for(&card, d))? {
        return Some(false);
    }
    if SAI3_DEVICES.contains(&d) {
        for &sib in &SAI3_DEVICES {
            if sib != d && substream_closed(&status_file_for(&card, sib)) == Some(false) {
                return Some(false);
            }
        }
    }
    Some(true)
}

/// The environment the handoff talks to (real MPD + procfs, or a fake in tests).
pub trait DacEnv {
    fn mpd_pause_if_playing(&mut self) -> Option<String>;
    fn mpd_stop(&mut self) -> bool;
    fn device_free(&mut self) -> Option<bool>;
    fn m7_was_open(&mut self) -> bool {
        false
    }
    fn sleep(&mut self, d: Duration);
}

pub struct RealEnv<'a> {
    pub mpd_addr: &'a str,
    pub device: &'a str,
}

impl DacEnv for RealEnv<'_> {
    fn mpd_pause_if_playing(&mut self) -> Option<String> {
        mpd::pause_local_mpd(self.mpd_addr).ok().flatten()
    }
    fn mpd_stop(&mut self) -> bool {
        mpd::stop_local_mpd(self.mpd_addr).unwrap_or(false)
    }
    fn device_free(&mut self) -> Option<bool> {
        device_free(self.device)
    }
    fn m7_was_open(&mut self) -> bool {
        m7_substream_open(self.device)
    }
    fn sleep(&mut self, d: Duration) {
        std::thread::sleep(d)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Handoff {
    /// MPD state before we touched it ("play", "pause", "stop"), None if MPD was unreachable.
    pub mpd_before: Option<String>,
    pub paused_mpd: bool,
    pub stopped_mpd: bool,
}

fn wait_free(env: &mut dyn DacEnv, limit: Duration) -> Option<bool> {
    let mut waited = Duration::ZERO;
    loop {
        match env.device_free() {
            Some(true) => return Some(true),
            None => return None,
            Some(false) if waited >= limit => return Some(false),
            Some(false) => {
                env.sleep(POLL);
                waited += POLL;
            }
        }
    }
}

/// Make sure MPD has let go of the DAC. Ok when the device is closed (or its state can't be read: then the
/// non-blocking open is the judge), Err(Busy) when it stays open.
pub fn release_mpd(env: &mut dyn DacEnv, device: &str) -> Result<Handoff> {
    let had_m7 = env.m7_was_open();
    let before = env.mpd_pause_if_playing();
    let mut h = Handoff {
        paused_mpd: before.as_deref() == Some("play"),
        mpd_before: before,
        stopped_mpd: false,
    };
    match wait_free(env, PAUSE_WAIT) {
        Some(true) | None => {
            if had_m7 {
                env.sleep(M7_RELEASE_SETTLE);
            }
            return Ok(h);
        }
        Some(false) => {}
    }
    if h.mpd_before.is_some() && env.mpd_stop() {
        h.stopped_mpd = true;
        if wait_free(env, STOP_WAIT) != Some(false) {
            if had_m7 {
                env.sleep(M7_RELEASE_SETTLE);
            }
            return Ok(h);
        }
    }
    Err(StreamError::Busy(format!(
        "{device} is still open by another program{}",
        if h.mpd_before.is_some() {
            " after pausing and stopping MPD"
        } else {
            " (MPD not reachable)"
        }
    )))
}

/// Retry `open` while it fails with EBUSY (MPD closing a moment late), up to `limit`.
pub fn open_retrying_busy<T>(
    limit: Duration,
    mut open: impl FnMut() -> std::result::Result<T, i32>,
) -> Result<T> {
    let mut waited = Duration::ZERO;
    loop {
        match open() {
            Ok(v) => return Ok(v),
            Err(errno) if errno == libc_ebusy() && waited < limit => {
                std::thread::sleep(POLL * 2);
                waited += POLL * 2;
            }
            Err(errno) if errno == libc_ebusy() => {
                return Err(StreamError::Busy("the DAC stayed busy (EBUSY)".into()));
            }
            Err(errno) => {
                return Err(StreamError::Output(format!(
                    "ALSA open failed: errno {errno}"
                )));
            }
        }
    }
}

pub const fn libc_ebusy() -> i32 {
    16 // EBUSY on Linux (all architectures)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_device_strings() {
        assert_eq!(
            parse_hw_device("hw:imxaudiocxd3778,0"),
            Some(("imxaudiocxd3778".into(), 0))
        );
        assert_eq!(parse_hw_device("hw:1,3"), Some(("1".into(), 3)));
        assert_eq!(
            parse_hw_device("hw:CARD=imxaudiocxd3778,DEV=2"),
            Some(("imxaudiocxd3778".into(), 2))
        );
        assert_eq!(parse_hw_device("hw:x"), Some(("x".into(), 0)));
        assert_eq!(parse_hw_device("walkman_hires"), None);
        assert_eq!(parse_hw_device("default"), None);
    }

    struct Fake {
        state: &'static str,
        free_after_pause: Option<u32>, // polls until free after pause; None = never via pause
        free_after_stop: bool,
        polls: u32,
        paused: bool,
        stopped: bool,
        unknown: bool,
        m7_open: bool,
        sleeps: Vec<Duration>,
    }

    impl DacEnv for Fake {
        fn mpd_pause_if_playing(&mut self) -> Option<String> {
            if self.state == "-" {
                return None;
            }
            if self.state == "play" {
                self.paused = true;
            }
            Some(self.state.into())
        }
        fn mpd_stop(&mut self) -> bool {
            self.stopped = true;
            self.state != "-"
        }
        fn device_free(&mut self) -> Option<bool> {
            if self.unknown {
                return None;
            }
            self.polls += 1;
            if self.stopped {
                return Some(self.free_after_stop);
            }
            Some(matches!(self.free_after_pause, Some(n) if self.polls > n))
        }
        fn m7_was_open(&mut self) -> bool {
            self.m7_open
        }
        fn sleep(&mut self, d: Duration) {
            self.sleeps.push(d);
        }
    }

    fn fake(state: &'static str, after: Option<u32>, after_stop: bool) -> Fake {
        Fake {
            state,
            free_after_pause: after,
            free_after_stop: after_stop,
            polls: 0,
            paused: false,
            stopped: false,
            unknown: false,
            m7_open: false,
            sleeps: Vec::new(),
        }
    }

    #[test]
    fn playing_mpd_is_paused_then_device_free() {
        let mut f = fake("play", Some(3), false);
        let h = release_mpd(&mut f, "hw:x,0").unwrap();
        assert!(h.paused_mpd && !h.stopped_mpd);
        assert!(f.paused && !f.stopped);
    }

    #[test]
    fn idle_mpd_untouched() {
        let mut f = fake("stop", Some(0), false);
        let h = release_mpd(&mut f, "hw:x,0").unwrap();
        assert!(!h.paused_mpd && !h.stopped_mpd && !f.paused);
    }

    #[test]
    fn always_on_output_falls_back_to_stop() {
        let mut f = fake("play", None, true);
        let h = release_mpd(&mut f, "hw:x,0").unwrap();
        assert!(h.paused_mpd && h.stopped_mpd);
    }

    #[test]
    fn someone_else_holds_it_busy() {
        let mut f = fake("pause", None, false);
        assert!(matches!(
            release_mpd(&mut f, "hw:x,0"),
            Err(StreamError::Busy(_))
        ));
        let mut f = fake("-", None, false);
        assert!(matches!(
            release_mpd(&mut f, "hw:x,0"),
            Err(StreamError::Busy(_))
        ));
        assert!(!f.stopped, "no MPD: no stop sent");
    }

    #[test]
    fn unknown_device_state_lets_open_decide() {
        let mut f = fake("play", None, false);
        f.unknown = true;
        assert!(release_mpd(&mut f, "walkman_hires").is_ok());
    }

    #[test]
    fn open_retry_on_ebusy() {
        let mut n = 0;
        let v = open_retrying_busy(Duration::from_millis(500), || {
            n += 1;
            if n < 3 { Err(libc_ebusy()) } else { Ok(42) }
        });
        assert_eq!(v.unwrap(), 42);
        let r: Result<()> = open_retrying_busy(Duration::from_millis(150), || Err(libc_ebusy()));
        assert!(matches!(r, Err(StreamError::Busy(_))));
        let r: Result<()> = open_retrying_busy(Duration::from_millis(150), || Err(2));
        assert!(matches!(r, Err(StreamError::Output(_))));
    }

    #[test]
    fn m7_handoff_waits_for_settle() {
        let mut f = fake("play", Some(2), false);
        f.m7_open = true;
        let h = release_mpd(&mut f, "hw:imxaudiocxd3778,0").unwrap();
        assert!(h.paused_mpd && !h.stopped_mpd);
        assert_eq!(f.sleeps.last(), Some(&M7_RELEASE_SETTLE));
    }

    #[test]
    fn proc_status_file() {
        let d = std::env::temp_dir().join(format!("cs-proc-{}", std::process::id()));
        let sub0 = d.join("imxaudiocxd3778/pcm0p/sub0");
        let sub2 = d.join("imxaudiocxd3778/pcm2p/sub0");
        let sub3 = d.join("imxaudiocxd3778/pcm3p/sub0");
        std::fs::create_dir_all(&sub0).unwrap();
        std::fs::create_dir_all(&sub2).unwrap();
        std::fs::create_dir_all(&sub3).unwrap();
        std::fs::write(sub0.join("status"), "closed\n").unwrap();
        std::fs::write(sub2.join("status"), "closed\n").unwrap();
        std::fs::write(sub3.join("status"), "closed\n").unwrap();
        // SAFETY: single-threaded use of this variable in this test binary (no other test reads it).
        unsafe { std::env::set_var("CAPSTAN_STREAM_PROC_ASOUND", &d) };
        assert_eq!(device_free("hw:imxaudiocxd3778,0"), Some(true));
        assert!(!m7_substream_open("hw:imxaudiocxd3778,0"));
        // M7 LPA substream (pcm2p) open -> hw:...,0 must report busy so SAI3 is not raced.
        std::fs::write(sub2.join("status"), "state: RUNNING\nowner_pid   : 1\n").unwrap();
        assert_eq!(device_free("hw:imxaudiocxd3778,0"), Some(false));
        assert!(m7_substream_open("hw:imxaudiocxd3778,0"));
        std::fs::write(sub2.join("status"), "closed\n").unwrap();
        // FPGA Remaster substream (pcm3p) open -> hw:...,0 must also wait.
        std::fs::write(sub3.join("status"), "state: RUNNING\n").unwrap();
        assert_eq!(device_free("hw:imxaudiocxd3778,0"), Some(false));
        std::fs::write(sub3.join("status"), "closed\n").unwrap();
        // Primary substream open -> busy; missing device -> None.
        std::fs::write(sub0.join("status"), "state: RUNNING\nowner_pid   : 1\n").unwrap();
        assert_eq!(device_free("hw:imxaudiocxd3778,0"), Some(false));
        assert_eq!(device_free("hw:imxaudiocxd3778,5"), None);
        unsafe { std::env::remove_var("CAPSTAN_STREAM_PROC_ASOUND") };
        let _ = std::fs::remove_dir_all(&d);
    }
}
