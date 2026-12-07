// SPDX-License-Identifier: MIT
use std::io::Write;
use std::os::unix::net::UnixDatagram;
use std::path::PathBuf;
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::{Condvar, Mutex};
use std::time::{Duration, Instant};

use alsa::pcm::{Access, Format, HwParams, PCM};
use alsa::{Direction, ValueOr};

use crate::dacwake;
use crate::error::{Result, StreamError};
use crate::handoff::{self, RealEnv};
use crate::mpd::Mpd;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OutputKind {
    /// Follow MPD's live output: `dsp` enabled -> through capstan-dsp, otherwise straight to the DAC (bit-perfect).
    Auto,
    Alsa,
    CapstanDsp,
    Stdout,
    Null,
}

impl OutputKind {
    pub fn as_str(&self) -> &'static str {
        match self {
            OutputKind::Auto => "auto",
            OutputKind::Alsa => "alsa",
            OutputKind::CapstanDsp => "dsp",
            OutputKind::Stdout => "stdout",
            OutputKind::Null => "null",
        }
    }
}

#[derive(Debug, Clone)]
pub struct OutputConfig {
    pub kind: OutputKind,
    pub device: String,
    pub dsp_bin: String,
    /// MPD to hand the DAC over with (TCP fallback; unix sockets are tried first, see `mpd::targets`).
    pub mpd_addr: String,
    /// capstan-stream's own DSEE setting (`settings.json` `dsee`, `{"cmd":"set_settings"}`): DSEE for 44.1/48 kHz
    /// stereo PCM streams only; everything else stays bit-perfect. The local playback's DSEE switch does not apply.
    pub dsee: bool,
    /// The bitrate of a lossy stream, from the service's quality (TIDAL HIGH/LOW, Qobuz MP3 320); None if unknown.
    pub kbps_hint: Option<u32>,
}

impl Default for OutputConfig {
    fn default() -> Self {
        Self {
            kind: OutputKind::Alsa,
            device: "hw:imxaudiocxd3778,0".to_string(),
            dsp_bin: "/usr/bin/capstan-dsp".to_string(),
            mpd_addr: "127.0.0.1:6600".to_string(),
            dsee: false,
            kbps_hint: None,
        }
    }
}

/// What the stream is, as the decoder sees it: the facts the DSEE rule and capstan-dsp's source stage need.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SourceInfo {
    pub rate: u32,
    /// The source's sample format in bits; 0 for lossy codecs (decoded to float, like MPD reports them).
    pub bits: u32,
    /// The source's own channel count (the output is always stereo).
    pub channels: u32,
    /// The codec as a file extension, the way capstan-dsp's plugins expect it: flac, alac, wav, m4a, mp3, ogg, opus.
    pub suffix: &'static str,
    pub kbps: Option<u32>,
}

impl SourceInfo {
    /// From the decoder's codec name (`decoder::codec_display_name`) and format.
    pub fn new(codec: &str, rate: u32, bits: u32, channels: u32, kbps: Option<u32>) -> Self {
        let (suffix, lossless) = match codec {
            "FLAC" => ("flac", true),
            "ALAC" => ("alac", true),
            "PCM" => ("wav", true),
            "AAC" => ("m4a", false),
            "MP3" => ("mp3", false),
            "Vorbis" => ("ogg", false),
            "Opus" => ("opus", false),
            _ => ("", false),
        };
        Self {
            rate,
            bits: if lossless { bits } else { 0 },
            channels,
            suffix,
            kbps: if lossless { None } else { kbps },
        }
    }

    /// The DSEE rule (the same as the player's own): 44.1 or 48 kHz stereo PCM, any bit depth or codec. Hi-res,
    /// 32 kHz and below, mono or multichannel are never touched (streams carry no DSD).
    pub fn dsee_eligible(&self) -> bool {
        matches!(self.rate, 44100 | 48000) && self.channels == 2
    }

    /// capstan-dsp's description of this track (`CAPSTAN_DSP_TRACK`, MPD's `audio` form).
    pub fn dsp_track(&self) -> String {
        let bits = if self.bits == 0 {
            "f".to_string()
        } else {
            self.bits.to_string()
        };
        format!("{}:{}:{}", self.rate, bits, self.channels)
    }
}

/// The output for one track: which sink, and whether DSEE is asked for on it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Route {
    pub kind: OutputKind,
    pub dsee: bool,
}

/// `base` is the output before DSEE (`--output`, or MPD's live output for `auto`). DSEE moves a bit-perfect `auto`
/// stream to capstan-dsp only when the setting is on and the source qualifies; a stream already going through
/// capstan-dsp (an effect is on) gets DSEE by the same rule. An explicit `--output alsa` always stays bit-perfect.
pub fn route_for(
    requested: OutputKind,
    base: OutputKind,
    dsee_setting: bool,
    src: &SourceInfo,
) -> Route {
    let dsee = dsee_setting && src.dsee_eligible();
    match base {
        OutputKind::Alsa if requested == OutputKind::Auto && dsee => Route {
            kind: OutputKind::CapstanDsp,
            dsee: true,
        },
        OutputKind::CapstanDsp => Route {
            kind: OutputKind::CapstanDsp,
            dsee,
        },
        k => Route {
            kind: k,
            dsee: false,
        },
    }
}

