// SPDX-License-Identifier: MIT
//! Minimal MPD protocol client: just what capstan-stream needs to hand the DAC over cleanly.
//!
//! capstan-stream never changes MPD's configuration (outputs, `always_on`, queue). It only:
//! - reads `status` / `outputs` (which output is live decides the audio path: bit-perfect or capstan-dsp),
//! - sends `pause 1` when MPD is playing, and `stop` as a fallback if a paused MPD still holds the device,
//! - waits in `idle player` while streaming, so it can step aside when local playback is started.
//!
//! Connection order: `$CAPSTAN_MPD_SOCKET`, the session user's capstan-player / mpd sockets, then the TCP address
//! (default `127.0.0.1:6600`): the same order capstan-sys and capstan-dsp use.

use std::io::{BufRead, BufReader, Read, Write};
use std::net::{Shutdown, TcpStream, ToSocketAddrs};
use std::os::unix::net::UnixStream;
use std::path::PathBuf;
use std::time::Duration;

pub trait Stream: Read + Write + Send {
    fn shutdown_both(&self);
    fn try_clone_box(&self) -> std::io::Result<Box<dyn Stream>>;
    fn set_timeouts(&self, t: Option<Duration>);
}

impl Stream for TcpStream {
    fn shutdown_both(&self) {
        let _ = self.shutdown(Shutdown::Both);
    }
    fn try_clone_box(&self) -> std::io::Result<Box<dyn Stream>> {
        Ok(Box::new(self.try_clone()?))
    }
    fn set_timeouts(&self, t: Option<Duration>) {
        let _ = self.set_read_timeout(t);
        let _ = self.set_write_timeout(t);
    }
}

impl Stream for UnixStream {
    fn shutdown_both(&self) {
        let _ = self.shutdown(Shutdown::Both);
    }
    fn try_clone_box(&self) -> std::io::Result<Box<dyn Stream>> {
        Ok(Box::new(self.try_clone()?))
    }
    fn set_timeouts(&self, t: Option<Duration>) {
        let _ = self.set_read_timeout(t);
        let _ = self.set_write_timeout(t);
    }
}

/// Candidate MPD endpoints, in order.
pub fn targets(tcp_addr: &str) -> Vec<String> {
    let mut out = Vec::new();
    if let Ok(s) = std::env::var("CAPSTAN_MPD_SOCKET") {
        if !s.trim().is_empty() {
            out.push(s);
        }
    }
    if let Ok(home) = std::env::var("HOME") {
        for rel in [
            ".config/capstan-player/mpd.socket",
            ".cache/capstan-player/mpd.socket",
            ".config/mpd/socket",
        ] {
            let p = PathBuf::from(&home).join(rel);
            if p.exists() {
                out.push(p.to_string_lossy().into_owned());
            }
        }
    }
    if !tcp_addr.trim().is_empty() {
        out.push(tcp_addr.to_string());
    }
    out
}

pub struct Mpd {
    reader: BufReader<Box<dyn Stream>>,
    writer: Box<dyn Stream>,
}

pub type Pairs = Vec<(String, String)>;

impl Mpd {
    /// Connect to the first reachable endpoint (unix path if it starts with '/', else host:port).
    pub fn connect(tcp_addr: &str) -> Option<Mpd> {
        for t in targets(tcp_addr) {
            if let Some(m) = Self::connect_one(&t) {
                return Some(m);
            }
        }
        None
    }

    pub fn connect_one(target: &str) -> Option<Mpd> {
        let timeout = Some(Duration::from_millis(800));
        let stream: Box<dyn Stream> = if target.starts_with('/') {
            let s = UnixStream::connect(target).ok()?;
            Box::new(s)
        } else {
            let addr = target.to_socket_addrs().ok()?.next()?;
            let s = TcpStream::connect_timeout(&addr, Duration::from_millis(300)).ok()?;
            Box::new(s)
        };
        stream.set_timeouts(timeout);
        let writer = stream.try_clone_box().ok()?;
        let mut reader = BufReader::new(stream);
        let mut greeting = String::new();
        if reader.read_line(&mut greeting).ok()? == 0 || !greeting.starts_with("OK MPD") {
            return None;
        }
        Some(Mpd { reader, writer })
    }

    /// A handle that can interrupt a blocking `idle` from another thread.
    pub fn interrupter(&self) -> Option<Box<dyn Stream>> {
        self.writer.try_clone_box().ok()
    }

    pub fn set_timeout(&self, t: Option<Duration>) {
        self.writer.set_timeouts(t);
    }

