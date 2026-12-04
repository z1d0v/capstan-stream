// SPDX-License-Identifier: MIT
use std::io::{self, Read};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU8, Ordering};
use std::thread;
use std::time::{Duration, Instant};

use symphonia::core::audio::{AudioBufferRef, Signal};
use symphonia::core::codecs::{
    CODEC_TYPE_AAC, CODEC_TYPE_ALAC, CODEC_TYPE_FLAC, CODEC_TYPE_MP3, CODEC_TYPE_NULL,
    CODEC_TYPE_OPUS, CODEC_TYPE_VORBIS, CodecType, DecoderOptions,
};
use symphonia::core::errors::Error as SymphoniaError;
use symphonia::core::formats::{FormatOptions, SeekMode, SeekTo};
use symphonia::core::io::{MediaSource, MediaSourceStream, ReadOnlySource};
use symphonia::core::meta::MetadataOptions;
use symphonia::core::probe::Hint;
use symphonia::core::units::Time;

use crate::error::{Result, StreamError};
use crate::manifest::dash_seek_target;
use crate::output::{AudioSink, OutputConfig, OutputKind, SourceInfo, open_sink};
use crate::provider::StreamSource;

pub use crate::http_reader::{PREFETCH_MAX_BYTES, PrefetchHttpReader, RangeHttpMediaSource};

pub const CTRL_PLAYING: u8 = 0;
pub const CTRL_PAUSED: u8 = 1;
pub const CTRL_STOP: u8 = 2;

/// Paused this long: close the audio device (same grace as the playback hold, see `hold::PAUSE_GRACE`).
pub const RELEASE_AFTER_PAUSE: Duration = crate::hold::PAUSE_GRACE;

#[derive(Debug, Clone)]
pub struct PlaybackControl {
    state: Arc<AtomicU8>,
    held: Arc<AtomicBool>,
}

impl Default for PlaybackControl {
    fn default() -> Self {
        Self::new()
    }
}

impl PlaybackControl {
    pub fn new() -> Self {
        Self {
            state: Arc::new(AtomicU8::new(CTRL_PLAYING)),
            held: Arc::new(AtomicBool::new(false)),
        }
    }

    pub fn pause(&self) {
        let _ = self.state.compare_exchange(
            CTRL_PLAYING,
            CTRL_PAUSED,
            Ordering::SeqCst,
            Ordering::SeqCst,
        );
    }

    pub fn resume(&self) {
        let _ = self.state.compare_exchange(
            CTRL_PAUSED,
            CTRL_PLAYING,
            Ordering::SeqCst,
            Ordering::SeqCst,
        );
    }

    pub fn stop(&self) {
        self.state.store(CTRL_STOP, Ordering::SeqCst);
    }

    pub fn get(&self) -> u8 {
        self.state.load(Ordering::SeqCst)
    }

    /// True while this playback has the audio device open.
    pub fn device_held(&self) -> bool {
        self.held.load(Ordering::SeqCst)
    }

    fn set_held(&self, v: bool) {
        self.held.store(v, Ordering::SeqCst);
    }
}

#[derive(Debug, Clone)]
pub struct DecodedFormat {
    pub sample_rate: u32,
    pub bits: u32,
    pub channels: u32,
    pub codec: String,
    /// This track goes through capstan-dsp with DSEE asked for (capstan-stream's setting, 44.1/48 kHz stereo only).
    pub dsee: bool,
}

#[derive(Debug, Clone)]
pub struct PlaybackSummary {
    pub format: DecodedFormat,
    pub frames_played: u64,
    pub stopped_early: bool,
}

/// Play a resolved `StreamSource` (BTS direct URL or DASH fMP4 segments) from the start.
pub fn play_http_source<F>(
    source: &StreamSource,
    output_cfg: &OutputConfig,
    ctrl: PlaybackControl,
    on_progress: F,
) -> Result<PlaybackSummary>
where
    F: FnMut(&DecodedFormat, f64, bool),
{
    play_http_source_at(source, 0.0, 0.0, output_cfg, ctrl, on_progress)
}