/// Sink accepting interleaved stereo signed 32-bit PCM (`S32_LE`, left-aligned native precision).
pub trait AudioSink: Send {
    fn write_interleaved_s32(&mut self, samples: &[i32]) -> Result<()>;
    fn drain(&mut self) -> Result<()>;
    fn drop_immediate(&mut self) -> Result<()>;
    /// Paused: stop sound now. Returns `true` if the sink still holds the audio device open
    /// for the pause grace (e.g. `AlsaSink`), or `false` if the sink released the device
    /// immediately (e.g. `CapstanDspSink`), in which case the caller must drop the sink,
    /// mark `device_held = false`, and re-run full handoff + open on resume.
    fn pause_hold(&mut self) -> bool {
        true
    }
}

/// One owner of the DAC at a time inside this process (track changes: the old job closes before the new opens).
static DAC_BUSY: Mutex<bool> = Mutex::new(false);
static DAC_FREED: Condvar = Condvar::new();

/// Held for as long as a sink of this process has the DAC open.
pub struct DacToken(());

impl DacToken {
    pub fn acquire(timeout: Duration) -> Result<DacToken> {
        let g = DAC_BUSY.lock().unwrap_or_else(|e| e.into_inner());
        let (mut g, t) = DAC_FREED
            .wait_timeout_while(g, timeout, |busy| *busy)
            .unwrap_or_else(|e| e.into_inner());
        if t.timed_out() && *g {
            return Err(StreamError::Busy(
                "the previous track still has the DAC open".into(),
            ));
        }
        *g = true;
        Ok(DacToken(()))
    }
}

impl Drop for DacToken {
    fn drop(&mut self) {
        let mut g = DAC_BUSY.lock().unwrap_or_else(|e| e.into_inner());
        *g = false;
        DAC_FREED.notify_all();
    }
}

/// Decide the real output for `Auto` from MPD's enabled outputs. Never changes MPD.
pub fn resolve_kind(cfg: &OutputConfig) -> Result<OutputKind> {
    if cfg.kind != OutputKind::Auto {
        return Ok(cfg.kind);
    }
    let outs = Mpd::connect(&cfg.mpd_addr)
        .and_then(|mut m| m.enabled_outputs())
        .unwrap_or_default();
    kind_for_outputs(&outs)
}

pub fn kind_for_outputs(outs: &[String]) -> Result<OutputKind> {
    let has = |n: &str| outs.iter().any(|o| o == n);
    if has("bluetooth") && !has("bitperfect") {
        Err(StreamError::Output(
            "MPD is playing to Bluetooth; capstan-stream only plays to the wired DAC for now"
                .into(),
        ))
    } else if has("dsp") {
        Ok(OutputKind::CapstanDsp)
    } else {
        Ok(OutputKind::Alsa)
    }
}

/// Open the output for one track. Returns the sink and whether DSEE was asked for on it.
pub fn open_sink(cfg: &OutputConfig, src: &SourceInfo) -> Result<(Box<dyn AudioSink>, bool)> {
    let route = route_for(cfg.kind, resolve_kind(cfg)?, cfg.dsee, src);
    Ok((open_route(cfg, route, src)?, route.dsee))
}

fn open_route(cfg: &OutputConfig, route: Route, src: &SourceInfo) -> Result<Box<dyn AudioSink>> {
    let (kind, sample_rate, channels) = (route.kind, src.rate, 2);
    match kind {
        OutputKind::Alsa | OutputKind::CapstanDsp => {
            let token = DacToken::acquire(Duration::from_secs(5))?;
            open_dac_ordered(
                || {
                    handoff::release_mpd(
                        &mut RealEnv {
                            mpd_addr: &cfg.mpd_addr,
                            device: &cfg.device,
                        },
                        &cfg.device,
                    )
                    .map(|_| ())
                },
                || {
                    dacwake::wake_before_open(&cfg.device);
                },
                || -> Result<Box<dyn AudioSink>> {
                    let sink: Box<dyn AudioSink> = if kind == OutputKind::Alsa {
                        Box::new(AlsaSink::open(&cfg.device, sample_rate, channels, token)?)
                    } else {
                        Box::new(CapstanDspSink::open(
                            &cfg.dsp_bin,
                            &cfg.device,
                            src,
                            route.dsee,
                            token,
                        )?)
                    };
                    Ok(Box::new(LevelsTapSink::new(
                        sink,
                        sample_rate,
                        default_levels_tap_path(),
                    )))
                },
            )
        }
        OutputKind::Stdout => Ok(Box::new(StdoutSink)),
        OutputKind::Null | OutputKind::Auto => Ok(Box::new(NullSink::default())),
    }
}

/// The DAC order, in one place: MPD lets go, then capstan-audio wakes the DAC (best-effort, bounded: it never
/// fails the open), then the output is opened (ALSA directly, or capstan-dsp which opens it itself).
pub fn open_dac_ordered<T>(
    release: impl FnOnce() -> Result<()>,
    wake: impl FnOnce(),
    open: impl FnOnce() -> Result<T>,
) -> Result<T> {
    release()?;
    wake();
    open()
}