    /// Run one command; returns its key/value lines, or Err with MPD's ACK text.
    pub fn cmd(&mut self, line: &str) -> std::io::Result<Pairs> {
        self.writer.write_all(line.as_bytes())?;
        self.writer.write_all(b"\n")?;
        self.writer.flush()?;
        let mut out = Vec::new();
        loop {
            let mut l = String::new();
            if self.reader.read_line(&mut l)? == 0 {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::UnexpectedEof,
                    "MPD closed the connection",
                ));
            }
            let l = l.trim_end_matches(['\r', '\n']);
            if l == "OK" {
                return Ok(out);
            }
            if l.starts_with("ACK") {
                return Err(std::io::Error::other(l.to_string()));
            }
            if let Some((k, v)) = l.split_once(": ") {
                out.push((k.to_string(), v.to_string()));
            }
        }
    }

    pub fn state(&mut self) -> Option<String> {
        let st = self.cmd("status").ok()?;
        get(&st, "state").map(|s| s.to_string())
    }

    /// Enabled output names (MPD `outputs`).
    pub fn enabled_outputs(&mut self) -> Option<Vec<String>> {
        let pairs = self.cmd("outputs").ok()?;
        let mut names = Vec::new();
        let mut name: Option<String> = None;
        for (k, v) in pairs {
            match k.as_str() {
                "outputid" => name = None,
                "outputname" => name = Some(v),
                "outputenabled" if v == "1" => {
                    if let Some(n) = name.take() {
                        names.push(n);
                    }
                }
                _ => {}
            }
        }
        Some(names)
    }
}

pub fn get<'a>(pairs: &'a Pairs, key: &str) -> Option<&'a str> {
    pairs
        .iter()
        .find(|(k, _)| k == key)
        .map(|(_, v)| v.as_str())
}

/// Pause local MPD if it is playing. `Ok(Some(previous_state))` when MPD was reached, `Ok(None)` if unreachable.
pub fn pause_local_mpd(addr: &str) -> std::io::Result<Option<String>> {
    let Some(mut m) = Mpd::connect(addr) else {
        return Ok(None);
    };
    let state = m.state().unwrap_or_default();
    if state == "play" {
        m.cmd("pause 1")?;
    }
    Ok(Some(state))
}

/// Stop local MPD (fallback when a paused MPD output still holds the DAC, e.g. `always_on`).
pub fn stop_local_mpd(addr: &str) -> std::io::Result<bool> {
    let Some(mut m) = Mpd::connect(addr) else {
        return Ok(false);
    };
    m.cmd("stop")?;
    Ok(true)
}

#[cfg(test)]
pub(crate) mod testsrv {
    use super::*;
    use std::net::TcpListener;
    use std::sync::{Arc, Mutex};

    /// A scripted fake MPD: answers `status` with `state`, records every command.
    pub fn spawn(state: &'static str, outputs: &'static str) -> (String, Arc<Mutex<Vec<String>>>) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap().to_string();
        let seen = Arc::new(Mutex::new(Vec::<String>::new()));
        let seen_srv = Arc::clone(&seen);
        std::thread::spawn(move || {
            for conn in listener.incoming() {
                let Ok(mut sock) = conn else { break };
                let seen = Arc::clone(&seen_srv);
                std::thread::spawn(move || {
                    let _ = sock.write_all(b"OK MPD 0.24.0\n");
                    let mut r = BufReader::new(sock.try_clone().unwrap());
                    let mut line = String::new();
                    while r.read_line(&mut line).unwrap_or(0) > 0 {
                        let t = line.trim().to_string();
                        seen.lock().unwrap().push(t.clone());
                        let reply = match t.as_str() {
                            "status" => format!("volume: -1\nstate: {state}\nOK\n"),
                            "outputs" => format!("{outputs}OK\n"),
                            _ => "OK\n".to_string(),
                        };
                        if sock.write_all(reply.as_bytes()).is_err() {
                            break;
                        }
                        line.clear();
                    }
                });
            }
        });
        (addr, seen)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pauses_only_when_playing() {
        let (addr, seen) = testsrv::spawn("play", "");
        assert_eq!(pause_local_mpd(&addr).unwrap().as_deref(), Some("play"));
        assert!(seen.lock().unwrap().contains(&"pause 1".to_string()));

        let (addr, seen) = testsrv::spawn("stop", "");
        assert_eq!(pause_local_mpd(&addr).unwrap().as_deref(), Some("stop"));
        assert!(!seen.lock().unwrap().iter().any(|c| c.starts_with("pause")));
    }

    #[test]
    fn unreachable_mpd_is_none() {
        // SAFETY: tests in this module don't read CAPSTAN_MPD_SOCKET concurrently with a writer.
        assert!(pause_local_mpd("127.0.0.1:1").unwrap().is_none());
    }

    #[test]
    fn parses_enabled_outputs() {
        let outs = "outputid: 0\noutputname: bitperfect\nplugin: alsa\noutputenabled: 0\n\
                    outputid: 1\noutputname: dsp\nplugin: pipe\noutputenabled: 1\n";
        let (addr, _) = testsrv::spawn("pause", outs);
        let mut m = Mpd::connect_one(&addr).unwrap();
        assert_eq!(m.enabled_outputs().unwrap(), vec!["dsp".to_string()]);
    }
}