/// Play a resolved `StreamSource` starting at `start_position_s` seconds.
///
/// - For `start_position_s <= 0.0`, uses the byte-bounded [`PrefetchHttpReader`] directly.
/// - For DASH segmented streams with `start_position_s > 0.0`, computes the target segment index
///   via [`dash_seek_target`], prepends the initialization segment so Symphonia's fMP4 demuxer
///   initializes cleanly, and trims fractional sub-segment audio frames.
/// - For progressive HTTP `DirectUrl` streams with `start_position_s > 0.0`, probes HTTP
///   byte-range support via [`RangeHttpMediaSource`] and performs an accurate Symphonia seek.
pub fn play_http_source_at<F>(
    source: &StreamSource,
    start_position_s: f64,
    track_duration_s: f64,
    output_cfg: &OutputConfig,
    ctrl: PlaybackControl,
    on_progress: F,
) -> Result<PlaybackSummary>
where
    F: FnMut(&DecodedFormat, f64, bool),
{
    let target_s = if start_position_s.is_finite() && start_position_s > 0.0 {
        start_position_s
    } else {
        0.0
    };

    if target_s <= 0.0 {
        let (urls, mime) = match source {
            StreamSource::DirectUrl { url, mime, .. } => (vec![url.clone()], mime.as_str()),
            StreamSource::DashSegments { urls, mime, .. } => (urls.clone(), mime.as_str()),
        };
        let reader = PrefetchHttpReader::open(urls, ctrl.clone());
        return decode_and_play_media_source(
            Box::new(ReadOnlySource::new(reader)),
            Some(mime),
            None,
            0.0,
            0.0,
            output_cfg,
            ctrl,
            on_progress,
        );
    }

    match source {
        StreamSource::DashSegments {
            urls,
            mime,
            timescale,
            segment_durations,
            ..
        } => {
            if urls.len() < 2 {
                return Err(StreamError::Decode(
                    "DASH stream has no playable media segments".into(),
                ));
            }
            let (seg_idx, seg_start_s) = dash_seek_target(
                urls.len() - 1,
                *timescale,
                segment_durations,
                track_duration_s,
                target_s,
            )
            .ok_or_else(|| StreamError::Decode("active DASH stream is not seekable".into()))?;
            let mut sliced = Vec::with_capacity(urls.len() - seg_idx);
            // Always re-send the fMP4 initialization segment so Symphonia can parse moov/track headers.
            sliced.push(urls[0].clone());
            sliced.extend_from_slice(&urls[1 + seg_idx..]);
            let skip_s = (target_s - seg_start_s).max(0.0);
            let reader = PrefetchHttpReader::open(sliced, ctrl.clone());
            decode_and_play_media_source(
                Box::new(ReadOnlySource::new(reader)),
                Some(mime.as_str()),
                None,
                seg_start_s,
                skip_s,
                output_cfg,
                ctrl,
                on_progress,
            )
        }
        StreamSource::DirectUrl { url, mime, .. } => {
            let total_len = RangeHttpMediaSource::probe_seekable(url)?.ok_or_else(|| {
                StreamError::Decode(
                    "active stream is not seekable (server does not support HTTP byte ranges)"
                        .into(),
                )
            })?;
            let range_src =
                RangeHttpMediaSource::open_seekable(url.clone(), total_len, ctrl.clone());
            decode_and_play_media_source(
                Box::new(range_src),
                Some(mime.as_str()),
                Some(target_s),
                0.0,
                0.0,
                output_cfg,
                ctrl,
                on_progress,
            )
        }
    }
}

/// Decode any Symphonia-supported stream (`FLAC`, `fMP4/ISOMP4`, `AAC`, `OGG`, `MP3`) from a `Read`
/// source and stream bit-perfect interleaved stereo `S32_LE` PCM to the audio sink.
pub fn decode_and_play_reader<F>(
    reader: Box<dyn Read + Send + Sync>,
    mime_hint: Option<&str>,
    output_cfg: &OutputConfig,
    ctrl: PlaybackControl,
    on_progress: F,
) -> Result<PlaybackSummary>
where
    F: FnMut(&DecodedFormat, f64, bool),
{
    decode_and_play_media_source(
        Box::new(ReadOnlySource::new(reader)),
        mime_hint,
        None,
        0.0,
        0.0,
        output_cfg,
        ctrl,
        on_progress,
    )
}