#[allow(clippy::enum_variant_names)]
enum AlsaWireFormat {
    S32Le,
    S24_3Le,
    S16Le,
}

pub struct AlsaSink {
    pcm: PCM,
    wire: AlsaWireFormat,
    channels: usize,
    scratch: Vec<u8>,
    _token: DacToken,
}

const EAGAIN: i32 = 11;

impl AlsaSink {
    pub fn open(device: &str, sample_rate: u32, channels: u32, token: DacToken) -> Result<Self> {
        // Non-blocking open: a blocking open of a busy hw PCM would wait until the other owner lets go.
        let pcm = handoff::open_retrying_busy(Duration::from_millis(1500), || {
            PCM::new(device, Direction::Playback, true).map_err(|e| e.errno())
        })
        .map_err(|e| match e {
            StreamError::Busy(m) => StreamError::Busy(format!("{device}: {m}")),
            StreamError::Output(m) => StreamError::Output(format!("{device}: {m}")),
            other => other,
        })?;

        let wire = {
            let hwp = HwParams::any(&pcm)
                .map_err(|e| StreamError::Output(format!("ALSA HwParams::any failed: {e}")))?;
            hwp.set_access(Access::RWInterleaved)
                .map_err(|e| StreamError::Output(format!("ALSA access failed: {e}")))?;
            hwp.set_channels(channels).map_err(|e| {
                StreamError::Output(format!("ALSA channels={channels} failed: {e}"))
            })?;
            // Disable ALSA software resampling: request exact track sample rate for bit-perfect DAC clocking.
            let _ = hwp.set_rate_resample(false);
            // Exact rate or nothing: bit-perfect means the DAC runs at the track's own rate.
            hwp.set_rate(sample_rate, ValueOr::Nearest)
                .map_err(|e| StreamError::Output(format!("ALSA rate={sample_rate} failed: {e}")))?;
            match hwp.get_rate() {
                Ok(r) if r == sample_rate => {}
                Ok(r) => {
                    return Err(StreamError::Output(format!(
                        "the DAC offers {r} Hz instead of {sample_rate} Hz; not resampling"
                    )));
                }
                Err(e) => return Err(StreamError::Output(format!("ALSA get_rate failed: {e}"))),
            }

            let wire = if hwp.set_format(Format::s32()).is_ok() {
                AlsaWireFormat::S32Le
            } else if hwp.set_format(Format::S243LE).is_ok() {
                AlsaWireFormat::S24_3Le
            } else if hwp.set_format(Format::s16()).is_ok() {
                AlsaWireFormat::S16Le
            } else {
                return Err(StreamError::Output(
                    "ALSA device supports none of S32_LE / S24_3LE / S16_LE".into(),
                ));
            };

            // ~1000 ms buffer / ~250 ms period: 4x fewer DMA wakeups during screen-off streaming
            // (stop/skip calls pcm.drop() immediately so responsiveness is unaffected).
            let _ = hwp.set_buffer_time_near(1_000_000, ValueOr::Nearest);
            let _ = hwp.set_period_time_near(250_000, ValueOr::Nearest);
            pcm.hw_params(&hwp)
                .map_err(|e| StreamError::Output(format!("ALSA hw_params failed: {e}")))?;
            wire
        };

        pcm.prepare()
            .map_err(|e| StreamError::Output(format!("ALSA prepare failed: {e}")))?;

        Ok(Self {
            pcm,
            wire,
            channels: channels as usize,
            scratch: Vec::new(),
            _token: token,
        })
    }

    /// Non-blocking PCM: EAGAIN means the buffer is full; wait for room instead of spinning or "recovering".
    fn wait_room(&self) -> Result<()> {
        self.pcm
            .wait(Some(1000))
            .map(|_| ())
            .map_err(|e| StreamError::Output(format!("ALSA wait failed: {e}")))
    }

    fn write_frames_i32(&mut self, samples: &[i32]) -> Result<()> {
        let mut offset = 0;
        let frames_per_sample = self.channels.max(1);
        while offset < samples.len() {
            let io = self
                .pcm
                .io_i32()
                .map_err(|e| StreamError::Output(format!("ALSA io_i32 failed: {e}")))?;
            match io.writei(&samples[offset..]) {
                Ok(frames) => offset += frames * frames_per_sample,
                Err(e) if e.errno() == EAGAIN => self.wait_room()?,
                Err(e) => {
                    self.pcm.try_recover(e, true).map_err(|re| {
                        StreamError::Output(format!("ALSA writei recover failed: {re}"))
                    })?;
                }
            }
        }
        Ok(())
    }

    fn write_frames_bytes(&mut self, bytes: &[u8], frame_bytes: usize) -> Result<()> {
        let mut offset = 0;
        while offset < bytes.len() {
            let io = self.pcm.io_bytes();
            match io.writei(&bytes[offset..]) {
                Ok(frames) => offset += frames * frame_bytes,
                Err(e) if e.errno() == EAGAIN => self.wait_room()?,
                Err(e) => {
                    self.pcm.try_recover(e, true).map_err(|re| {
                        StreamError::Output(format!("ALSA writei recover failed: {re}"))
                    })?;
                }
            }
        }
        Ok(())
    }
}

