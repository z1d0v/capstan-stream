// SPDX-License-Identifier: MIT
//! Wake the DAC before capstan-stream opens it (capstan-audio 0.7.0-5+ idle standby).
//!
//! capstan-audio powers the CXD3778GF down after `idle_standby_s` with nothing playing. MPD is held by the daemon
//! while the DAC wakes, but a stream cannot be held from outside: its first ~0.3 s would go into a DAC that is still
//! coming up. So, right before opening the output (directly, or by starting capstan-dsp), capstan-stream asks the
//! daemon itself: one JSON line `{"cmd": "wake", "reason": "capstan-stream ..."}` on `/run/capstan/audio.sock`
//! (group audio). The daemon is single-threaded and answers only after the route is re-applied, so the answer means
//! "the DAC is ready" (an earlier wake from the playback.d hook is finished too, it runs first).
//!
//! Strictly best-effort: no socket (no capstan-audio, an older one, another distro), no permission, a bad answer or
//! `WAKE_TIMEOUT` all just log one line and the output is opened as before. `CAPSTAN_STREAM_DAC_WAKE=0` turns the
//! request off; `CAPSTAN_AUDIO_SOCK` points it elsewhere (tests).

use std::io::{BufRead, BufReader, Write};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

pub const DEFAULT_SOCK: &str = "/run/capstan/audio.sock";
/// Whole request (connect, write, answer). A wake applies the route in ~0.25-0.4 s on the player.
pub const WAKE_TIMEOUT: Duration = Duration::from_millis(1500);
/// After a real wake, the same settle capstan-audio gives MPD before resuming it (`WAKE_SETTLE_S`).
pub const SETTLE: Duration = Duration::from_millis(50);
/// An answer this slow means we waited for a wake that was already running (e.g. from playback.d): settle too.
pub const SLOW_ANSWER: Duration = Duration::from_millis(100);

static SEQ: AtomicU64 = AtomicU64::new(0);

#[derive(Debug, Clone, PartialEq)]
pub enum WakeOutcome {
    /// Our request woke the DAC from standby (apply_ms: the daemon's route apply time).
    Woke { ms: u64, apply_ms: Option<f64> },
    /// The DAC was not in standby (or another wake finished first while we waited).
    Awake { ms: u64 },
    /// `CAPSTAN_STREAM_DAC_WAKE=0`.
    Disabled,
    /// No daemon to ask (missing socket, refused, no permission).
    Unavailable(String),
    /// The daemon answered with an error, garbage, still in standby, or not within the timeout.
    Failed(String),
}

impl WakeOutcome {
    pub fn settle(&self) -> bool {
        match self {
            WakeOutcome::Woke { .. } => true,
            WakeOutcome::Awake { ms } => *ms >= SLOW_ANSWER.as_millis() as u64,
            _ => false,
        }
    }

    pub fn describe(&self) -> String {
        match self {
            WakeOutcome::Woke {
                ms,
                apply_ms: Some(a),
            } => format!("woke in {ms} ms (route apply {a} ms)"),
            WakeOutcome::Woke { ms, apply_ms: None } => format!("woke in {ms} ms"),
            WakeOutcome::Awake { ms } => format!("already awake ({ms} ms)"),
            WakeOutcome::Disabled => "off (CAPSTAN_STREAM_DAC_WAKE=0)".into(),
            WakeOutcome::Unavailable(e) => format!("no capstan-audio daemon ({e}); opening anyway"),
            WakeOutcome::Failed(e) => format!("{e}; opening anyway"),
        }
    }
}

pub fn audio_sock() -> PathBuf {
    std::env::var("CAPSTAN_AUDIO_SOCK")
        .ok()
        .filter(|s| !s.trim().is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(DEFAULT_SOCK))
}

pub fn enabled_value(v: Option<&str>) -> bool {
    !matches!(
        v.map(|s| s.trim().to_ascii_lowercase()).as_deref(),
        Some("0" | "off" | "no" | "false")
    )
}

pub fn enabled() -> bool {
    enabled_value(std::env::var("CAPSTAN_STREAM_DAC_WAKE").ok().as_deref())
}

/// A reason unique to this request, so its answer tells "we woke it" from "it was awake".
pub fn next_reason() -> String {
    format!(
        "capstan-stream pid {} #{}",
        std::process::id(),
        SEQ.fetch_add(1, Ordering::Relaxed) + 1
    )
}

/// Read the daemon's answer (its status snapshot). Ok(Some(apply_ms)) = our wake, Ok(None) = it was awake.
pub fn parse_reply(line: &str, reason: &str) -> std::result::Result<Option<Option<f64>>, String> {
    let v: serde_json::Value =
        serde_json::from_str(line.trim()).map_err(|e| format!("bad answer: {e}"))?;
    if v.get("ok").and_then(|o| o.as_bool()) == Some(false) {
        let err = v.get("error").and_then(|e| e.as_str()).unwrap_or("error");
        return Err(format!("daemon: {err}"));
    }
    if v.get("dac_standby").and_then(|s| s.as_bool()) == Some(true) {
        return Err("DAC still in standby (Bluetooth output?)".into());
    }
    let last = v.get("dac_last_wake");
    if last.and_then(|l| l.get("reason")).and_then(|r| r.as_str()) == Some(reason) {
        return Ok(Some(
            last.and_then(|l| l.get("apply_ms"))
                .and_then(|a| a.as_f64()),
        ));
    }
    Ok(None)
}

