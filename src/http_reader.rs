// SPDX-License-Identifier: MIT
use std::collections::VecDeque;
use std::io::{self, Read, Seek, SeekFrom};
use std::sync::{Arc, Condvar, Mutex};
use std::thread;
use std::time::Duration;

use symphonia::core::io::MediaSource;

use crate::decoder::{CTRL_STOP, PlaybackControl};
use crate::error::{Result, StreamError};
use crate::http_pool::shared_agent;

/// Byte budget for the background prefetch buffer (~2 MiB, plenty for 24/192 FLAC bursts
/// regardless of TLS record chunk sizes).
pub const PREFETCH_MAX_BYTES: usize = 2 * 1024 * 1024;

struct PrefetchQueue {
    chunks: VecDeque<Vec<u8>>,
    queued_bytes: usize,
    error: Option<io::Error>,
    eof: bool,
    closed: bool,
}

impl PrefetchQueue {
    fn new() -> Self {
        Self {
            chunks: VecDeque::new(),
            queued_bytes: 0,
            error: None,
            eof: false,
            closed: false,
        }
    }
}

/// Push `chunk` into the byte-bounded queue, blocking while queued bytes would exceed `max_bytes`
/// (always allowing the first chunk into an empty queue to avoid deadlock when a chunk > `max_bytes`).
/// Returns `false` if the consumer closed or playback stopped.
fn push_chunk(
    state: &Arc<(Mutex<PrefetchQueue>, Condvar)>,
    max_bytes: usize,
    ctrl: &PlaybackControl,
    chunk: Vec<u8>,
) -> bool {
    let n = chunk.len();
    if n == 0 {
        return true;
    }
    let (lock, cv) = &**state;
    let mut q = lock.lock().unwrap_or_else(|e| e.into_inner());
    while q.queued_bytes > 0 && q.queued_bytes.saturating_add(n) > max_bytes && !q.closed {
        if ctrl.get() == CTRL_STOP {
            q.closed = true;
            cv.notify_all();
            return false;
        }
        let (guard, _) = cv
            .wait_timeout(q, Duration::from_millis(50))
            .unwrap_or_else(|e| e.into_inner());
        q = guard;
    }
    if q.closed || ctrl.get() == CTRL_STOP {
        q.closed = true;
        cv.notify_all();
        return false;
    }
    q.queued_bytes += n;
    q.chunks.push_back(chunk);
    cv.notify_all();
    true
}

fn push_err(state: &Arc<(Mutex<PrefetchQueue>, Condvar)>, err: io::Error) {
    let (lock, cv) = &**state;
    let mut q = lock.lock().unwrap_or_else(|e| e.into_inner());
    if q.error.is_none() {
        q.error = Some(err);
    }
    q.eof = true;
    cv.notify_all();
}

fn mark_eof(state: &Arc<(Mutex<PrefetchQueue>, Condvar)>) {
    let (lock, cv) = &**state;
    let mut q = lock.lock().unwrap_or_else(|e| e.into_inner());
    q.eof = true;
    cv.notify_all();
}

/// Prefetching HTTP stream reader supporting both single-URL streams (BTS/Qobuz)
/// and multi-segment DASH fMP4 streams (`[init, seg1, seg2, ...]`).
///
/// Runs HTTP I/O on a background thread with a **byte-bounded** buffer (`PREFETCH_MAX_BYTES`)
/// so audio decoding never stalls on network jitter and Wi-Fi can burst-fetch & idle even when
/// TLS records arrive as 16 KiB chunks.
pub struct PrefetchHttpReader {
    state: Arc<(Mutex<PrefetchQueue>, Condvar)>,
    cur: Vec<u8>,
    pos: usize,
    eof: bool,
    _worker: Option<thread::JoinHandle<()>>,
}

impl PrefetchHttpReader {
    pub fn open(urls: Vec<String>, ctrl: PlaybackControl) -> Self {
        Self::open_with_cap(urls, PREFETCH_MAX_BYTES, ctrl)
    }