impl AudioSink for AlsaSink {
    fn write_interleaved_s32(&mut self, samples: &[i32]) -> Result<()> {
        match self.wire {
            AlsaWireFormat::S32Le => self.write_frames_i32(samples),
            AlsaWireFormat::S24_3Le => {
                self.scratch.clear();
                self.scratch.reserve(samples.len() * 3);
                for &s in samples {
                    let b = s.to_le_bytes();
                    self.scratch.extend_from_slice(&b[1..4]);
                }
                let buf = std::mem::take(&mut self.scratch);
                let res = self.write_frames_bytes(&buf, 3 * self.channels);
                self.scratch = buf;
                res
            }
            AlsaWireFormat::S16Le => {
                self.scratch.clear();
                self.scratch.reserve(samples.len() * 2);
                for &s in samples {
                    let v = (s >> 16) as i16;
                    self.scratch.extend_from_slice(&v.to_le_bytes());
                }
                let buf = std::mem::take(&mut self.scratch);
                let res = self.write_frames_bytes(&buf, 2 * self.channels);
                self.scratch = buf;
                res
            }
        }
    }

    fn drain(&mut self) -> Result<()> {
        // drain() returns EAGAIN on a non-blocking PCM; play out what is queued, then stop.
        loop {
            match self.pcm.drain() {
                Err(e) if e.errno() == EAGAIN => {
                    if self.pcm.state() != alsa::pcm::State::Draining
                        && self.pcm.state() != alsa::pcm::State::Running
                    {
                        break;
                    }
                    let _ = self.pcm.wait(Some(200));
                }
                _ => break,
            }
        }
        Ok(())
    }

    fn drop_immediate(&mut self) -> Result<()> {
        let _ = self.pcm.drop();
        Ok(())
    }

    fn pause_hold(&mut self) -> bool {
        // Stop the DMA at once (no underrun spin); the device stays ours until the pause grace ends.
        let _ = self.pcm.drop();
        let _ = self.pcm.prepare();
        true
    }
}

/// Pipes interleaved stereo `S32_LE` into `/usr/bin/capstan-dsp` at the exact native sample rate.
/// When no DSP effects are enabled, `capstan-dsp` passes S32_LE bit-for-bit untouched to ALSA;
/// when EQ/PEQ/Crossfeed/Vinyl/Phase are enabled, they apply automatically. capstan-dsp is told what this track is
/// (`CAPSTAN_DSP_TRACK*`, so MPD's own paused song decides nothing) and gets capstan-stream's DSEE setting
/// (`CAPSTAN_DSP_SET=dsee=on|off`, over the local chain config's).
pub struct CapstanDspSink {
    child: Option<Child>,
    stdin: Option<ChildStdin>,
    bytes: Vec<u8>,
    _token: Option<DacToken>,
}

impl CapstanDspSink {
    fn spawn_child(
        dsp_bin: &str,
        device: &str,
        src: &SourceInfo,
        dsee: bool,
    ) -> Result<(Child, Option<ChildStdin>)> {
        let sample_rate = src.rate;
        let mut cmd = Command::new(dsp_bin);
        for (k, v) in dsp_env(src, dsee) {
            cmd.env(k, v);
        }
        cmd.arg("--rate")
            .arg(sample_rate.to_string())
            .arg("--format")
            .arg("32")
            .arg("--device")
            .arg(device)
            .env("CAPSTAN_PIPE_RATE", sample_rate.to_string())
            .env("CAPSTAN_PIPE_FORMAT", "32")
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::inherit());
        let mut child = cmd
            .spawn()
            .map_err(|e| StreamError::Output(format!("failed to spawn {dsp_bin}: {e}")))?;
        let stdin = child.stdin.take();
        Ok((child, stdin))
    }

    pub fn open(
        dsp_bin: &str,
        device: &str,
        src: &SourceInfo,
        dsee: bool,
        token: DacToken,
    ) -> Result<Self> {
        let (child, stdin) = Self::spawn_child(dsp_bin, device, src, dsee)?;
        Ok(Self {
            child: Some(child),
            stdin,
            bytes: Vec::new(),
            _token: Some(token),
        })
    }

    /// True while `capstan-dsp` is running and this sink holds the process `DacToken`.
    pub fn is_device_held(&self) -> bool {
        self.child.is_some() && self._token.is_some()
    }

    fn stop_child(&mut self) {
        self.stdin.take();
        if let Some(mut c) = self.child.take() {
            if matches!(c.try_wait(), Ok(None)) {
                let _ = c.kill();
            }
            let _ = c.wait();
        }
    }
}

/// The environment capstan-stream gives capstan-dsp besides the pipe format.
pub fn dsp_env(src: &SourceInfo, dsee: bool) -> Vec<(&'static str, String)> {
    vec![
        ("CAPSTAN_DSP_TRACK", src.dsp_track()),
        ("CAPSTAN_DSP_TRACK_SUFFIX", src.suffix.to_string()),
        (
            "CAPSTAN_DSP_TRACK_KBPS",
            src.kbps.map(|k| k.to_string()).unwrap_or_default(),
        ),
        (
            "CAPSTAN_DSP_SET",
            format!("dsee={}", if dsee { "on" } else { "off" }),
        ),
    ]
}