/// Decode any Symphonia `MediaSource` with optional container-level seek (`seek_to_s`) or
/// post-decode frame trim (`base_elapsed_s` + `skip_s`, used for DASH segment seeking).
#[allow(clippy::too_many_arguments)]
pub fn decode_and_play_media_source<F>(
    source: Box<dyn MediaSource>,
    mime_hint: Option<&str>,
    seek_to_s: Option<f64>,
    mut base_elapsed_s: f64,
    skip_s: f64,
    output_cfg: &OutputConfig,
    ctrl: PlaybackControl,
    mut on_progress: F,
) -> Result<PlaybackSummary>
where
    F: FnMut(&DecodedFormat, f64, bool),
{
    let mss = MediaSourceStream::new(source, Default::default());
    let mut hint = Hint::new();
    if let Some(m) = mime_hint {
        hint.mime_type(m);
        if m.contains("flac") {
            hint.with_extension("flac");
        } else if m.contains("mp4") || m.contains("m4a") {
            hint.with_extension("m4a");
        } else if m.contains("wav") {
            hint.with_extension("wav");
        } else if m.contains("mpeg") || m.contains("mp3") {
            hint.with_extension("mp3");
        }
    }

    let probed = symphonia::default::get_probe()
        .format(
            &hint,
            mss,
            &FormatOptions::default(),
            &MetadataOptions::default(),
        )
        .map_err(|e| classify_symphonia_err("container probe failed", e))?;

    let mut format = probed.format;
    let track = format
        .tracks()
        .iter()
        .find(|t| t.codec_params.codec != CODEC_TYPE_NULL)
        .ok_or_else(|| StreamError::Decode("no audio track found in stream".into()))?;

    let track_id = track.id;
    let params = track.codec_params.clone();
    let sample_rate = params
        .sample_rate
        .ok_or_else(|| StreamError::Decode("missing sample rate in stream".into()))?;
    let channels = params.channels.map(|c| c.count() as u32).unwrap_or(2);
    let bits = params.bits_per_sample.unwrap_or(16);
    let codec_name = codec_display_name(params.codec);

    let mut decoder = symphonia::default::get_codecs()
        .make(&params, &DecoderOptions::default())
        .map_err(|e| StreamError::Decode(format!("decoder init failed: {e}")))?;

    if let Some(target_s) = seek_to_s.filter(|t| t.is_finite() && *t > 0.0) {
        let seeked = format
            .seek(
                SeekMode::Accurate,
                SeekTo::Time {
                    time: Time::from(target_s),
                    track_id: Some(track_id),
                },
            )
            .map_err(|e| classify_symphonia_err("stream seek failed", e))?;
        decoder.reset();
        base_elapsed_s = params
            .time_base
            .map(|tb| {
                let t = tb.calc_time(seeked.actual_ts);
                t.seconds as f64 + t.frac
            })
            .unwrap_or(target_s);
    }

    let src = SourceInfo::new(
        &codec_name,
        sample_rate,
        bits,
        channels,
        output_cfg.kbps_hint,
    );
    let (first, dsee) = open_sink(output_cfg, &src)?;
    let mut fmt = DecodedFormat {
        sample_rate,
        bits,
        channels: 2, // always output stereo interleaved to CXD3778GF / capstan-dsp
        codec: codec_name,
        dsee,
    };

    struct HeldGuard(PlaybackControl);
    impl Drop for HeldGuard {
        fn drop(&mut self) {
            self.0.set_held(false);
        }
    }

    let mut sink: Option<Box<dyn AudioSink>> = Some(first);
    ctrl.set_held(true);
    let _held_guard = HeldGuard(ctrl.clone());
    let mut stereo_buf: Vec<i32> = Vec::with_capacity(8192);
    let mut frames_played: u64 = 0;
    let mut frames_skipped: u64 = 0;
    let mut skip_frames_remaining: u64 = if skip_s.is_finite() && skip_s > 0.0 {
        (skip_s * sample_rate as f64).round() as u64
    } else {
        0
    };
    let mut last_cb = Instant::now() - Duration::from_secs(1);
    let mut stopped_early = false;

    on_progress(
        &fmt,
        base_elapsed_s + skip_s.max(0.0),
        ctrl.get() == CTRL_PAUSED,
    );

    loop {
        match ctrl.get() {
            CTRL_STOP => {
                stopped_early = true;
                if let Some(mut s) = sink.take() {
                    s.drop_immediate()?;
                }
                ctrl.set_held(false);
                break;
            }
            CTRL_PAUSED => {
                let elapsed =
                    base_elapsed_s + (frames_skipped + frames_played) as f64 / sample_rate as f64;
                let still_held = sink.as_mut().is_some_and(|s| s.pause_hold());
                if !still_held {
                    sink = None;
                    ctrl.set_held(false);
                }
                on_progress(&fmt, elapsed, true);
                // Keep the device for the pause grace, then close it so MPD (or anyone) can take it.
                let paused_at = Instant::now();
                while ctrl.get() == CTRL_PAUSED {
                    thread::sleep(Duration::from_millis(if sink.is_some() {
                        100
                    } else {
                        500
                    }));
                    if sink.is_some() && paused_at.elapsed() >= RELEASE_AFTER_PAUSE {
                        if let Some(mut s) = sink.take() {
                            let _ = s.drop_immediate();
                        }
                        ctrl.set_held(false);
                        on_progress(&fmt, elapsed, true);
                    }
                }
                if ctrl.get() == CTRL_STOP {
                    stopped_early = true;
                    if let Some(mut s) = sink.take() {
                        s.drop_immediate()?;
                    }
                    ctrl.set_held(false);
                    break;
                }
                if sink.is_none() {
                    // Resume after the grace: hand the DAC over again (MPD may have played meanwhile).
                    let (again, dsee) = open_sink(output_cfg, &src)?;
                    fmt.dsee = dsee;
                    sink = Some(again);
                    ctrl.set_held(true);
                } else if output_cfg.kind != OutputKind::Null
                    && output_cfg.kind != OutputKind::Stdout
                {
                    // Resume within the grace, device still ours: make sure capstan-audio did not idle the DAC.
                    crate::dacwake::wake_before_open(&output_cfg.device);
                }
                let elapsed =
                    base_elapsed_s + (frames_skipped + frames_played) as f64 / sample_rate as f64;
                on_progress(&fmt, elapsed, false);
            }
            _ => {}
        }

        let packet = match format.next_packet() {
            Ok(p) => p,
            Err(SymphoniaError::IoError(ref e)) if e.kind() == io::ErrorKind::UnexpectedEof => {
                break;
            }
            Err(SymphoniaError::ResetRequired) => {
                decoder.reset();
                continue;
            }
            Err(e) => {
                return Err(classify_symphonia_err("packet read failed", e));
            }
        };

        if packet.track_id() != track_id {
            continue;
        }

        let decoded = match decoder.decode(&packet) {
            Ok(d) => d,
            Err(SymphoniaError::DecodeError(_)) => continue, // skip corrupt frame cleanly
            Err(e) => return Err(StreamError::Decode(format!("frame decode failed: {e}"))),
        };

        stereo_buf.clear();
        audio_buf_to_interleaved_s32(&decoded, channels as usize, &mut stereo_buf);
        if !stereo_buf.is_empty() {
            let mut slice = stereo_buf.as_slice();
            if skip_frames_remaining > 0 {
                let pkt_frames = (slice.len() / 2) as u64;
                let to_skip = pkt_frames.min(skip_frames_remaining);
                skip_frames_remaining -= to_skip;
                frames_skipped += to_skip;
                slice = &slice[(to_skip as usize) * 2..];
            }
            if !slice.is_empty() {
                if let Some(s) = sink.as_mut() {
                    s.write_interleaved_s32(slice)?;
                }
                frames_played += (slice.len() / 2) as u64;
                if last_cb.elapsed() >= Duration::from_millis(250) {
                    let elapsed = base_elapsed_s
                        + (frames_skipped + frames_played) as f64 / sample_rate as f64;
                    on_progress(&fmt, elapsed, false);
                    last_cb = Instant::now();
                }
            }
        }
    }

    if !stopped_early {
        if let Some(mut s) = sink.take() {
            s.drain()?;
        }
    }
    drop(sink);
    ctrl.set_held(false);

    Ok(PlaybackSummary {
        format: fmt,
        frames_played,
        stopped_early,
    })
}