    pub fn open_with_cap(urls: Vec<String>, max_bytes: usize, ctrl: PlaybackControl) -> Self {
        let state = Arc::new((Mutex::new(PrefetchQueue::new()), Condvar::new()));
        let state_bg = Arc::clone(&state);
        let cap = max_bytes.max(1);

        let worker = thread::spawn(move || {
            let agent = shared_agent();

            for url in urls {
                if ctrl.get() == CTRL_STOP {
                    mark_eof(&state_bg);
                    return;
                }
                let mut offset: u64 = 0;
                let mut expected_total: Option<u64> = None;
                let mut attempts: u32 = 0;
                'seg: loop {
                    if ctrl.get() == CTRL_STOP {
                        mark_eof(&state_bg);
                        return;
                    }
                    let mut req = agent.get(&url);
                    if offset > 0 {
                        req = req.set("Range", &format!("bytes={offset}-"));
                    }
                    let resp = match req.call() {
                        Ok(r) => {
                            if offset > 0 && r.status() != 206 {
                                push_err(
                                    &state_bg,
                                    io::Error::new(
                                        io::ErrorKind::ConnectionReset,
                                        "network error: server ignored Range resume",
                                    ),
                                );
                                return;
                            }
                            if expected_total.is_none() {
                                if let Some(cr) = r
                                    .header("Content-Range")
                                    .and_then(parse_content_range_total)
                                {
                                    expected_total = Some(cr);
                                } else if let Some(cl) = r
                                    .header("Content-Length")
                                    .and_then(|s| s.trim().parse::<u64>().ok())
                                {
                                    expected_total = Some(offset.saturating_add(cl));
                                }
                            }
                            r
                        }
                        Err(e) => {
                            if attempts < 3 && ctrl.get() != CTRL_STOP {
                                attempts += 1;
                                thread::sleep(Duration::from_millis(250 * (1 << (attempts - 1))));
                                continue 'seg;
                            }
                            push_err(
                                &state_bg,
                                io::Error::new(
                                    io::ErrorKind::ConnectionReset,
                                    format!("network error: HTTP GET failed: {e}"),
                                ),
                            );
                            return;
                        }
                    };
                    let mut reader = resp.into_reader();
                    let mut buf = vec![0u8; 64 * 1024];
                    loop {
                        if ctrl.get() == CTRL_STOP {
                            mark_eof(&state_bg);
                            return;
                        }
                        match reader.read(&mut buf) {
                            Ok(0) => {
                                if let Some(exp) = expected_total
                                    && offset < exp
                                {
                                    if attempts < 3 && ctrl.get() != CTRL_STOP {
                                        attempts += 1;
                                        thread::sleep(Duration::from_millis(
                                            250 * (1 << (attempts - 1)),
                                        ));
                                        continue 'seg;
                                    }
                                    push_err(
                                        &state_bg,
                                        io::Error::new(
                                            io::ErrorKind::ConnectionReset,
                                            format!(
                                                "network error: truncated HTTP stream ({offset}/{exp} bytes)"
                                            ),
                                        ),
                                    );
                                    return;
                                }
                                break 'seg;
                            }
                            Ok(n) => {
                                offset += n as u64;
                                attempts = 0;
                                if !push_chunk(&state_bg, cap, &ctrl, buf[..n].to_vec()) {
                                    return;
                                }
                            }
                            Err(e) => {
                                let can_retry = attempts < 3 && ctrl.get() != CTRL_STOP;
                                if can_retry {
                                    attempts += 1;
                                    thread::sleep(Duration::from_millis(
                                        250 * (1 << (attempts - 1)),
                                    ));
                                    continue 'seg;
                                }
                                push_err(
                                    &state_bg,
                                    io::Error::new(
                                        e.kind(),
                                        format!("network error: stream read interrupted: {e}"),
                                    ),
                                );
                                return;
                            }
                        }
                    }
                }
            }
            mark_eof(&state_bg);
        });