/// One wake request to `sock`, bounded by `timeout` overall.
pub fn request_wake(sock: &Path, reason: &str, timeout: Duration) -> WakeOutcome {
    let t0 = Instant::now();
    let left = || {
        timeout
            .saturating_sub(t0.elapsed())
            .max(Duration::from_millis(1))
    };
    let mut s = match UnixStream::connect(sock) {
        Ok(s) => s,
        Err(e) => return WakeOutcome::Unavailable(format!("{}: {e}", sock.display())),
    };
    let req = serde_json::json!({"cmd": "wake", "reason": reason}).to_string() + "\n";
    if let Err(e) = s
        .set_write_timeout(Some(left()))
        .and_then(|_| s.write_all(req.as_bytes()))
    {
        return WakeOutcome::Failed(format!("wake request: {e}"));
    }
    let mut line = String::new();
    let mut r = BufReader::new(s);
    loop {
        if t0.elapsed() >= timeout {
            return WakeOutcome::Failed(format!("no answer within {} ms", timeout.as_millis()));
        }
        if let Err(e) = r.get_ref().set_read_timeout(Some(left())) {
            return WakeOutcome::Failed(format!("wake answer: {e}"));
        }
        match r.read_line(&mut line) {
            Ok(0) => break,
            Ok(_) if line.ends_with('\n') => break,
            Ok(_) => continue,
            Err(e)
                if matches!(
                    e.kind(),
                    std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
                ) =>
            {
                return WakeOutcome::Failed(format!("no answer within {} ms", timeout.as_millis()));
            }
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(e) => return WakeOutcome::Failed(format!("wake answer: {e}")),
        }
    }
    let ms = t0.elapsed().as_millis() as u64;
    if line.trim().is_empty() {
        return WakeOutcome::Failed("empty answer".into());
    }
    match parse_reply(&line, reason) {
        Ok(Some(apply_ms)) => WakeOutcome::Woke { ms, apply_ms },
        Ok(None) => WakeOutcome::Awake { ms },
        Err(e) => WakeOutcome::Failed(e),
    }
}