fn classify_symphonia_err(ctx: &str, e: SymphoniaError) -> StreamError {
    let msg = format!("{ctx}: {e}");
    let lower = msg.to_ascii_lowercase();
    if matches!(e, SymphoniaError::IoError(_))
        && (lower.contains("network error")
            || lower.contains("http get failed")
            || lower.contains("timed out")
            || lower.contains("connection reset")
            || lower.contains("connection failed")
            || lower.contains("dns failed"))
    {
        return StreamError::Network(msg);
    }
    StreamError::Decode(msg)
}

/// Bit-exact conversion of decoded Symphonia samples to interleaved stereo signed 32-bit PCM (`S32_LE`).
/// Preserves full 16-bit (`<< 16`), 24-bit (`<< 8`), and 32-bit integer precision with zero dither/resampling.
pub fn audio_buf_to_interleaved_s32(buf: &AudioBufferRef<'_>, _src_ch: usize, out: &mut Vec<i32>) {
    let frames = buf.frames();
    let actual_ch = buf.spec().channels.count();
    if frames == 0 || actual_ch == 0 {
        return;
    }
    out.reserve(frames * 2);
    let r_ch = if actual_ch >= 2 { 1 } else { 0 };

    match buf {
        AudioBufferRef::S32(b) => {
            let l = b.chan(0);
            let r = b.chan(r_ch);
            for i in 0..frames {
                out.push(l[i]);
                out.push(r[i]);
            }
        }
        AudioBufferRef::S24(b) => {
            let l = b.chan(0);
            let r = b.chan(r_ch);
            for i in 0..frames {
                out.push(l[i].inner() << 8);
                out.push(r[i].inner() << 8);
            }
        }
        AudioBufferRef::S16(b) => {
            let l = b.chan(0);
            let r = b.chan(r_ch);
            for i in 0..frames {
                out.push((l[i] as i32) << 16);
                out.push((r[i] as i32) << 16);
            }
        }
        AudioBufferRef::S8(b) => {
            let l = b.chan(0);
            let r = b.chan(r_ch);
            for i in 0..frames {
                out.push((l[i] as i32) << 24);
                out.push((r[i] as i32) << 24);
            }
        }
        AudioBufferRef::U8(b) => {
            let l = b.chan(0);
            let r = b.chan(r_ch);
            for i in 0..frames {
                out.push(((l[i] as i32) - 128) << 24);
                out.push(((r[i] as i32) - 128) << 24);
            }
        }
        AudioBufferRef::U16(b) => {
            let l = b.chan(0);
            let r = b.chan(r_ch);
            for i in 0..frames {
                out.push(((l[i] as i32) - 32768) << 16);
                out.push(((r[i] as i32) - 32768) << 16);
            }
        }
        AudioBufferRef::U24(b) => {
            let l = b.chan(0);
            let r = b.chan(r_ch);
            for i in 0..frames {
                out.push(((l[i].inner() as i32) - 0x80_0000) << 8);
                out.push(((r[i].inner() as i32) - 0x80_0000) << 8);
            }
        }
        AudioBufferRef::U32(b) => {
            let l = b.chan(0);
            let r = b.chan(r_ch);
            for i in 0..frames {
                out.push((l[i] ^ 0x8000_0000) as i32);
                out.push((r[i] ^ 0x8000_0000) as i32);
            }
        }
        AudioBufferRef::F32(b) => {
            let l = b.chan(0);
            let r = b.chan(r_ch);
            for i in 0..frames {
                out.push(f32_to_s32(l[i]));
                out.push(f32_to_s32(r[i]));
            }
        }
        AudioBufferRef::F64(b) => {
            let l = b.chan(0);
            let r = b.chan(r_ch);
            for i in 0..frames {
                out.push(f64_to_s32(l[i]));
                out.push(f64_to_s32(r[i]));
            }
        }
    }
}