        Self {
            state,
            cur: Vec::new(),
            pos: 0,
            eof: false,
            _worker: Some(worker),
        }
    }

    /// Construct a byte-bounded prefetch reader backed by an arbitrary `Read` source
    /// (useful for deterministic backpressure tests and local pipelines).
    pub fn from_reader_with_cap<R: Read + Send + 'static>(
        mut reader: R,
        max_bytes: usize,
        ctrl: PlaybackControl,
    ) -> Self {
        let state = Arc::new((Mutex::new(PrefetchQueue::new()), Condvar::new()));
        let state_bg = Arc::clone(&state);
        let cap = max_bytes.max(1);

        let worker = thread::spawn(move || {
            let mut buf = vec![0u8; 64 * 1024];
            loop {
                if ctrl.get() == CTRL_STOP {
                    break;
                }
                match reader.read(&mut buf) {
                    Ok(0) => break,
                    Ok(n) => {
                        if !push_chunk(&state_bg, cap, &ctrl, buf[..n].to_vec()) {
                            return;
                        }
                    }
                    Err(e) => {
                        push_err(&state_bg, e);
                        return;
                    }
                }
            }
            mark_eof(&state_bg);
        });

        Self {
            state,
            cur: Vec::new(),
            pos: 0,
            eof: false,
            _worker: Some(worker),
        }
    }

    /// Number of bytes currently buffered in the background prefetch queue (not counting `self.cur`).
    pub fn queued_bytes(&self) -> usize {
        self.state
            .0
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .queued_bytes
    }
}

impl Drop for PrefetchHttpReader {
    fn drop(&mut self) {
        let (lock, cv) = &*self.state;
        let mut q = lock.lock().unwrap_or_else(|e| e.into_inner());
        q.closed = true;
        q.chunks.clear();
        q.queued_bytes = 0;
        cv.notify_all();
    }
}

impl Read for PrefetchHttpReader {
    fn read(&mut self, out: &mut [u8]) -> io::Result<usize> {
        if self.eof {
            return Ok(0);
        }
        while self.pos >= self.cur.len() {
            let (lock, cv) = &*self.state;
            let mut q = lock.lock().unwrap_or_else(|e| e.into_inner());
            loop {
                if let Some(chunk) = q.chunks.pop_front() {
                    q.queued_bytes = q.queued_bytes.saturating_sub(chunk.len());
                    cv.notify_all();
                    if chunk.is_empty() {
                        continue;
                    }
                    self.cur = chunk;
                    self.pos = 0;
                    break;
                }
                if let Some(err) = q.error.take() {
                    self.eof = true;
                    return Err(err);
                }
                if q.eof || q.closed {
                    self.eof = true;
                    return Ok(0);
                }
                q = cv.wait(q).unwrap_or_else(|e| e.into_inner());
            }
        }
        let avail = self.cur.len() - self.pos;
        let n = avail.min(out.len());
        out[..n].copy_from_slice(&self.cur[self.pos..self.pos + n]);
        self.pos += n;
        Ok(n)
    }
}

/// Parse total byte length from an HTTP `Content-Range: bytes start-end/total` header.
fn parse_content_range_total(hdr: &str) -> Option<u64> {
    let (_, total) = hdr.trim().rsplit_once('/')?;
    if total == "*" {
        return None;
    }
    total.trim().parse::<u64>().ok().filter(|&n| n > 0)
}

/// Seekable HTTP `MediaSource` backed by HTTP `Range: bytes=offset-` requests on [`shared_agent`].
///
/// Used when seeking progressive HTTP streams (FLAC, WAV, MP3, M4A) so Symphonia's demuxer
/// can perform accurate time-based seeks directly over byte ranges.
pub struct RangeHttpMediaSource {
    url: String,
    len: u64,
    pos: u64,
    stream_pos: u64,
    ctrl: PlaybackControl,
    reader: Mutex<Option<Box<dyn Read + Send>>>,
}

impl RangeHttpMediaSource {
    /// Probe whether `url` supports HTTP byte-range requests and return its total byte length.
    ///
    /// Returns:
    /// - `Ok(Some(total_len))` if the server returned `206 Partial Content` with a known total size.
    /// - `Ok(None)` if the server ignored `Range` (returned `200`) or omitted total length.
    /// - `Err(_)` on network/HTTP failure.
    pub fn probe_seekable(url: &str) -> Result<Option<u64>> {
        let resp = shared_agent()
            .get(url)
            .set("Range", "bytes=0-0")
            .timeout(Duration::from_secs(10))
            .call()
            .map_err(|e| StreamError::Http(format!("range probe failed: {e}")))?;
        if resp.status() != 206 {
            return Ok(None);
        }
        let total = resp
            .header("Content-Range")
            .and_then(parse_content_range_total);
        Ok(total)
    }