impl Drop for CapstanDspSink {
    fn drop(&mut self) {
        // The DAC is free only once capstan-dsp has exited.
        self.stop_child();
        self._token = None;
    }
}

impl AudioSink for CapstanDspSink {
    fn write_interleaved_s32(&mut self, samples: &[i32]) -> Result<()> {
        if self.child.is_none() || self._token.is_none() {
            return Err(StreamError::Output(
                "capstan-dsp sink was released on pause; reopen sink to resume".into(),
            ));
        }
        self.bytes.clear();
        self.bytes.reserve(samples.len() * 4);
        for &s in samples {
            self.bytes.extend_from_slice(&s.to_le_bytes());
        }
        if let Some(ref mut w) = self.stdin {
            w.write_all(&self.bytes)
                .map_err(|e| StreamError::Output(format!("capstan-dsp pipe write failed: {e}")))?;
        }
        Ok(())
    }

    fn drain(&mut self) -> Result<()> {
        if let Some(mut w) = self.stdin.take() {
            let _ = w.flush();
        }
        if let Some(mut c) = self.child.take() {
            let _ = c.wait();
        }
        self._token = None;
        Ok(())
    }

    fn drop_immediate(&mut self) -> Result<()> {
        self.stop_child();
        self._token = None;
        Ok(())
    }

    fn pause_hold(&mut self) -> bool {
        // Stopping capstan-dsp closes the ALSA fd immediately, so we no longer hold the DAC.
        // Release the DacToken and return false so the decoder clears device_held and runs a
        // full handoff::release_mpd() + open_sink() respawn on resume.
        self.stop_child();
        self._token = None;
        false
    }
}

pub struct StdoutSink;

impl AudioSink for StdoutSink {
    fn write_interleaved_s32(&mut self, samples: &[i32]) -> Result<()> {
        let mut out = std::io::stdout().lock();
        let mut bytes = Vec::with_capacity(samples.len() * 4);
        for &s in samples {
            bytes.extend_from_slice(&s.to_le_bytes());
        }
        out.write_all(&bytes)?;
        Ok(())
    }

    fn drain(&mut self) -> Result<()> {
        let _ = std::io::stdout().flush();
        Ok(())
    }

    fn drop_immediate(&mut self) -> Result<()> {
        Ok(())
    }
}

#[derive(Default)]
pub struct NullSink {
    pub frames_written: u64,
}

impl AudioSink for NullSink {
    fn write_interleaved_s32(&mut self, samples: &[i32]) -> Result<()> {
        self.frames_written += (samples.len() / 2) as u64;
        Ok(())
    }

    fn drain(&mut self) -> Result<()> {
        Ok(())
    }

    fn drop_immediate(&mut self) -> Result<()> {
        Ok(())
    }
}

const LEVELS_TAP_RATE: f64 = 44_100.0;
const LEVELS_TAP_CHUNK: usize = 4096;

/// Path to `capstan-levels`'s optional PCM tap datagram socket (`$XDG_RUNTIME_DIR/capstan-levels.tap`).
pub fn default_levels_tap_path() -> PathBuf {
    let base = std::env::var("XDG_RUNTIME_DIR")
        .ok()
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "/run/user/1000".into());
    PathBuf::from(base).join("capstan-levels.tap")
}

/// Default hold file written by `capstan-sys` while the panel is off (`capstan_dsp.LEVELS_HOLD`).
const DEFAULT_LEVELS_HOLD_PATH: &str = "/run/capstan/levels.hold";

fn default_levels_hold_path() -> PathBuf {
    std::env::var("CAPSTAN_LEVELS_HOLD")
        .ok()
        .filter(|s| !s.trim().is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(DEFAULT_LEVELS_HOLD_PATH))
}

/// Non-blocking PCM side-tap feeding `capstan-levels` (`44.1 kHz s16le` stereo, 4 KiB datagrams).
/// Never blocks or fails audio playback; when `capstan-levels.tap` is absent or `/run/capstan/levels.hold`
/// is present (screen off), probes at most twice per second with zero per-write overhead.
pub struct LevelsTapSink {
    inner: Box<dyn AudioSink>,
    tap_path: PathBuf,
    hold_path: PathBuf,
    sock: Option<UnixDatagram>,
    src_rate: u32,
    phase: f64,
    buf: Vec<u8>,
    tap_active: bool,
    next_probe: Instant,
}

impl LevelsTapSink {
    pub fn new(inner: Box<dyn AudioSink>, src_rate: u32, tap_path: PathBuf) -> Self {
        Self::with_hold_path(inner, src_rate, tap_path, default_levels_hold_path())
    }