#[inline]
fn f32_to_s32(x: f32) -> i32 {
    let clamped = x.clamp(-1.0, 1.0);
    if clamped >= 1.0 {
        i32::MAX
    } else {
        (clamped * 2_147_483_648.0_f32) as i32
    }
}

#[inline]
fn f64_to_s32(x: f64) -> i32 {
    let clamped = x.clamp(-1.0, 1.0);
    if clamped >= 1.0 {
        i32::MAX
    } else {
        (clamped * 2_147_483_648.0_f64) as i32
    }
}

pub fn codec_display_name(codec: CodecType) -> String {
    if codec == CODEC_TYPE_FLAC {
        "FLAC".into()
    } else if codec == CODEC_TYPE_AAC {
        "AAC".into()
    } else if codec == CODEC_TYPE_MP3 {
        "MP3".into()
    } else if codec == CODEC_TYPE_VORBIS {
        "Vorbis".into()
    } else if codec == CODEC_TYPE_ALAC {
        "ALAC".into()
    } else if codec == CODEC_TYPE_OPUS {
        "Opus".into()
    } else {
        "PCM".into()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use symphonia::core::audio::{AudioBuffer, Channels, SignalSpec};

    #[test]
    fn mono_buffer_duplicates_to_stereo_without_panicking() {
        // Container header claimed 2ch, decoded packet actually carries 1ch (mono).
        let spec = SignalSpec::new(44100, Channels::FRONT_LEFT);
        let mut buf = AudioBuffer::<i16>::new(4, spec);
        buf.render_reserved(Some(4));
        buf.chan_mut(0).copy_from_slice(&[1000, -1000, 0, i16::MAX]);
        let mut out = Vec::new();
        audio_buf_to_interleaved_s32(
            &AudioBufferRef::S16(std::borrow::Cow::Owned(buf)),
            2,
            &mut out,
        );
        assert_eq!(out.len(), 8);
        assert_eq!(out[0], out[1]);
        assert_eq!(out[0], 1000i32 << 16);
        assert_eq!(out[2], out[3]);
        assert_eq!(out[2], -1000i32 << 16);
    }

    #[test]
    fn classifies_network_io_error_as_network() {
        let io = std::io::Error::new(
            std::io::ErrorKind::ConnectionReset,
            "network stream read failed: connection reset",
        );
        let err = classify_symphonia_err("decode failed", SymphoniaError::IoError(io));
        assert!(matches!(err, StreamError::Network(_)), "got {err:?}");
        assert_eq!(
            crate::services::classify(&err),
            Some(crate::services::ServiceErrorCode::Network)
        );
    }

    #[test]
    fn play_http_source_at_seeks_range_capable_wav_stream() {
        use std::io::{BufRead, BufReader, Write};
        use std::net::TcpListener;

        // Build a 1.0-second 16-bit / 48 kHz stereo WAV (48,000 frames).
        let sample_rate = 48_000u32;
        let frames = 48_000usize;
        let channels = 2u16;
        let bits = 16u16;
        let block_align = channels * (bits / 8);
        let byte_rate = sample_rate * (block_align as u32);
        let data_bytes = (frames as u32) * (block_align as u32);
        let riff_size = 36 + data_bytes;
        let mut wav = Vec::with_capacity(44 + data_bytes as usize);
        wav.extend_from_slice(b"RIFF");
        wav.extend_from_slice(&riff_size.to_le_bytes());
        wav.extend_from_slice(b"WAVE");
        wav.extend_from_slice(b"fmt ");
        wav.extend_from_slice(&16u32.to_le_bytes());
        wav.extend_from_slice(&1u16.to_le_bytes());
        wav.extend_from_slice(&channels.to_le_bytes());
        wav.extend_from_slice(&sample_rate.to_le_bytes());
        wav.extend_from_slice(&byte_rate.to_le_bytes());
        wav.extend_from_slice(&block_align.to_le_bytes());
        wav.extend_from_slice(&bits.to_le_bytes());
        wav.extend_from_slice(b"data");
        wav.extend_from_slice(&data_bytes.to_le_bytes());
        wav.resize(44 + data_bytes as usize, 0);

        let data = Arc::new(wav);
        let data_srv = Arc::clone(&data);
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let done = Arc::new(AtomicBool::new(false));
        let done_srv = Arc::clone(&done);

        let srv = thread::spawn(move || {
            listener.set_nonblocking(true).unwrap();
            let t0 = Instant::now();
            while !done_srv.load(Ordering::SeqCst) && t0.elapsed() < Duration::from_secs(5) {
                match listener.accept() {
                    Ok((mut sock, _)) => {
                        let _ = sock.set_nonblocking(false);
                        let mut reader = BufReader::new(sock.try_clone().unwrap());
                        let mut req = String::new();
                        if reader.read_line(&mut req).unwrap_or(0) == 0 {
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
                        if let Some(r) =
                            range_hdr.and_then(|s| s.strip_prefix("bytes=").map(String::from))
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
                    Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                        thread::sleep(Duration::from_millis(5));
                    }
                    Err(_) => break,
                }
            }
        });

        let src = StreamSource::DirectUrl {
            url: format!("http://{addr}/tone.wav"),
            mime: "audio/wav".into(),
            codec: "pcm".into(),
        };
        let cfg = OutputConfig {
            kind: OutputKind::Null,
            ..Default::default()
        };
        let mut first_elapsed = None;
        let summary = play_http_source_at(
            &src,
            0.5,
            1.0,
            &cfg,
            PlaybackControl::new(),
            |_fmt, elapsed, _| {
                if first_elapsed.is_none() {
                    first_elapsed = Some(elapsed);
                }
            },
        )
        .unwrap();
        done.store(true, Ordering::SeqCst);
        let _ = srv.join();

        assert!(
            (first_elapsed.unwrap() - 0.5).abs() < 0.05,
            "seek progress must start near 0.5s, got {first_elapsed:?}"
        );
        assert!(
            summary.frames_played >= 20_000 && summary.frames_played <= 28_000,
            "seeking to 0.5s of a 48000-frame WAV should play ~24000 frames, played {}",
            summary.frames_played
        );
    }
}