    pub fn open_seekable(url: String, total_len: u64, ctrl: PlaybackControl) -> Self {
        Self {
            url,
            len: total_len,
            pos: 0,
            stream_pos: 0,
            ctrl,
            reader: Mutex::new(None),
        }
    }

    fn open_range_at(&self, offset: u64) -> io::Result<Box<dyn Read + Send>> {
        let agent = shared_agent();
        let mut attempts = 0u32;
        loop {
            if self.ctrl.get() == CTRL_STOP {
                return Err(io::Error::new(
                    io::ErrorKind::Interrupted,
                    "playback stopped",
                ));
            }
            let resp = agent
                .get(&self.url)
                .set("Range", &format!("bytes={offset}-"))
                .call();
            match resp {
                Ok(r) => {
                    if offset > 0 && r.status() != 206 {
                        return Err(io::Error::new(
                            io::ErrorKind::Unsupported,
                            "server ignored HTTP Range request",
                        ));
                    }
                    return Ok(Box::new(r.into_reader()));
                }
                Err(e) => {
                    if attempts < 2 && self.ctrl.get() != CTRL_STOP {
                        attempts += 1;
                        thread::sleep(Duration::from_millis(200 * attempts as u64));
                        continue;
                    }
                    return Err(io::Error::new(
                        io::ErrorKind::ConnectionReset,
                        format!("network error: HTTP Range GET failed: {e}"),
                    ));
                }
            }
        }
    }
}

impl Read for RangeHttpMediaSource {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if buf.is_empty() || self.pos >= self.len {
            return Ok(0);
        }
        if self.ctrl.get() == CTRL_STOP {
            return Err(io::Error::new(
                io::ErrorKind::Interrupted,
                "playback stopped",
            ));
        }
        let mut guard = self.reader.lock().unwrap_or_else(|e| e.into_inner());
        if guard.is_none() || self.stream_pos != self.pos {
            *guard = Some(self.open_range_at(self.pos)?);
            self.stream_pos = self.pos;
        }
        let mut attempts = 0u32;
        loop {
            let Some(ref mut r) = *guard else {
                return Ok(0);
            };
            match r.read(buf) {
                Ok(n) => {
                    self.pos += n as u64;
                    self.stream_pos += n as u64;
                    return Ok(n);
                }
                Err(_) if attempts < 2 && self.ctrl.get() != CTRL_STOP => {
                    attempts += 1;
                    *guard = Some(self.open_range_at(self.pos)?);
                    self.stream_pos = self.pos;
                }
                Err(e) => {
                    *guard = None;
                    return Err(io::Error::new(
                        e.kind(),
                        format!("network error: range stream read interrupted: {e}"),
                    ));
                }
            }
        }
    }
}

impl Seek for RangeHttpMediaSource {
    fn seek(&mut self, style: SeekFrom) -> io::Result<u64> {
        let target: i128 = match style {
            SeekFrom::Start(off) => off as i128,
            SeekFrom::Current(delta) => (self.pos as i128) + (delta as i128),
            SeekFrom::End(delta) => (self.len as i128) + (delta as i128),
        };
        if target < 0 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "cannot seek before start of stream",
            ));
        }
        let new_pos = (target as u64).min(self.len);
        if new_pos != self.stream_pos {
            let mut guard = self.reader.lock().unwrap_or_else(|e| e.into_inner());
            *guard = None;
        }
        self.pos = new_pos;
        Ok(self.pos)
    }
}

impl MediaSource for RangeHttpMediaSource {
    fn is_seekable(&self) -> bool {
        true
    }

    fn byte_len(&self) -> Option<u64> {
        Some(self.len)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{BufRead, BufReader, Write};
    use std::net::TcpListener;
    use std::sync::atomic::{AtomicUsize, Ordering};

    /// Synthetic reader emitting fixed-size chunks while counting total bytes produced.
    struct ChunkCountingReader {
        chunk_size: usize,
        total_bytes: usize,
        emitted: usize,
        produced: Arc<AtomicUsize>,
    }

    impl Read for ChunkCountingReader {
        fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
            if self.emitted >= self.total_bytes {
                return Ok(0);
            }
            let remaining = self.total_bytes - self.emitted;
            let n = remaining.min(self.chunk_size).min(buf.len());
            for (i, slot) in buf[..n].iter_mut().enumerate() {
                *slot = ((self.emitted + i) & 0xff) as u8;
            }
            self.emitted += n;
            self.produced.fetch_add(n, Ordering::SeqCst);
            Ok(n)
        }
    }