    pub fn with_hold_path(
        inner: Box<dyn AudioSink>,
        src_rate: u32,
        tap_path: PathBuf,
        hold_path: PathBuf,
    ) -> Self {
        let sock = UnixDatagram::unbound()
            .ok()
            .and_then(|s| s.set_nonblocking(true).ok().map(|()| s));
        let tap_active = sock.is_some() && !hold_path.exists() && tap_path.exists();
        Self {
            inner,
            tap_path,
            hold_path,
            sock,
            src_rate: src_rate.max(8_000),
            phase: 0.0,
            buf: Vec::with_capacity(LEVELS_TAP_CHUNK),
            tap_active,
            next_probe: Instant::now() + Duration::from_millis(500),
        }
    }

    fn tap_samples(&mut self, samples: &[i32]) {
        let Some(ref sock) = self.sock else {
            return;
        };
        let now = Instant::now();
        if !self.tap_active {
            if now < self.next_probe {
                return;
            }
            self.next_probe = now + Duration::from_millis(500);
            if self.hold_path.exists() || !self.tap_path.exists() {
                return;
            }
            self.tap_active = true;
            self.buf.clear();
            self.phase = 0.0;
        } else if now >= self.next_probe {
            self.next_probe = now + Duration::from_millis(500);
            if self.hold_path.exists() {
                self.tap_active = false;
                self.buf.clear();
                return;
            }
        }

        let frames = samples.len() / 2;
        if frames == 0 {
            return;
        }
        let step = (self.src_rate as f64) / LEVELS_TAP_RATE;
        let mut pos = self.phase;
        while (pos as usize) < frames {
            let idx = (pos as usize) * 2;
            let l = (samples[idx] >> 16) as i16;
            let r = (samples[idx + 1] >> 16) as i16;
            self.buf.extend_from_slice(&l.to_le_bytes());
            self.buf.extend_from_slice(&r.to_le_bytes());
            if self.buf.len() >= LEVELS_TAP_CHUNK {
                match sock.send_to(&self.buf[..LEVELS_TAP_CHUNK], &self.tap_path) {
                    Ok(_) => {}
                    Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {}
                    Err(_) => {
                        self.tap_active = false;
                        self.next_probe = Instant::now() + Duration::from_millis(500);
                        self.buf.clear();
                        return;
                    }
                }
                self.buf.clear();
            }
            pos += step;
        }
        self.phase = pos - (frames as f64);
    }
}

impl AudioSink for LevelsTapSink {
    fn write_interleaved_s32(&mut self, samples: &[i32]) -> Result<()> {
        self.inner.write_interleaved_s32(samples)?;
        self.tap_samples(samples);
        Ok(())
    }

    fn drain(&mut self) -> Result<()> {
        self.buf.clear();
        self.inner.drain()
    }

    fn drop_immediate(&mut self) -> Result<()> {
        self.buf.clear();
        self.inner.drop_immediate()
    }