/// Before opening `device`: ask capstan-audio to wake the DAC, wait for it (bounded), settle, log one line.
pub fn wake_before_open(device: &str) -> WakeOutcome {
    if !enabled() {
        return WakeOutcome::Disabled;
    }
    let out = request_wake(&audio_sock(), &next_reason(), WAKE_TIMEOUT);
    if out.settle() {
        std::thread::sleep(SETTLE);
    }
    eprintln!(
        "capstan-stream: dac wake before opening {device}: {}",
        out.describe()
    );
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Read;
    use std::os::unix::net::UnixListener;

    fn sock_path(tag: &str) -> PathBuf {
        let p = std::env::temp_dir().join(format!("cs-wake-{tag}-{}.sock", std::process::id()));
        let _ = std::fs::remove_file(&p);
        p
    }

    /// A one-shot fake daemon: reads one request line, waits `delay`, answers with `answer(request)`.
    fn fake_daemon(
        p: &Path,
        delay: Duration,
        answer: impl FnOnce(serde_json::Value) -> String + Send + 'static,
    ) -> std::thread::JoinHandle<serde_json::Value> {
        let l = UnixListener::bind(p).unwrap();
        std::thread::spawn(move || {
            let (mut c, _) = l.accept().unwrap();
            let mut buf = Vec::new();
            let mut b = [0u8; 256];
            while !buf.contains(&b'\n') {
                let n = c.read(&mut b).unwrap();
                if n == 0 {
                    break;
                }
                buf.extend_from_slice(&b[..n]);
            }
            let req: serde_json::Value = serde_json::from_slice(&buf).unwrap();
            std::thread::sleep(delay);
            let _ = c.write_all(answer(req.clone()).as_bytes());
            req
        })
    }

    #[test]
    fn woke_from_standby() {
        let p = sock_path("woke");
        let h = fake_daemon(&p, Duration::from_millis(20), |req| {
            let reason = req["reason"].as_str().unwrap().to_string();
            format!(
                "{}\n",
                serde_json::json!({"dac_standby": false, "dac_last_wake": {"reason": reason, "apply_ms": 253.2}})
            )
        });
        let reason = next_reason();
        let out = request_wake(&p, &reason, WAKE_TIMEOUT);
        let req = h.join().unwrap();
        assert_eq!(req["cmd"], "wake");
        assert_eq!(req["reason"], reason.as_str());
        match out {
            WakeOutcome::Woke { ms, apply_ms } => {
                assert!(ms >= 20);
                assert_eq!(apply_ms, Some(253.2));
            }
            o => panic!("{o:?}"),
        }
        let _ = std::fs::remove_file(&p);
    }

    #[test]
    fn already_awake_and_someone_elses_wake() {
        let p = sock_path("awake");
        let h = fake_daemon(&p, Duration::ZERO, |_| {
            "{\"dac_standby\": false, \"dac_last_wake\": {\"reason\": \"playback.d\", \"apply_ms\": 250.0}}\n".into()
        });
        let out = request_wake(&p, "capstan-stream pid 1 #1", WAKE_TIMEOUT);
        h.join().unwrap();
        assert!(matches!(out, WakeOutcome::Awake { .. }), "{out:?}");
        let _ = std::fs::remove_file(&p);
    }

    #[test]
    fn missing_daemon_is_unavailable_and_fast() {
        let t0 = Instant::now();
        let out = request_wake(
            Path::new("/nonexistent/capstan/audio.sock"),
            "x",
            WAKE_TIMEOUT,
        );
        assert!(matches!(out, WakeOutcome::Unavailable(_)), "{out:?}");
        assert!(t0.elapsed() < Duration::from_millis(200));
        assert!(!out.settle());
    }

    #[test]
    fn silent_daemon_times_out() {
        let p = sock_path("slow");
        let h = fake_daemon(&p, Duration::from_millis(600), |_| "{}\n".into());
        let t0 = Instant::now();
        let out = request_wake(&p, "x", Duration::from_millis(200));
        let took = t0.elapsed();
        assert!(
            matches!(out, WakeOutcome::Failed(ref e) if e.contains("within")),
            "{out:?}"
        );
        assert!(
            took >= Duration::from_millis(190) && took < Duration::from_millis(500),
            "{took:?}"
        );
        h.join().unwrap();
        let _ = std::fs::remove_file(&p);
    }

    #[test]
    fn daemon_error_and_garbage_are_failures() {
        let p = sock_path("err");
        let h = fake_daemon(&p, Duration::ZERO, |_| {
            "{\"ok\": false, \"error\": \"unknown cmd 'wake'\"}\n".into()
        });
        let out = request_wake(&p, "x", WAKE_TIMEOUT);
        h.join().unwrap();
        assert!(
            matches!(out, WakeOutcome::Failed(ref e) if e.contains("unknown cmd")),
            "{out:?}"
        );
        let _ = std::fs::remove_file(&p);

        let h = fake_daemon(&p, Duration::ZERO, |_| "not json\n".into());
        let out = request_wake(&p, "x", WAKE_TIMEOUT);
        h.join().unwrap();
        assert!(
            matches!(out, WakeOutcome::Failed(ref e) if e.contains("bad answer")),
            "{out:?}"
        );
        let _ = std::fs::remove_file(&p);

        let h = fake_daemon(&p, Duration::ZERO, |_| String::new());
        let out = request_wake(&p, "x", WAKE_TIMEOUT);
        h.join().unwrap();
        assert!(
            matches!(out, WakeOutcome::Failed(ref e) if e.contains("empty")),
            "{out:?}"
        );
        let _ = std::fs::remove_file(&p);
    }

    #[test]
    fn parse_reply_cases() {
        let r = "capstan-stream pid 9 #3";
        assert_eq!(
            parse_reply(
                r#"{"dac_standby":false,"dac_last_wake":{"reason":"capstan-stream pid 9 #3","apply_ms":1.5}}"#,
                r
            ),
            Ok(Some(Some(1.5)))
        );
        assert_eq!(
            parse_reply(r#"{"dac_standby":false,"dac_last_wake":null}"#, r),
            Ok(None)
        );
        assert_eq!(parse_reply(r#"{"dac_standby":false}"#, r), Ok(None));
        assert!(
            parse_reply(r#"{"dac_standby":true}"#, r)
                .unwrap_err()
                .contains("standby")
        );
        assert!(parse_reply(r#"{"ok":false,"error":"x"}"#, r).is_err());
    }

    #[test]
    fn settle_rules() {
        assert!(
            WakeOutcome::Woke {
                ms: 300,
                apply_ms: None
            }
            .settle()
        );
        assert!(
            WakeOutcome::Awake { ms: 250 }.settle(),
            "waited on a wake already running"
        );
        assert!(!WakeOutcome::Awake { ms: 2 }.settle());
        assert!(!WakeOutcome::Failed("x".into()).settle());
        assert!(!WakeOutcome::Disabled.settle());
    }

    #[test]
    fn env_switch_values() {
        assert!(enabled_value(None));
        assert!(enabled_value(Some("1")));
        assert!(enabled_value(Some("")));
        for v in ["0", "off", "No", " false "] {
            assert!(!enabled_value(Some(v)), "{v}");
        }
    }

    #[test]
    fn reasons_are_unique() {
        let a = next_reason();
        let b = next_reason();
        assert_ne!(a, b);
        assert!(a.starts_with("capstan-stream pid "));
    }
}