    #[test]
    fn prefetch_reader_enforces_byte_bounded_backpressure() {
        // 1) Small 1 KiB chunks into a 64 KiB byte cap: must buffer > 32 chunks (proving
        //    we bound by BYTES, not raw chunk count) and pause once the 64 KiB budget is full.
        let cap = 64 * 1024usize;
        let total = 256 * 1024usize;
        let produced = Arc::new(AtomicUsize::new(0));
        let src = ChunkCountingReader {
            chunk_size: 1024,
            total_bytes: total,
            emitted: 0,
            produced: Arc::clone(&produced),
        };
        let mut reader = PrefetchHttpReader::from_reader_with_cap(src, cap, PlaybackControl::new());

        // Let the producer fill the byte budget and hit backpressure.
        for _ in 0..40 {
            if reader.queued_bytes() >= cap {
                break;
            }
            thread::sleep(Duration::from_millis(5));
        }
        let queued = reader.queued_bytes();
        let prod_so_far = produced.load(Ordering::SeqCst);
        assert_eq!(
            queued, cap,
            "buffer should fill up to the 64 KiB byte cap (got {queued})"
        );
        // Producer has at most one in-flight 1 KiB chunk blocked waiting to push.
        assert!(
            prod_so_far <= cap + 1024,
            "producer must pause under byte-bounded backpressure (produced {prod_so_far}, cap {cap})"
        );
        assert!(
            prod_so_far > 32 * 1024,
            "1 KiB chunks must fill past 32 chunks up to the byte cap (produced {prod_so_far})"
        );

        // Drain the entire 256 KiB stream and verify byte-exact integrity + producer resume.
        let mut out = Vec::with_capacity(total);
        reader.read_to_end(&mut out).unwrap();
        assert_eq!(out.len(), total);
        assert_eq!(produced.load(Ordering::SeqCst), total);
        for (i, &b) in out.iter().enumerate() {
            assert_eq!(b, (i & 0xff) as u8);
        }
    }