    fn pause_hold(&mut self) -> bool {
        self.buf.clear();
        self.inner.pause_hold()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn auto_follows_mpd_outputs() {
        let v = |xs: &[&str]| xs.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        assert_eq!(
            kind_for_outputs(&v(&["bitperfect"])).unwrap(),
            OutputKind::Alsa
        );
        assert_eq!(
            kind_for_outputs(&v(&["dsp"])).unwrap(),
            OutputKind::CapstanDsp
        );
        assert_eq!(kind_for_outputs(&v(&[])).unwrap(), OutputKind::Alsa);
        assert_eq!(
            kind_for_outputs(&v(&["lowpower"])).unwrap(),
            OutputKind::Alsa
        );
        assert!(kind_for_outputs(&v(&["bluetooth"])).is_err());
    }

    fn src(codec: &str, rate: u32, bits: u32, ch: u32) -> SourceInfo {
        SourceInfo::new(codec, rate, bits, ch, Some(320))
    }

    #[test]
    fn dsee_rule_is_44_1_and_48_khz_stereo_only() {
        for (codec, rate, bits) in [
            ("FLAC", 44100, 16),
            ("FLAC", 48000, 24),
            ("AAC", 44100, 16),
            ("MP3", 44100, 16),
            ("ALAC", 44100, 16),
            ("Opus", 48000, 16),
            ("Vorbis", 44100, 16),
        ] {
            assert!(src(codec, rate, bits, 2).dsee_eligible(), "{codec} {rate}");
        }
        for (codec, rate) in [
            ("FLAC", 88200),
            ("FLAC", 96000),
            ("FLAC", 176400),
            ("FLAC", 192000),
            ("FLAC", 352800),
            ("MP3", 32000),
            ("AAC", 22050),
        ] {
            assert!(!src(codec, rate, 24, 2).dsee_eligible(), "{codec} {rate}");
        }
        assert!(!src("FLAC", 44100, 16, 1).dsee_eligible(), "mono");
        assert!(!src("FLAC", 48000, 24, 6).dsee_eligible(), "multichannel");
    }

    #[test]
    fn auto_routes_dsee_only_for_eligible_sources() {
        use OutputKind::*;
        let cd = src("FLAC", 44100, 16, 2);
        let hires = src("FLAC", 96000, 24, 2);
        let r = |req, base, on, s: &SourceInfo| route_for(req, base, on, s);
        // setting off: exactly as before (bit-perfect unless an effect is on), and never DSEE
        assert_eq!(
            r(Auto, Alsa, false, &cd),
            Route {
                kind: Alsa,
                dsee: false
            }
        );
        assert_eq!(
            r(Auto, CapstanDsp, false, &cd),
            Route {
                kind: CapstanDsp,
                dsee: false
            }
        );
        // setting on: a CD-rate stream goes through capstan-dsp with DSEE; hi-res stays bit-perfect
        assert_eq!(
            r(Auto, Alsa, true, &cd),
            Route {
                kind: CapstanDsp,
                dsee: true
            }
        );
        assert_eq!(
            r(Auto, Alsa, true, &hires),
            Route {
                kind: Alsa,
                dsee: false
            }
        );
        assert_eq!(
            r(Auto, Alsa, true, &src("FLAC", 44100, 16, 1)),
            Route {
                kind: Alsa,
                dsee: false
            }
        );
        // an effect is on (MPD on dsp): DSEE follows the same rule
        assert_eq!(
            r(Auto, CapstanDsp, true, &cd),
            Route {
                kind: CapstanDsp,
                dsee: true
            }
        );
        assert_eq!(
            r(Auto, CapstanDsp, true, &hires),
            Route {
                kind: CapstanDsp,
                dsee: false
            }
        );
        // explicit outputs
        assert_eq!(
            r(Alsa, Alsa, true, &cd),
            Route {
                kind: Alsa,
                dsee: false
            },
            "--output alsa stays bit-perfect"
        );
        assert_eq!(
            r(CapstanDsp, CapstanDsp, true, &cd),
            Route {
                kind: CapstanDsp,
                dsee: true
            }
        );
        assert_eq!(
            r(Null, Null, true, &cd),
            Route {
                kind: Null,
                dsee: false
            }
        );
        assert_eq!(
            r(Stdout, Stdout, true, &cd),
            Route {
                kind: Stdout,
                dsee: false
            }
        );
    }

    #[test]
    fn capstan_dsp_is_told_the_track_and_the_setting() {
        let env = |s: &SourceInfo, d| {
            dsp_env(s, d)
                .into_iter()
                .collect::<std::collections::BTreeMap<_, _>>()
        };
        let e = env(&SourceInfo::new("FLAC", 44100, 16, 2, Some(320)), true);
        assert_eq!(e["CAPSTAN_DSP_TRACK"], "44100:16:2");
        assert_eq!(e["CAPSTAN_DSP_TRACK_SUFFIX"], "flac");
        assert_eq!(e["CAPSTAN_DSP_TRACK_KBPS"], "", "lossless: no bitrate");
        assert_eq!(e["CAPSTAN_DSP_SET"], "dsee=on");
        let e = env(&SourceInfo::new("AAC", 48000, 16, 2, Some(320)), false);
        assert_eq!(
            e["CAPSTAN_DSP_TRACK"], "48000:f:2",
            "lossy is float, like MPD reports it"
        );
        assert_eq!(e["CAPSTAN_DSP_TRACK_SUFFIX"], "m4a");
        assert_eq!(e["CAPSTAN_DSP_TRACK_KBPS"], "320");
        assert_eq!(e["CAPSTAN_DSP_SET"], "dsee=off");
        let e = env(&SourceInfo::new("MP3", 44100, 0, 2, None), true);
        assert_eq!(
            (
                e["CAPSTAN_DSP_TRACK_SUFFIX"].as_str(),
                e["CAPSTAN_DSP_TRACK_KBPS"].as_str()
            ),
            ("mp3", "")
        );
    }

    #[test]
    fn dac_is_woken_after_mpd_release_and_before_open() {
        use std::cell::RefCell;
        let log = RefCell::new(Vec::new());
        let v = open_dac_ordered(
            || {
                log.borrow_mut().push("release");
                Ok(())
            },
            || log.borrow_mut().push("wake"),
            || {
                log.borrow_mut().push("open");
                Ok(7)
            },
        )
        .unwrap();
        assert_eq!(v, 7);
        assert_eq!(*log.borrow(), vec!["release", "wake", "open"]);
    }

    #[test]
    fn busy_dac_is_neither_woken_nor_opened() {
        use std::cell::RefCell;
        let log = RefCell::new(Vec::new());
        let r: Result<()> = open_dac_ordered(
            || Err(StreamError::Busy("held".into())),
            || log.borrow_mut().push("wake"),
            || {
                log.borrow_mut().push("open");
                Ok(())
            },
        );
        assert!(matches!(r, Err(StreamError::Busy(_))));
        assert!(log.borrow().is_empty());
    }

    #[test]
    fn missing_daemon_still_opens() {
        // Real wake against a socket that does not exist: logged, never an error, and quick.
        let t0 = std::time::Instant::now();
        let out = crate::dacwake::request_wake(
            std::path::Path::new("/nonexistent/audio.sock"),
            "t",
            crate::dacwake::WAKE_TIMEOUT,
        );
        let v = open_dac_ordered(|| Ok(()), || assert!(!out.settle()), || Ok("opened")).unwrap();
        assert_eq!(v, "opened");
        assert!(t0.elapsed() < Duration::from_millis(200));
    }

    static DAC_TEST_LOCK: Mutex<()> = Mutex::new(());

    #[test]
    fn dac_token_is_exclusive() {
        let _guard = DAC_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let a = DacToken::acquire(Duration::from_millis(10)).unwrap();
        assert!(matches!(
            DacToken::acquire(Duration::from_millis(30)),
            Err(StreamError::Busy(_))
        ));
        let h = std::thread::spawn(|| DacToken::acquire(Duration::from_secs(2)).map(|_| ()));
        std::thread::sleep(Duration::from_millis(50));
        drop(a);
        assert!(h.join().unwrap().is_ok());
    }

    #[test]
    fn capstan_dsp_pause_hold_releases_device_and_token() {
        let _guard = DAC_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let n = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let script = std::env::temp_dir().join(format!(
            "capstan-mock-dsp-pause-{}-{n}.sh",
            std::process::id()
        ));
        std::fs::write(&script, "#!/bin/sh\ncat >/dev/null\n").unwrap();
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();

        let token = DacToken::acquire(Duration::from_millis(50)).unwrap();
        let mut sink = CapstanDspSink::open(
            script.to_str().unwrap(),
            "hw:0,0",
            &src("FLAC", 44100, 16, 2),
            false,
            token,
        )
        .unwrap();

        assert!(sink.is_device_held());
        assert!(matches!(
            DacToken::acquire(Duration::from_millis(10)),
            Err(StreamError::Busy(_))
        ));

        // pause_hold() kills capstan-dsp, releases DacToken, and returns false so the decoder clears device_held
        // and runs a full handoff::release_mpd() + open_sink() on resume.
        let still_held = sink.pause_hold();
        assert!(
            !still_held,
            "CapstanDspSink::pause_hold must report device no longer held"
        );
        assert!(
            !sink.is_device_held(),
            "CapstanDspSink must mark device not held after pause_hold"
        );
        let reacquired = DacToken::acquire(Duration::from_millis(50));
        assert!(
            reacquired.is_ok(),
            "DacToken must be free immediately after CapstanDspSink::pause_hold"
        );
        drop(reacquired);
        assert!(
            sink.write_interleaved_s32(&[0, 0]).is_err(),
            "writing after pause_hold without reopening sink must fail rather than bypassing handoff"
        );

        let _ = std::fs::remove_file(&script);
    }

    #[test]
    fn levels_tap_emits_44k1_s16le_datagrams_and_never_fails_when_closed() {
        let tap_path = std::env::temp_dir().join(format!(
            "capstan-levels-tap-test-{}.sock",
            std::process::id()
        ));
        let _ = std::fs::remove_file(&tap_path);
        let rx = UnixDatagram::bind(&tap_path).expect("bind tap sock");
        rx.set_read_timeout(Some(Duration::from_millis(200)))
            .expect("timeout");

        // 88.2 kHz stereo: 2048 input frames decimate 2:1 to 1024 stereo s16 frames = 4096 bytes.
        let mut sink = LevelsTapSink::new(Box::new(NullSink::default()), 88_200, tap_path.clone());
        let mut pcm = Vec::with_capacity(2048 * 2);
        for _ in 0..2048 {
            pcm.push(0x1234_0000i32);
            pcm.push(-0x2345_0000i32);
        }
        sink.write_interleaved_s32(&pcm).expect("write ok");

        let mut got = vec![0u8; 4096];
        let n = rx.recv(&mut got).expect("received datagram");
        assert_eq!(n, 4096);
        assert_eq!(i16::from_le_bytes([got[0], got[1]]), 0x1234i16);
        assert_eq!(i16::from_le_bytes([got[2], got[3]]), -0x2345i16);

        // Removing the receiver socket never errors out audio playback.
        drop(rx);
        let _ = std::fs::remove_file(&tap_path);
        sink.write_interleaved_s32(&pcm)
            .expect("missing tap never fails audio");
    }

    #[test]
    fn levels_tap_skips_when_hold_file_present() {
        let tap_path = std::env::temp_dir().join(format!(
            "capstan-levels-hold-tap-{}.sock",
            std::process::id()
        ));
        let hold_path = std::env::temp_dir().join(format!(
            "capstan-levels-hold-{}.hold",
            std::process::id()
        ));
        let _ = std::fs::remove_file(&tap_path);
        std::fs::write(&hold_path, "panel off\n").expect("write hold");
        let rx = UnixDatagram::bind(&tap_path).expect("bind tap sock");
        rx.set_read_timeout(Some(Duration::from_millis(80)))
            .expect("timeout");

        let mut sink = LevelsTapSink::with_hold_path(
            Box::new(NullSink::default()),
            44_100,
            tap_path.clone(),
            hold_path.clone(),
        );
        let pcm = vec![0x1000_0000i32; 1024 * 2];
        sink.write_interleaved_s32(&pcm).expect("write ok");
        let mut got = vec![0u8; 4096];
        assert!(
            rx.recv(&mut got).is_err(),
            "tap must stay silent while levels.hold is present"
        );

        let _ = std::fs::remove_file(&hold_path);
        let _ = std::fs::remove_file(&tap_path);
    }
}