    #[test]
    fn range_http_media_source_probes_and_seeks_across_ranges() {
        let payload: Arc<Vec<u8>> = Arc::new((0u32..4096).map(|i| (i % 251) as u8).collect());
        let data_srv = Arc::clone(&payload);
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
                let mut range_hdr: Option<String> = None;
                loop {
                    let mut h = String::new();
                    if reader.read_line(&mut h).unwrap_or(0) == 0 || h == "\r\n" {
                        break;
                    }
                    if let Some(v) = h.to_ascii_lowercase().strip_prefix("range:") {
                        range_hdr = Some(v.trim().to_string());
                    }
                }
                let path = req_line.split_whitespace().nth(1).unwrap_or("/");
                if path == "/nonseekable" {
                    let hdr = format!(
                        "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                        data_srv.len()
                    );
                    let _ = sock.write_all(hdr.as_bytes());
                    let _ = sock.write_all(&data_srv);
                    continue;
                }
                let total = data_srv.len();
                if let Some(r) = range_hdr.and_then(|s| s.strip_prefix("bytes=").map(String::from))
                {
                    let (s_str, e_str) = r.split_once('-').unwrap_or(("0", ""));
                    let start: usize = s_str.parse().unwrap_or(0);
                    let end: usize = if e_str.is_empty() {
                        total - 1
                    } else {
                        e_str.parse::<usize>().unwrap_or(total - 1).min(total - 1)
                    };
                    let slice = &data_srv[start..=end];
                    let hdr = format!(
                        "HTTP/1.1 206 Partial Content\r\nContent-Range: bytes {start}-{end}/{total}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                        slice.len()
                    );
                    let _ = sock.write_all(hdr.as_bytes());
                    let _ = sock.write_all(slice);
                } else {
                    let hdr = format!(
                        "HTTP/1.1 200 OK\r\nContent-Length: {total}\r\nConnection: close\r\n\r\n"
                    );
                    let _ = sock.write_all(hdr.as_bytes());
                    let _ = sock.write_all(&data_srv);
                }
            }
        });

        // 1) Non-seekable server (returns 200 ignoring Range) -> None
        let nonseek_url = format!("http://{addr}/nonseekable");
        assert_eq!(
            RangeHttpMediaSource::probe_seekable(&nonseek_url).unwrap(),
            None
        );

        // 2) Seekable server (returns 206 + Content-Range) -> Some(4096)
        let seek_url = format!("http://{addr}/track.bin");
        let len = RangeHttpMediaSource::probe_seekable(&seek_url)
            .unwrap()
            .unwrap();
        assert_eq!(len, 4096);

        let mut src = RangeHttpMediaSource::open_seekable(seek_url, len, PlaybackControl::new());
        assert!(src.is_seekable());
        assert_eq!(src.byte_len(), Some(4096));

        // Seek forward to byte 2000 and read 16 bytes
        assert_eq!(src.seek(SeekFrom::Start(2000)).unwrap(), 2000);
        let mut buf = [0u8; 16];
        src.read_exact(&mut buf).unwrap();
        assert_eq!(&buf, &payload[2000..2016]);

        // Seek relative to End(-32) and read 32 bytes
        assert_eq!(src.seek(SeekFrom::End(-32)).unwrap(), 4064);
        let mut tail = [0u8; 32];
        src.read_exact(&mut tail).unwrap();
        assert_eq!(&tail, &payload[4064..4096]);

        // Seek backwards to Start(10) and read 8 bytes
        assert_eq!(src.seek(SeekFrom::Start(10)).unwrap(), 10);
        let mut head = [0u8; 8];
        src.read_exact(&mut head).unwrap();
        assert_eq!(&head, &payload[10..18]);

        srv.join().unwrap();
    }

    #[test]
    fn prefetch_reader_retries_truncated_http_body_with_range_resume() {
        let payload: Arc<Vec<u8>> = Arc::new((0u32..2048).map(|i| (i % 251) as u8).collect());
        let data_srv = Arc::clone(&payload);
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();

        let srv = thread::spawn(move || {
            for attempt in 0..2 {
                let Ok((mut sock, _)) = listener.accept() else {
                    break;
                };
                let mut reader = BufReader::new(sock.try_clone().unwrap());
                let mut req_line = String::new();
                if reader.read_line(&mut req_line).unwrap_or(0) == 0 {
                    continue;
                }
                let mut range_hdr: Option<String> = None;
                loop {
                    let mut h = String::new();
                    if reader.read_line(&mut h).unwrap_or(0) == 0 || h == "\r\n" {
                        break;
                    }
                    if let Some(v) = h.to_ascii_lowercase().strip_prefix("range:") {
                        range_hdr = Some(v.trim().to_string());
                    }
                }
                let total = data_srv.len();
                if attempt == 0 {
                    // Lie about Content-Length and drop connection halfway (simulates dropped Wi-Fi/TLS EOF).
                    let hdr = format!(
                        "HTTP/1.1 200 OK\r\nContent-Length: {total}\r\nConnection: close\r\n\r\n"
                    );
                    let _ = sock.write_all(hdr.as_bytes());
                    let _ = sock.write_all(&data_srv[..700]);
                } else {
                    let start: usize = range_hdr
                        .as_deref()
                        .and_then(|r| r.strip_prefix("bytes="))
                        .and_then(|r| r.split_once('-'))
                        .and_then(|(s, _)| s.parse().ok())
                        .unwrap_or(0);
                    let rest = &data_srv[start..];
                    let hdr = format!(
                        "HTTP/1.1 206 Partial Content\r\nContent-Range: bytes {start}-{}/{total}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                        total - 1,
                        rest.len()
                    );
                    let _ = sock.write_all(hdr.as_bytes());
                    let _ = sock.write_all(rest);
                }
            }
        });

        let url = format!("http://{addr}/seg.m4s");
        let mut reader = PrefetchHttpReader::open(vec![url], PlaybackControl::new());
        let mut out = Vec::new();
        reader.read_to_end(&mut out).unwrap();
        assert_eq!(out, *payload);
        srv.join().unwrap();
    }
}
