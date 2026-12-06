// SPDX-License-Identifier: MIT
use std::fs;
use std::io::{BufRead, BufReader, Read, Write};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::Duration;

use crate::account::{
    self, AccountReply, AccountView, LoginError, LoginPhase, LoginSlot, NameEntry, Names, Secret,
};
use crate::decoder::{PlaybackControl, RangeHttpMediaSource, play_http_source_at};
use crate::error::{Result, StreamError};
use crate::hold::{PlaybackHold, playback_dir};
use crate::manifest::dash_seek_target;
use crate::mpd::Mpd;
use crate::output::OutputConfig;
use crate::provider::{
    AudioQuality, PlayState, ServiceId, StreamPlan, StreamSource, StreamStatus, TrackMeta,
    open_provider,
};
use crate::qobuz::{QobuzClient, load_app_config as load_qobuz_config};
use crate::rpc::{MAX_REQ_BYTES, parse_request_line, validate_seek_position, write_json};
use crate::services::{self, Health, ServicesReply, SessionProbe, Snapshot};
use crate::settings::{self, SettingsPatch, StreamSettings};
use crate::tidal::{ApiMode, DevicePoll, TidalClient, load_app_config as load_tidal_config};

pub use crate::rpc::{
    BrowseReply, DaemonReply, DaemonRequest, QueueReply, SettingsReply, kbps_for_quality,
    wants_hold,
};

/// capstan-stream's own runtime space: `$XDG_RUNTIME_DIR/capstan-stream` (stream.json, stream.sock, cover).
/// It never writes into /run/capstan (root's), except its one entry in the generic playback.d hook.
pub fn runtime_dir() -> PathBuf {
    if let Ok(d) = std::env::var("CAPSTAN_STREAM_RUN_DIR") {
        if !d.trim().is_empty() {
            return PathBuf::from(d);
        }
    }
    if let Ok(xdg) = std::env::var("XDG_RUNTIME_DIR") {
        if !xdg.trim().is_empty() {
            return PathBuf::from(xdg).join("capstan-stream");
        }
    }
    PathBuf::from(format!(
        "/tmp/capstan-stream-{}",
        std::env::var("USER").unwrap_or_else(|_| "user".into())
    ))
}

pub fn status_path(run_dir: &Path) -> PathBuf {
    run_dir.join("stream.json")
}

pub fn socket_path(run_dir: &Path) -> PathBuf {
    run_dir.join("stream.sock")
}

pub fn cover_cache_path(run_dir: &Path) -> PathBuf {
    run_dir.join("stream-cover.jpg")
}

/// Atomically write `stream.json` (tmp + rename) so Capstan's UI inotify watchers never see partial JSON.
pub fn write_status_atomic(path: &Path, status: &StreamStatus) -> Result<()> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    let tmp = path.with_extension("json.tmp");
    // Every writer goes through here: never an account's countryCode, a URL query or a whole upstream body in
    // stream.json (public_error is idempotent, so already-trimmed text is unchanged).
    let data = match status.error.as_deref() {
        Some(e) => {
            let mut clean = status.clone();
            clean.error = Some(crate::redact::public_error(e));
            serde_json::to_string_pretty(&clean)?
        }
        None => serde_json::to_string_pretty(status)?,
    };
    fs::write(&tmp, data)?;
    fs::rename(&tmp, path)?;
    Ok(())
}

static COVER_TMP_SEQ: AtomicU64 = AtomicU64::new(1);

/// Download cover bytes over HTTP (max 4 MiB).
fn fetch_cover_bytes(url: &str) -> Result<Vec<u8>> {
    let resp = crate::http_pool::shared_agent()
        .get(url)
        .timeout(Duration::from_secs(10))
        .call()
        .map_err(|e| StreamError::Http(format!("cover fetch failed: {e}")))?;
    let mut reader = resp.into_reader().take(4 * 1024 * 1024);
    let mut bytes = Vec::new();
    reader.read_to_end(&mut bytes)?;
    if bytes.is_empty() {
        return Err(StreamError::Http("empty cover response".into()));
    }
    Ok(bytes)
}

fn write_cover_temp(bytes: &[u8], dest: &Path) -> Result<PathBuf> {
    if let Some(parent) = dest.parent() {
        fs::create_dir_all(parent)?;
    }
    let seq = COVER_TMP_SEQ.fetch_add(1, Ordering::Relaxed);
    let tmp = dest.with_extension(format!("jpg.{}.{seq}.tmp", std::process::id()));
    fs::write(&tmp, bytes)?;
    Ok(tmp)
}

fn write_cover_atomic(bytes: &[u8], dest: &Path) -> Result<()> {
    let tmp = write_cover_temp(bytes, dest)?;
    fs::rename(&tmp, dest)?;
    Ok(())
}

/// Write `bytes` to a temporary file while `DaemonState` is unlocked, then briefly lock only to
/// verify `epoch` and `expected_track_id` are still current before atomically renaming into `dest`
/// and publishing `cover_path`. Cleans up the temp file if the track changed while unlocked.
fn commit_cover_for_track_with<F>(
    shared: &Arc<Mutex<DaemonState>>,
    epoch: u64,
    expected_track_id: &str,
    dest: &Path,
    write_tmp: F,
) -> bool
where
    F: FnOnce(&Path) -> Result<PathBuf>,
{
    {
        let st = shared.lock().unwrap_or_else(|e| e.into_inner());
        if st.epoch != epoch || st.status.track_id.as_deref() != Some(expected_track_id) {
            return false;
        }
    }
    let Ok(tmp) = write_tmp(dest) else {
        return false;
    };
    let mut st = shared.lock().unwrap_or_else(|e| e.into_inner());
    if st.epoch != epoch || st.status.track_id.as_deref() != Some(expected_track_id) {
        drop(st);
        let _ = fs::remove_file(&tmp);
        return false;
    }
    if fs::rename(&tmp, dest).is_ok() {
        st.status.cover_path = Some(dest.to_string_lossy().into_owned());
        st.persist();
        true
    } else {
        drop(st);
        let _ = fs::remove_file(&tmp);
        false
    }
}

fn commit_cover_for_track(
    shared: &Arc<Mutex<DaemonState>>,
    epoch: u64,
    expected_track_id: &str,
    bytes: &[u8],
    dest: &Path,
) -> bool {
    commit_cover_for_track_with(shared, epoch, expected_track_id, dest, |d| {
        write_cover_temp(bytes, d)
    })
}

/// Best-effort download of album cover into `$RUN_DIR/stream-cover.jpg` (atomic write, max 4 MiB).
pub fn fetch_cover_atomic(url: &str, dest: &Path) -> Result<()> {
    let bytes = fetch_cover_bytes(url)?;
    write_cover_atomic(&bytes, dest)
}

struct ActiveJob {
    _epoch: u64,
    ctrl: PlaybackControl,
    plan: StreamPlan,
}

struct DaemonState {
    epoch: u64,
    status: StreamStatus,
    active: Option<ActiveJob>,
    queue_service: ServiceId,
    queue_quality: AudioQuality,
    queue: Vec<String>,
    queue_meta: Vec<Option<TrackMeta>>,
    queue_index: usize,
    run_dir: PathBuf,
    status_file: PathBuf,
    output_cfg: OutputConfig,
    config_dir: Option<PathBuf>,
    hold: PlaybackHold,
    last_write: Option<std::time::Instant>,
    /// Per service (services::key): what the daemon's own API / stream calls last saw.
    health: std::collections::BTreeMap<&'static str, Health>,
    /// The services state last published (services_rev counts its changes).
    published: Snapshot,
    services_rev: u64,
    /// capstan-stream's own settings, loaded at start-up from `settings_dir` and saved on every change.
    settings: StreamSettings,
    settings_dir: PathBuf,
    settings_rev: u64,
    /// In-app logins by service key, and the generation counter their workers check.
    logins: std::collections::BTreeMap<&'static str, LoginSlot>,
    login_gen: u64,
    /// Display names (accounts.json in settings_dir) and when each was last fetched.
    names: Names,
    name_fetch_at: std::collections::BTreeMap<&'static str, std::time::Instant>,
    account_rev: u64,
    #[cfg(test)]
    persist_log: Vec<(bool, PlayState)>,
}

impl DaemonState {
    fn persist(&mut self) {
        self.sync_hold();
        self.status.pid = std::process::id();
        self.status.services_rev = self.services_rev;
        self.status.settings_rev = self.settings_rev;
        self.status.account_rev = self.account_rev;
        #[cfg(test)]
        self.persist_log
            .push((self.status.active, self.status.state));
        let _ = write_status_atomic(&self.status_file, &self.status);
        self.last_write = Some(std::time::Instant::now());
    }

    /// Progress ticks: rewrite stream.json at most once a second (every write wakes the UI's file monitor).
    fn persist_tick(&mut self, changed: bool) {
        if changed
            || self
                .last_write
                .is_none_or(|t| t.elapsed() >= Duration::from_secs(1))
        {
            self.persist();
        }
    }

    fn sync_hold(&mut self) {
        let held = self.active.as_ref().is_some_and(|j| j.ctrl.device_held());
        self.status.device_held = held;
        if wants_hold(self.status.state, held) {
            self.hold.acquire();
        } else {
            self.hold.release();
        }
    }

    fn services_dir(&self) -> PathBuf {
        self.config_dir
            .clone()
            .unwrap_or_else(crate::tidal::config_dir)
    }

    /// Combine fresh session-file probes with the recorded health; bump services_rev and rewrite stream.json when the
    /// published state changed. Returns the current snapshot.
    fn apply_probes(&mut self, probes: &[(&'static str, SessionProbe)]) -> Snapshot {
        let mut snap = Snapshot::new();
        for (k, p) in probes {
            let h = self.health.get(k).copied().unwrap_or_default();
            snap.insert(*k, services::state(p, &h));
        }
        if snap != self.published {
            self.published = snap.clone();
            self.services_rev += 1;
            self.persist();
        }
        snap
    }

    /// Daemon exit: stop playback, release the hold, leave an idle status behind.
    fn shutdown(&mut self) {
        self.stop_active(true);
        self.hold.release();
    }

    fn stop_active(&mut self, clear_queue: bool) {
        self.stop_active_inner(clear_queue, true);
    }

    /// Stop the current track without publishing an intermediate `active=false` `stream.json`
    /// (used when transitioning directly to another track or immediately setting an error state).
    fn stop_active_quiet(&mut self, clear_queue: bool) {
        self.stop_active_inner(clear_queue, false);
    }

    fn stop_active_inner(&mut self, clear_queue: bool, publish: bool) {
        self.epoch += 1;
        if let Some(job) = self.active.take() {
            job.ctrl.stop();
        }
        if clear_queue {
            self.queue.clear();
            self.queue_meta.clear();
            self.queue_index = 0;
        }
        self.status = StreamStatus::idle(self.output_cfg.kind.as_str());
        if publish {
            self.persist();
        }
    }
}

/// Read both session files (small, local, no network) outside the state lock.
fn probe_all(dir: &Path) -> Vec<(&'static str, SessionProbe)> {
    services::SERVICES
        .iter()
        .map(|s| (services::key(*s), services::probe_session(dir, *s)))
        .collect()
}

/// Re-evaluate the services state now (request time, CLI login, start-up). Holds the lock only to combine and
/// publish.
fn refresh_services(shared: &Arc<Mutex<DaemonState>>) -> (Snapshot, u64) {
    let dir = shared
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .services_dir();
    let probes = probe_all(&dir);
    let mut st = shared.lock().unwrap_or_else(|e| e.into_inner());
    let snap = st.apply_probes(&probes);
    (snap, st.services_rev)
}

/// Record the outcome of one API / stream call for `service` (network -> offline, auth -> auth_expired, ...).
fn note_service_result(
    shared: &Arc<Mutex<DaemonState>>,
    service: ServiceId,
    err: Option<&StreamError>,
) {
    let dir = shared
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .services_dir();
    let probes = probe_all(&dir);
    let key = services::key(service);
    let probe = probes
        .iter()
        .find(|(k, _)| *k == key)
        .map(|(_, p)| *p)
        .unwrap_or_default();
    let mut st = shared.lock().unwrap_or_else(|e| e.into_inner());
    let h = st.health.entry(key).or_default();
    match err {
        None => h.record_ok(),
        Some(e) => h.record_err(services::classify(e), &probe),
    }
    st.apply_probes(&probes);
}

fn settings_reply(st: &DaemonState) -> SettingsReply {
    SettingsReply {
        ok: true,
        settings: st.settings,
        settings_rev: st.settings_rev,
    }
}

/// Save first, then take the change: a failed save leaves the old settings in place and says so.
fn set_settings(
    shared: &Arc<Mutex<DaemonState>>,
    patch: SettingsPatch,
) -> std::result::Result<SettingsReply, String> {
    let mut st = shared.lock().unwrap_or_else(|e| e.into_inner());
    let mut next = st.settings;
    if next.apply(&patch) {
        settings::save(&st.settings_dir, &next).map_err(|e| format!("settings not saved: {e}"))?;
        st.settings = next;
        st.settings_rev += 1;
        st.persist();
    }
    Ok(settings_reply(&st))
}

fn services_reply(shared: &Arc<Mutex<DaemonState>>) -> ServicesReply {
    let (services, services_rev) = refresh_services(shared);
    ServicesReply {
        ok: true,
        services,
        services_rev,
    }
}

// ---- In-app accounts: account / login_start / login_cancel / logout ---------------------------------------------

/// Re-fetch a missing display name at most this often per service (when the last try failed).
const NAME_RETRY: Duration = Duration::from_secs(300);

fn account_reply(shared: &Arc<Mutex<DaemonState>>) -> AccountReply {
    let dir = shared
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .services_dir();
    let probes = probe_all(&dir);
    let mut st = shared.lock().unwrap_or_else(|e| e.into_inner());
    let snap = st.apply_probes(&probes);
    let mut accounts = std::collections::BTreeMap::new();
    let mut fetch = Vec::new();
    for svc in services::SERVICES {
        let key = services::key(svc);
        let probe = probes
            .iter()
            .find(|(k, _)| *k == key)
            .map(|(_, p)| *p)
            .unwrap_or_default();
        let state = snap.get(key).copied().unwrap_or(services::ServiceState {
            signed_in: false,
            offline: false,
            error: None,
        });
        let cached = account::cached_name(&st.names, key, &probe).cloned();
        let login_busy = st.logins.get(key).is_some_and(|l| l.phase.in_progress());
        if state.signed_in
            && cached.is_none()
            && !login_busy
            && st
                .name_fetch_at
                .get(key)
                .is_none_or(|t| t.elapsed() >= NAME_RETRY)
        {
            st.name_fetch_at.insert(key, std::time::Instant::now());
            fetch.push(svc);
        }
        // A token refresh rewrites the session file: keep showing the last name until the fresh one is in.
        let name = cached
            .or_else(|| st.names.get(key).cloned())
            .and_then(|e| e.display_name);
        accounts.insert(
            key,
            AccountView::new(state, name, st.logins.get(key).map(|l| l.view())),
        );
    }
    let reply = AccountReply {
        ok: true,
        accounts,
        services_rev: st.services_rev,
        account_rev: st.account_rev,
    };
    drop(st);
    for svc in fetch {
        let sh = Arc::clone(shared);
        thread::spawn(move || {
            let cfg = sh
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .config_dir
                .clone();
            match fetch_display_name(cfg.as_deref(), svc) {
                Ok(name) => store_name(&sh, svc, name),
                Err(e) => note_service_result(&sh, svc, Some(&e)),
            }
        });
    }
    reply
}

fn fetch_display_name(cfg: Option<&Path>, svc: ServiceId) -> Result<Option<String>> {
    open_provider(svc, cfg)?.fetch_display_name()
}

/// Remember `name` for the session file as it is now (accounts.json, 0600) and bump account_rev.
fn store_name(shared: &Arc<Mutex<DaemonState>>, svc: ServiceId, name: Option<String>) {
    let key = services::key(svc);
    let dir = shared
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .services_dir();
    let probe = services::probe_session(&dir, svc);
    let Some(tag) = account::session_tag(&probe).filter(|_| probe.signed_in) else {
        return;
    };
    let mut st = shared.lock().unwrap_or_else(|e| e.into_inner());
    st.name_fetch_at.remove(key);
    let entry = NameEntry {
        display_name: name,
        session: tag,
    };
    if st.names.get(key) != Some(&entry) {
        st.names.insert(key.to_string(), entry);
        let _ = account::save_names(&st.settings_dir, &st.names);
        st.account_rev += 1;
        st.persist();
    }
}

/// Set a login slot's fields if `generation` is still the current one; bumps account_rev. False if stale.
fn update_login(
    shared: &Arc<Mutex<DaemonState>>,
    key: &'static str,
    generation: u64,
    f: impl FnOnce(&mut LoginSlot),
) -> bool {
    let mut st = shared.lock().unwrap_or_else(|e| e.into_inner());
    match st.logins.get_mut(key) {
        Some(slot) if slot.generation == generation && slot.phase.in_progress() => {
            f(slot);
            st.account_rev += 1;
            st.persist();
            true
        }
        _ => false,
    }
}

fn login_current(shared: &Arc<Mutex<DaemonState>>, key: &'static str, generation: u64) -> bool {
    let st = shared.lock().unwrap_or_else(|e| e.into_inner());
    st.logins
        .get(key)
        .is_some_and(|s| s.generation == generation && s.phase.in_progress())
}

fn fail_login(
    shared: &Arc<Mutex<DaemonState>>,
    key: &'static str,
    generation: u64,
    err: LoginError,
) {
    update_login(shared, key, generation, |s| {
        s.phase = LoginPhase::Failed;
        s.error = Some(err);
    });
}

/// A session was saved: publish it (services_rev), remember the name, mark the login signed in.
fn finish_login(
    shared: &Arc<Mutex<DaemonState>>,
    svc: ServiceId,
    generation: u64,
    name: Option<String>,
) {
    let key = services::key(svc);
    shared
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .health
        .remove(key);
    refresh_services(shared);
    store_name(shared, svc, name);
    update_login(shared, key, generation, |s| {
        s.phase = LoginPhase::SignedIn;
        s.error = None;
    });
}

fn login_start(
    shared: &Arc<Mutex<DaemonState>>,
    service: ServiceId,
    email: Option<String>,
    password_md5: Option<Secret>,
    user_auth_token: Option<Secret>,
    password: Option<Secret>,
) -> std::result::Result<AccountReply, String> {
    let key = services::key(service);
    if password.is_some() {
        return Err(
            "send password_md5 (the MD5 hex of the password), never the password itself".into(),
        );
    }
    let cfg = shared
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .config_dir
        .clone();
    {
        let st = shared.lock().unwrap_or_else(|e| e.into_inner());
        let now = std::time::Instant::now();
        if st
            .logins
            .get(key)
            .is_some_and(|l| l.phase.in_progress() && l.deadline.is_none_or(|d| now < d))
        {
            drop(st);
            return Ok(account_reply(shared));
        }
    }
    enum Job {
        Tidal(crate::tidal::TidalAppConfig),
        Qobuz(crate::qobuz::QobuzAppConfig, String, Secret),
        QobuzToken(crate::qobuz::QobuzAppConfig, Secret),
    }
    let job = match service {
        ServiceId::Tidal => {
            let app = load_tidal_config(cfg.as_deref()).map_err(|_| {
                "tidal: add app credentials to ~/.config/capstan-stream/tidal.toml (config)"
                    .to_string()
            })?;
            if app.effective_mode() == ApiMode::V2 {
                return Err("tidal: this app config signs in through a browser redirect, which the device cannot \
                            show; sign in with `capstan-stream tidal login`, or use a device-code app config"
                    .into());
            }
            Job::Tidal(app)
        }
        ServiceId::Qobuz => {
            if let Some(tok) = user_auth_token.filter(|t| !t.expose().trim().is_empty()) {
                let app = load_qobuz_config(cfg.as_deref()).map_err(|_| {
                    "qobuz: add app credentials to ~/.config/capstan-stream/qobuz.toml (config)"
                        .to_string()
                })?;
                Job::QobuzToken(app, Secret::new(tok.expose().trim().to_string()))
            } else {
                let email = email
                    .map(|e| e.trim().to_string())
                    .filter(|e| !e.is_empty() && e.len() <= 254);
                let Some(email) = email else {
                    return Err("qobuz: email is required".into());
                };
                let Some(pw) = password_md5.filter(|p| account::valid_md5_hex(p.expose())) else {
                    return Err(
                        "qobuz: password_md5 must be the 32-character MD5 hex of the password"
                            .into(),
                    );
                };
                let app = load_qobuz_config(cfg.as_deref()).map_err(|_| {
                    "qobuz: add app credentials to ~/.config/capstan-stream/qobuz.toml (config)"
                        .to_string()
                })?;
                // Lower-case e-mail addresses, but preserve case for plain Qobuz usernames.
                let normalized = if email.contains('@') {
                    email.to_lowercase()
                } else {
                    email
                };
                Job::Qobuz(
                    app,
                    normalized,
                    Secret::new(pw.expose().to_ascii_lowercase()),
                )
            }
        }
    };
    let generation = {
        let mut st = shared.lock().unwrap_or_else(|e| e.into_inner());
        st.login_gen += 1;
        let g = st.login_gen;
        let phase = if service == ServiceId::Tidal {
            LoginPhase::Starting
        } else {
            LoginPhase::SigningIn
        };
        st.logins.insert(key, LoginSlot::new(g, phase));
        st.account_rev += 1;
        st.persist();
        g
    };
    let sh = Arc::clone(shared);
    match job {
        Job::Tidal(app) => thread::spawn(move || tidal_login_worker(&sh, generation, app, cfg)),
        Job::Qobuz(app, email, pw) => {
            thread::spawn(move || qobuz_login_worker(&sh, generation, app, cfg, email, pw))
        }
        Job::QobuzToken(app, tok) => {
            thread::spawn(move || qobuz_token_login_worker(&sh, generation, app, cfg, tok))
        }
    };
    Ok(account_reply(shared))
}

fn tidal_login_worker(
    shared: &Arc<Mutex<DaemonState>>,
    generation: u64,
    app: crate::tidal::TidalAppConfig,
    cfg: Option<PathBuf>,
) {
    let key = services::key(ServiceId::Tidal);
    let mut client = match TidalClient::new(app, cfg.as_deref()) {
        Ok(c) => c,
        Err(e) => return fail_login(shared, key, generation, account::login_error_for(&e)),
    };
    let auth = match client.start_device_login() {
        Ok(a) => a,
        Err(e) => return fail_login(shared, key, generation, account::login_error_for(&e)),
    };
    let deadline = std::time::Instant::now() + Duration::from_secs(auth.expires_in);
    if !update_login(shared, key, generation, |s| {
        s.phase = LoginPhase::Waiting;
        s.user_code = Some(auth.user_code.clone());
        s.verification_uri = Some(auth.verification_uri.clone());
        s.verification_uri_complete = Some(auth.verification_uri_complete.clone());
        s.deadline = Some(deadline);
    }) {
        return;
    }
    let mut interval = Duration::from_secs(auth.interval.clamp(1, 30));
    loop {
        let wake = std::time::Instant::now() + interval;
        while std::time::Instant::now() < wake {
            if !login_current(shared, key, generation) {
                return;
            }
            thread::sleep(Duration::from_millis(100));
        }
        if !login_current(shared, key, generation) {
            return;
        }
        if std::time::Instant::now() >= deadline {
            return fail_login(shared, key, generation, LoginError::Expired);
        }
        match client.poll_device_login_once(&auth) {
            Ok(DevicePoll::Pending) => {}
            Ok(DevicePoll::SlowDown) => {
                interval = (interval + Duration::from_secs(2)).min(Duration::from_secs(30))
            }
            Ok(DevicePoll::Expired) => {
                return fail_login(shared, key, generation, LoginError::Expired);
            }
            Ok(DevicePoll::Denied) => {
                return fail_login(shared, key, generation, LoginError::Denied);
            }
            Ok(DevicePoll::Done(_)) => {
                let name = client.fetch_display_name().ok().flatten();
                return finish_login(shared, ServiceId::Tidal, generation, name);
            }
            Err(e) => return fail_login(shared, key, generation, account::login_error_for(&e)),
        }
    }
}

fn qobuz_login_worker(
    shared: &Arc<Mutex<DaemonState>>,
    generation: u64,
    app: crate::qobuz::QobuzAppConfig,
    cfg: Option<PathBuf>,
    email: String,
    pw_md5: Secret,
) {
    let key = services::key(ServiceId::Qobuz);
    let mut client = match QobuzClient::new(app, cfg.as_deref()) {
        Ok(c) => c,
        Err(e) => return fail_login(shared, key, generation, account::login_error_for(&e)),
    };
    if !login_current(shared, key, generation) {
        return;
    }
    let res = client.login_email_md5(&email, pw_md5.expose());
    drop(pw_md5);
    match res {
        Ok((_, name)) => finish_login(shared, ServiceId::Qobuz, generation, name),
        Err(e) => fail_login(shared, key, generation, account::login_error_for(&e)),
    }
}

fn qobuz_token_login_worker(
    shared: &Arc<Mutex<DaemonState>>,
    generation: u64,
    app: crate::qobuz::QobuzAppConfig,
    cfg: Option<PathBuf>,
    tok: Secret,
) {
    let key = services::key(ServiceId::Qobuz);
    let mut client = match QobuzClient::new(app, cfg.as_deref()) {
        Ok(c) => c,
        Err(e) => return fail_login(shared, key, generation, account::login_error_for(&e)),
    };
    if !login_current(shared, key, generation) {
        return;
    }
    let res = client.login_token_validated(tok.expose());
    drop(tok);
    match res {
        Ok((_, name)) => finish_login(shared, ServiceId::Qobuz, generation, name),
        Err(e) => fail_login(shared, key, generation, account::login_error_for(&e)),
    }
}

fn login_cancel(shared: &Arc<Mutex<DaemonState>>, service: ServiceId) {
    let key = services::key(service);
    let mut st = shared.lock().unwrap_or_else(|e| e.into_inner());
    st.login_gen += 1;
    let g = st.login_gen;
    if let Some(slot) = st.logins.get_mut(key) {
        if slot.phase.in_progress() {
            *slot = LoginSlot::new(g, LoginPhase::Cancelled);
            st.account_rev += 1;
            st.persist();
        }
    }
}

/// Sign out: end any login, stop that service's playback, remove its session file and cached name.
fn logout(
    shared: &Arc<Mutex<DaemonState>>,
    service: ServiceId,
) -> std::result::Result<AccountReply, String> {
    let key = services::key(service);
    let dir = {
        let mut st = shared.lock().unwrap_or_else(|e| e.into_inner());
        st.login_gen += 1;
        st.logins.remove(key);
        if st.status.service == Some(service) && st.active.is_some() {
            st.stop_active(true);
        }
        if st.names.remove(key).is_some() {
            let _ = account::save_names(&st.settings_dir, &st.names);
        }
        st.name_fetch_at.remove(key);
        st.health.remove(key);
        st.account_rev += 1;
        st.persist();
        st.services_dir()
    };
    match fs::remove_file(dir.join(services::session_file(service))) {
        Ok(()) => {}
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(_) => {
            return Err(format!(
                "{key}: sign-out failed, the session could not be removed"
            ));
        }
    }
    Ok(account_reply(shared))
}

/// Best effort, for the login CLI: tell a running daemon that a session file changed. Silent if none is running.
pub fn notify_sessions_changed(run_dir: &Path) {
    let Ok(mut s) = UnixStream::connect(socket_path(run_dir)) else {
        return;
    };
    let _ = s.set_read_timeout(Some(Duration::from_millis(500)));
    let _ = s.set_write_timeout(Some(Duration::from_millis(500)));
    if s.write_all(b"{\"cmd\":\"reload_sessions\"}\n").is_ok() {
        let mut line = String::new();
        let _ = BufReader::new(s).read_line(&mut line);
    }
}

pub fn run_daemon(
    run_dir: PathBuf,
    output_cfg: OutputConfig,
    config_dir: Option<PathBuf>,
) -> Result<()> {
    run_daemon_with(run_dir, output_cfg, config_dir, settings::state_dir())
}

pub fn run_daemon_with(
    run_dir: PathBuf,
    output_cfg: OutputConfig,
    config_dir: Option<PathBuf>,
    settings_dir: PathBuf,
) -> Result<()> {
    fs::create_dir_all(&run_dir)?;
    let _ = fs::set_permissions(&run_dir, fs::Permissions::from_mode(0o700));
    let sock = socket_path(&run_dir);
    if sock.exists() {
        let _ = fs::remove_file(&sock);
    }
    let listener = UnixListener::bind(&sock)?;
    let _ = fs::set_permissions(&sock, fs::Permissions::from_mode(0o600));

    let st_file = status_path(&run_dir);
    let initial = StreamStatus::idle(output_cfg.kind.as_str());
    write_status_atomic(&st_file, &initial)?;

    let shared = Arc::new(Mutex::new(DaemonState {
        epoch: 0,
        status: initial,
        active: None,
        queue_service: ServiceId::Tidal,
        queue_quality: AudioQuality::HiRes,
        queue: Vec::new(),
        queue_meta: Vec::new(),
        queue_index: 0,
        run_dir,
        status_file: st_file,
        output_cfg,
        config_dir,
        hold: PlaybackHold::new(playback_dir()),
        last_write: None,
        health: std::collections::BTreeMap::new(),
        published: Snapshot::new(),
        services_rev: 0,
        settings: settings::load(&settings_dir),
        names: account::load_names(&settings_dir),
        settings_dir,
        settings_rev: 1,
        logins: std::collections::BTreeMap::new(),
        login_gen: 0,
        name_fetch_at: std::collections::BTreeMap::new(),
        account_rev: 1,
        #[cfg(test)]
        persist_log: Vec::new(),
    }));
    // First services state: services_rev starts at 1 and stream.json carries it from here on.
    refresh_services(&shared);

    spawn_signal_handler(Arc::clone(&shared), sock.clone())?;
    spawn_mpd_watcher(Arc::clone(&shared));

    eprintln!("capstan-stream daemon listening on {}", sock.display());

    for stream in listener.incoming() {
        match stream {
            Ok(conn) => {
                let st = Arc::clone(&shared);
                thread::spawn(move || handle_client(conn, st));
            }
            Err(e) => {
                eprintln!("capstan-stream accept error: {e}");
            }
        }
    }
    Ok(())
}

fn handle_client(mut stream: UnixStream, shared: Arc<Mutex<DaemonState>>) {
    let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
    let _ = stream.set_write_timeout(Some(Duration::from_secs(10)));
    let reader = match stream.try_clone() {
        Ok(c) => BufReader::new(c),
        Err(_) => return,
    };
    let mut line = String::new();
    // Cap incoming requests at 512 KiB so a misbehaving client cannot OOM the daemon
    // while still comfortably fitting large playlists with TrackMeta.
    if reader.take(MAX_REQ_BYTES).read_line(&mut line).unwrap_or(0) == 0 {
        return;
    }

    let reply = match parse_request_line(&line) {
        Ok(DaemonRequest::Services) => {
            write_json(&mut stream, &services_reply(&shared));
            return;
        }
        Ok(DaemonRequest::GetQueue) => {
            write_json(&mut stream, &queue_reply(&shared));
            return;
        }
        Ok(DaemonRequest::RemoveQueueIndex { index }) => {
            write_json(&mut stream, &remove_queue_index(&shared, index));
            return;
        }
        Ok(DaemonRequest::ClearQueue) => {
            write_json(&mut stream, &clear_queue(&shared));
            return;
        }
        Ok(DaemonRequest::Browse {
            service,
            kind,
            id,
            query,
            limit,
        }) => {
            write_json(
                &mut stream,
                &browse_reply(
                    &shared,
                    service,
                    &kind,
                    id.as_deref(),
                    query.as_deref(),
                    limit,
                ),
            );
            return;
        }
        Ok(DaemonRequest::GetSettings) => {
            let reply = settings_reply(&shared.lock().unwrap_or_else(|e| e.into_inner()));
            write_json(&mut stream, &reply);
            return;
        }
        Ok(DaemonRequest::SetSettings { dsee, quality }) => {
            match set_settings(&shared, SettingsPatch { dsee, quality }) {
                Ok(reply) => {
                    write_json(&mut stream, &reply);
                    return;
                }
                Err(e) => error_reply(&shared, e),
            }
        }
        Ok(DaemonRequest::Account | DaemonRequest::LoginStatus) => {
            write_json(&mut stream, &account_reply(&shared));
            return;
        }
        Ok(DaemonRequest::LoginStart {
            service,
            email,
            password_md5,
            user_auth_token,
            password,
        }) => {
            match login_start(
                &shared,
                service,
                email,
                password_md5,
                user_auth_token,
                password,
            ) {
                Ok(reply) => {
                    write_json(&mut stream, &reply);
                    return;
                }
                Err(e) => error_reply(&shared, e),
            }
        }
        Ok(DaemonRequest::LoginCancel { service }) => {
            login_cancel(&shared, service);
            write_json(&mut stream, &account_reply(&shared));
            return;
        }
        Ok(DaemonRequest::Logout { service }) => match logout(&shared, service) {
            Ok(reply) => {
                write_json(&mut stream, &reply);
                return;
            }
            Err(e) => error_reply(&shared, e),
        },
        Ok(req) => dispatch_request(req, &shared),
        Err(msg) => error_reply(&shared, msg),
    };
    write_json(&mut stream, &reply);
}

fn error_reply(shared: &Arc<Mutex<DaemonState>>, msg: String) -> DaemonReply {
    let status = shared
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .status
        .clone();
    DaemonReply {
        ok: false,
        status,
        error: Some(crate::redact::public_error(&msg)),
    }
}

fn queue_reply(shared: &Arc<Mutex<DaemonState>>) -> QueueReply {
    let st = shared.lock().unwrap_or_else(|e| e.into_inner());
    queue_reply_locked(&st)
}

fn queue_reply_locked(st: &DaemonState) -> QueueReply {
    let service = if st.queue.is_empty() {
        None
    } else {
        Some(st.queue_service)
    };
    let mut tracks = Vec::with_capacity(st.queue.len());
    for (i, tid) in st.queue.iter().enumerate() {
        if let Some(Some(meta)) = st.queue_meta.get(i) {
            tracks.push(meta.clone());
        } else {
            let (title, artist, album, duration_s, cover_url, quality_tag) =
                if i == st.queue_index && st.status.track_id.as_deref() == Some(tid.as_str()) {
                    (
                        st.status.title.clone().unwrap_or_else(|| tid.clone()),
                        st.status.artist.clone().unwrap_or_default(),
                        st.status.album.clone().unwrap_or_default(),
                        st.status.duration_s.max(0.0) as u64,
                        st.status.cover_url.clone(),
                        st.status.quality.clone(),
                    )
                } else {
                    (tid.clone(), String::new(), String::new(), 0, None, None)
                };
            tracks.push(TrackMeta {
                service: st.queue_service,
                id: tid.clone(),
                title,
                artist,
                album,
                duration_s,
                cover_url,
                quality_tag,
                track_number: None,
            });
        }
    }
    QueueReply {
        ok: true,
        service,
        index: st.queue_index,
        tracks,
    }
}

fn remove_queue_index(shared: &Arc<Mutex<DaemonState>>, index: usize) -> QueueReply {
    let advance_to: Option<usize>;
    {
        let mut st = shared.lock().unwrap_or_else(|e| e.into_inner());
        if index >= st.queue.len() {
            let mut rep = queue_reply_locked(&st);
            rep.ok = false;
            return rep;
        }
        st.queue.remove(index);
        if index < st.queue_meta.len() {
            st.queue_meta.remove(index);
        }
        if st.queue.is_empty() {
            st.stop_active(true);
            return queue_reply_locked(&st);
        }
        if index < st.queue_index {
            st.queue_index = st.queue_index.saturating_sub(1);
            st.status.queue_index = st.queue_index;
            st.status.queue_len = st.queue.len();
            st.persist();
            advance_to = None;
        } else if index == st.queue_index {
            let next_idx = index.min(st.queue.len() - 1);
            st.queue_index = next_idx;
            advance_to = Some(next_idx);
        } else {
            st.status.queue_len = st.queue.len();
            st.persist();
            advance_to = None;
        }
    }
    if let Some(idx) = advance_to {
        let _ = start_queue_index(shared, idx, false, 0);
    }
    queue_reply(shared)
}

fn clear_queue(shared: &Arc<Mutex<DaemonState>>) -> QueueReply {
    let mut st = shared.lock().unwrap_or_else(|e| e.into_inner());
    st.stop_active(true);
    queue_reply_locked(&st)
}

fn browse_reply(
    shared: &Arc<Mutex<DaemonState>>,
    service: ServiceId,
    kind: &str,
    id: Option<&str>,
    query: Option<&str>,
    limit: Option<usize>,
) -> BrowseReply {
    let cfg_dir = shared
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .config_dir
        .clone();
    let lim = limit.unwrap_or(50).clamp(1, 200);
    let err_out = |e: StreamError| -> BrowseReply {
        note_service_result(shared, service, Some(&e));
        BrowseReply {
            ok: false,
            playlists: None,
            albums: None,
            tracks: None,
            error: Some(crate::redact::public_error(&e.to_string())),
        }
    };
    let need_id = || -> Result<&str> {
        id.map(str::trim)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| StreamError::Config(format!("browse {kind} requires id")))
    };
    let need_query = || -> Result<&str> {
        query
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| StreamError::Config(format!("browse {kind} requires query")))
    };

    let mut provider = match open_provider(service, cfg_dir.as_deref()) {
        Ok(p) => p,
        Err(e) => return err_out(e),
    };

    match kind {
        "playlists" => match provider.list_playlists() {
            Ok(v) => {
                note_service_result(shared, service, None);
                BrowseReply {
                    ok: true,
                    playlists: Some(v),
                    albums: None,
                    tracks: None,
                    error: None,
                }
            }
            Err(e) => err_out(e),
        },
        "playlist_tracks" => match need_id().and_then(|pid| provider.get_playlist_tracks(pid)) {
            Ok(v) => {
                note_service_result(shared, service, None);
                BrowseReply {
                    ok: true,
                    playlists: None,
                    albums: None,
                    tracks: Some(v),
                    error: None,
                }
            }
            Err(e) => err_out(e),
        },
        "album_tracks" => match need_id().and_then(|aid| provider.get_album_tracks(aid)) {
            Ok(v) => {
                note_service_result(shared, service, None);
                BrowseReply {
                    ok: true,
                    playlists: None,
                    albums: None,
                    tracks: Some(v),
                    error: None,
                }
            }
            Err(e) => err_out(e),
        },
        "favorite_tracks" => match provider.favorite_tracks(lim) {
            Ok(v) => {
                note_service_result(shared, service, None);
                BrowseReply {
                    ok: true,
                    playlists: None,
                    albums: None,
                    tracks: Some(v),
                    error: None,
                }
            }
            Err(e) => err_out(e),
        },
        "favorite_albums" => match provider.favorite_albums(lim) {
            Ok(v) => {
                note_service_result(shared, service, None);
                BrowseReply {
                    ok: true,
                    playlists: None,
                    albums: Some(v),
                    tracks: None,
                    error: None,
                }
            }
            Err(e) => err_out(e),
        },
        "search_tracks" => match need_query().and_then(|q| provider.search_tracks(q, lim)) {
            Ok(v) => {
                note_service_result(shared, service, None);
                BrowseReply {
                    ok: true,
                    playlists: None,
                    albums: None,
                    tracks: Some(v),
                    error: None,
                }
            }
            Err(e) => err_out(e),
        },
        "search_albums" => match need_query().and_then(|q| provider.search_albums(q, lim)) {
            Ok(v) => {
                note_service_result(shared, service, None);
                BrowseReply {
                    ok: true,
                    playlists: None,
                    albums: Some(v),
                    tracks: None,
                    error: None,
                }
            }
            Err(e) => err_out(e),
        },
        other => BrowseReply {
            ok: false,
            playlists: None,
            albums: None,
            tracks: None,
            error: Some(format!("unknown browse kind: {other}")),
        },
    }
}

fn dispatch_request(req: DaemonRequest, shared: &Arc<Mutex<DaemonState>>) -> DaemonReply {
    match req {
        DaemonRequest::Status => {
            let status = shared
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .status
                .clone();
            DaemonReply {
                ok: true,
                status,
                error: None,
            }
        }
        DaemonRequest::GetSettings
        | DaemonRequest::SetSettings { .. }
        | DaemonRequest::Account
        | DaemonRequest::LoginStatus
        | DaemonRequest::LoginStart { .. }
        | DaemonRequest::LoginCancel { .. }
        | DaemonRequest::Logout { .. }
        | DaemonRequest::GetQueue
        | DaemonRequest::RemoveQueueIndex { .. }
        | DaemonRequest::ClearQueue
        | DaemonRequest::Browse { .. } => {
            // answered in handle_client (their own reply shape); here only for send_request users
            let status = shared
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .status
                .clone();
            DaemonReply {
                ok: true,
                status,
                error: None,
            }
        }
        DaemonRequest::Services | DaemonRequest::ReloadSessions => {
            refresh_services(shared);
            let status = shared
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .status
                .clone();
            DaemonReply {
                ok: true,
                status,
                error: None,
            }
        }
        DaemonRequest::Pause => {
            let mut st = shared.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(ref job) = st.active {
                job.ctrl.pause();
                st.status.state = PlayState::Paused;
                st.persist();
            }
            DaemonReply {
                ok: true,
                status: st.status.clone(),
                error: None,
            }
        }
        DaemonRequest::Resume => {
            let mut st = shared.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(ref job) = st.active {
                job.ctrl.resume();
                st.status.state = PlayState::Playing;
                st.persist();
            }
            DaemonReply {
                ok: true,
                status: st.status.clone(),
                error: None,
            }
        }
        DaemonRequest::Stop => {
            let mut st = shared.lock().unwrap_or_else(|e| e.into_inner());
            st.stop_active(true);
            DaemonReply {
                ok: true,
                status: st.status.clone(),
                error: None,
            }
        }
        DaemonRequest::Next => {
            let next_idx = {
                let st = shared.lock().unwrap_or_else(|e| e.into_inner());
                if st.queue_index + 1 < st.queue.len() {
                    Some(st.queue_index + 1)
                } else {
                    None
                }
            };
            match next_idx {
                Some(idx) => start_queue_index(shared, idx, false, 0),
                None => {
                    let mut st = shared.lock().unwrap_or_else(|e| e.into_inner());
                    st.stop_active(false);
                    DaemonReply {
                        ok: true,
                        status: st.status.clone(),
                        error: None,
                    }
                }
            }
        }
        DaemonRequest::Prev => {
            let prev_idx = {
                let st = shared.lock().unwrap_or_else(|e| e.into_inner());
                if !st.queue.is_empty() {
                    // Classic DAP behaviour: >3 s into a track restarts it at 0:00;
                    // within the first 3 s skips to the previous track.
                    if st.status.elapsed_s > 3.0 {
                        Some(st.queue_index)
                    } else {
                        Some(st.queue_index.saturating_sub(1))
                    }
                } else {
                    None
                }
            };
            match prev_idx {
                Some(idx) => start_queue_index(shared, idx, false, 0),
                None => {
                    let status = shared
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .status
                        .clone();
                    DaemonReply {
                        ok: true,
                        status,
                        error: None,
                    }
                }
            }
        }
        DaemonRequest::PlayIndex { index } => start_queue_index(shared, index, false, 0),
        DaemonRequest::Seek { position_s } => seek_active(shared, position_s),
        DaemonRequest::Play {
            service,
            track_id,
            quality,
        } => {
            {
                let mut st = shared.lock().unwrap_or_else(|e| e.into_inner());
                st.queue_service = service;
                st.queue_quality =
                    quality.unwrap_or_else(|| st.settings.quality.get(service).audio());
                st.queue = vec![track_id];
                st.queue_meta = vec![None];
                st.queue_index = 0;
            }
            start_queue_index(shared, 0, false, 0)
        }
        DaemonRequest::PlayQueue {
            service,
            track_ids,
            index,
            quality,
            tracks,
        } => {
            if track_ids.is_empty() {
                let status = shared
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .status
                    .clone();
                return DaemonReply {
                    ok: false,
                    status,
                    error: Some("queue is empty".into()),
                };
            }
            let idx = index.min(track_ids.len() - 1);
            {
                let mut st = shared.lock().unwrap_or_else(|e| e.into_inner());
                st.queue_service = service;
                st.queue_quality =
                    quality.unwrap_or_else(|| st.settings.quality.get(service).audio());
                let mut meta_vec = vec![None; track_ids.len()];
                if tracks.len() == track_ids.len() {
                    for (slot, m) in meta_vec.iter_mut().zip(tracks) {
                        *slot = Some(m);
                    }
                } else if !tracks.is_empty() {
                    let by_id: std::collections::HashMap<String, TrackMeta> =
                        tracks.into_iter().map(|t| (t.id.clone(), t)).collect();
                    for (slot, tid) in meta_vec.iter_mut().zip(track_ids.iter()) {
                        *slot = by_id.get(tid).cloned();
                    }
                }
                st.queue = track_ids;
                st.queue_meta = meta_vec;
                st.queue_index = idx;
            }
            start_queue_index(shared, idx, false, 0)
        }
    }
}

/// Maximum number of consecutive unavailable tracks skipped automatically during queue advance.
const MAX_CONSECUTIVE_SKIPS: usize = 3;

/// Decide whether an error resolving track `idx` during queue playback should auto-skip to `idx + 1`.
/// Only permanent/per-track unavailability errors (404/403 geo-block/410/451/preview/unstreamable manifest)
/// auto-skip, bounded by `MAX_CONSECUTIVE_SKIPS`. Auth-expired, network/timeout, service outage, and DAC
/// errors never skip and stop cleanly to surface the error.
fn should_auto_skip(
    auto_advance: bool,
    skip_streak: usize,
    idx: usize,
    queue_len: usize,
    err: &StreamError,
) -> bool {
    auto_advance
        && skip_streak < MAX_CONSECUTIVE_SKIPS
        && idx + 1 < queue_len
        && services::classify(err).is_none()
        && services::is_track_unavailable(err)
}

fn start_queue_index(
    shared: &Arc<Mutex<DaemonState>>,
    idx: usize,
    auto_advance: bool,
    skip_streak: usize,
) -> DaemonReply {
    let (
        service,
        quality,
        track_id,
        queue_len,
        mut output_cfg,
        cfg_dir,
        run_dir,
        epoch,
        prev_cover_url,
    ) = {
        let mut st = shared.lock().unwrap_or_else(|e| e.into_inner());
        if idx >= st.queue.len() {
            return DaemonReply {
                ok: false,
                status: st.status.clone(),
                error: Some("queue index out of bounds".into()),
            };
        }
        let prev_cover_url = st.status.cover_url.clone();
        let prev_cover_path = st.status.cover_path.clone();
        // Suppress intermediate active=false publish when transitioning directly to the next track.
        st.stop_active_quiet(false);
        st.queue_index = idx;
        let tid = st.queue[idx].clone();
        let qlen = st.queue.len();
        let epoch = st.epoch;
        st.status.active = true;
        st.status.service = Some(st.queue_service);
        st.status.service_label = Some(st.queue_service.label().to_string());
        st.status.state = PlayState::Buffering;
        st.status.track_id = Some(tid.clone());
        st.status.queue_index = idx;
        st.status.queue_len = qlen;
        st.status.error = None;
        if let Some(Some(meta)) = st.queue_meta.get(idx).cloned() {
            st.status.title = Some(meta.title);
            st.status.artist = Some(meta.artist);
            st.status.album = Some(meta.album);
            st.status.duration_s = meta.duration_s as f64;
            let same_art = meta.cover_url.is_some()
                && meta.cover_url == prev_cover_url
                && prev_cover_path
                    .as_deref()
                    .is_some_and(|p| Path::new(p).exists());
            st.status.cover_url = meta.cover_url;
            st.status.cover_path = if same_art { prev_cover_path } else { None };
        }
        st.persist();
        let mut cfg = st.output_cfg.clone();
        cfg.dsee = st.settings.dsee;
        (
            st.queue_service,
            st.queue_quality,
            tid,
            qlen,
            cfg,
            st.config_dir.clone(),
            st.run_dir.clone(),
            epoch,
            prev_cover_url,
        )
    };

    // Fast synchronous local app-config/session open so missing credentials fail immediately
    // while keeping network stream resolution non-blocking on the socket.
    let mut provider = match open_provider(service, cfg_dir.as_deref()) {
        Ok(p) => p,
        Err(e) => return fail_service(shared, epoch, service, e),
    };

    let shared_bg = Arc::clone(shared);
    thread::spawn(move || {
        let plan_res = provider.resolve_stream(&track_id, quality);

        let plan = match plan_res {
            Ok(p) => {
                note_service_result(&shared_bg, service, None);
                p
            }
            Err(e) => {
                // On auto-advance inside a multi-track queue, skip up to MAX_CONSECUTIVE_SKIPS
                // unavailable tracks (geo-blocked / removed / unstreamable) instead of halting the queue.
                if should_auto_skip(auto_advance, skip_streak, idx, queue_len, &e) {
                    let still_current =
                        shared_bg.lock().unwrap_or_else(|e| e.into_inner()).epoch == epoch;
                    if still_current {
                        let _ = start_queue_index(&shared_bg, idx + 1, true, skip_streak + 1);
                    }
                    return;
                }
                let _ = fail_service(&shared_bg, epoch, service, e);
                return;
            }
        };

        output_cfg.kbps_hint = kbps_for_quality(&plan.quality);

        let ctrl = PlaybackControl::new();
        let ctrl_bg = ctrl.clone();
        let dest = cover_cache_path(&run_dir);
        let reuse_cover = plan.track.cover_url.is_some()
            && plan.track.cover_url == prev_cover_url
            && dest.exists();

        {
            let mut st = shared_bg.lock().unwrap_or_else(|e| e.into_inner());
            if st.epoch != epoch {
                return;
            }
            if let Some(slot) = st.queue_meta.get_mut(idx) {
                *slot = Some(plan.track.clone());
            }
            st.status.title = Some(plan.track.title.clone());
            st.status.artist = Some(plan.track.artist.clone());
            st.status.album = Some(plan.track.album.clone());
            st.status.cover_url = plan.track.cover_url.clone();
            st.status.cover_path = if reuse_cover {
                Some(dest.to_string_lossy().into_owned())
            } else {
                None
            };
            st.status.quality = Some(plan.quality.clone());
            st.status.sample_rate = plan.sample_rate_hint;
            st.status.bits = plan.bit_depth_hint;
            st.status.duration_s = plan.track.duration_s as f64;
            st.status.queue_index = idx;
            st.status.queue_len = queue_len;
            st.status.state = PlayState::Playing;
            st.active = Some(ActiveJob {
                _epoch: epoch,
                ctrl,
                plan: plan.clone(),
            });
            st.persist();
        }

        // Spawn non-blocking cover art fetch AFTER clearing cover_path; both HTTP download and
        // temp-file disk write run with DaemonState unlocked, then lock briefly to verify epoch
        // and track_id before atomically committing cover_path.
        if !reuse_cover {
            if let Some(ref cover_url) = plan.track.cover_url {
                let url_clone = cover_url.clone();
                let track_id_clone = track_id.clone();
                let shared_cov = Arc::clone(&shared_bg);
                thread::spawn(move || {
                    if let Ok(bytes) = fetch_cover_bytes(&url_clone) {
                        let _ = commit_cover_for_track(
                            &shared_cov,
                            epoch,
                            &track_id_clone,
                            &bytes,
                            &dest,
                        );
                    }
                });
            }
        }

        run_plan_playback(
            &shared_bg,
            epoch,
            service,
            idx,
            &plan,
            0.0,
            &output_cfg,
            ctrl_bg,
        );
    });

    let st = shared.lock().unwrap_or_else(|e| e.into_inner());
    DaemonReply {
        ok: true,
        status: st.status.clone(),
        error: None,
    }
}

#[allow(clippy::too_many_arguments)]
fn run_plan_playback(
    shared_bg: &Arc<Mutex<DaemonState>>,
    epoch: u64,
    service: ServiceId,
    idx: usize,
    plan: &StreamPlan,
    start_position_s: f64,
    output_cfg: &OutputConfig,
    ctrl_bg: PlaybackControl,
) {
    let track_duration_s = plan.track.duration_s as f64;
    let res = play_http_source_at(
        &plan.source,
        start_position_s,
        track_duration_s,
        output_cfg,
        ctrl_bg,
        |fmt, elapsed, paused| {
            let mut st = shared_bg.lock().unwrap_or_else(|e| e.into_inner());
            if st.epoch != epoch {
                return;
            }
            st.status.sample_rate = Some(fmt.sample_rate);
            st.status.bits = Some(fmt.bits);
            st.status.channels = Some(fmt.channels);
            st.status.codec = Some(fmt.codec.clone());
            let dsee_changed = st.status.dsee_active != fmt.dsee;
            st.status.dsee_active = fmt.dsee;
            st.status.elapsed_s = elapsed;
            let new_state = if paused {
                PlayState::Paused
            } else {
                PlayState::Playing
            };
            let held = st.active.as_ref().is_some_and(|j| j.ctrl.device_held());
            let changed =
                st.status.state != new_state || st.status.device_held != held || dsee_changed;
            st.status.state = new_state;
            st.persist_tick(changed);
        },
    );

    let mut stream_err: Option<StreamError> = None;
    let auto_next = {
        let mut st = shared_bg.lock().unwrap_or_else(|e| e.into_inner());
        if st.epoch != epoch {
            return;
        }
        st.active = None;
        match res {
            Ok(summary) if !summary.stopped_early && idx + 1 < st.queue.len() => {
                eprintln!(
                    "capstan-stream: track {} finished ({:.1}s / {}s), advancing to queue[{}]",
                    plan.track.id,
                    st.status.elapsed_s,
                    plan.track.duration_s,
                    idx + 1
                );
                Some(idx + 1)
            }
            Ok(summary) => {
                if !summary.stopped_early {
                    eprintln!(
                        "capstan-stream: track {} finished ({:.1}s / {}s), queue complete",
                        plan.track.id, st.status.elapsed_s, plan.track.duration_s
                    );
                }
                st.status = StreamStatus::idle(st.output_cfg.kind.as_str());
                st.persist();
                None
            }
            Err(e) => {
                eprintln!(
                    "capstan-stream: playback error on track {}: {e}",
                    plan.track.id
                );
                st.status.active = false;
                st.status.state = PlayState::Error;
                st.status.error = Some(crate::redact::public_error(&e.to_string()));
                st.persist();
                stream_err = Some(e);
                None
            }
        }
    };
    // A stream that died on connect / DNS / timeout marks the service offline (the lock is released here).
    if let Some(e) = stream_err
        && services::classify(&e) == Some(services::ServiceErrorCode::Network)
    {
        note_service_result(shared_bg, service, Some(&e));
    }

    if let Some(next_i) = auto_next {
        let _ = start_queue_index(shared_bg, next_i, true, 0);
    }
}

/// Seek the currently active stream to `position_s` seconds.
///
/// Validates seekability before interrupting active playback:
/// - DASH streams compute the target segment index and jump cleanly (re-sending the init segment).
/// - Progressive HTTP streams probe byte-range support and perform a Symphonia time seek.
/// - Non-seekable streams return `{ok: false, error: ...}` without disturbing current playback.
fn seek_active(shared: &Arc<Mutex<DaemonState>>, position_s: f64) -> DaemonReply {
    let (plan, target_s, was_paused, service, idx, duration_s, mut output_cfg, old_epoch) = {
        let st = shared.lock().unwrap_or_else(|e| e.into_inner());
        let Some(ref job) = st.active else {
            return DaemonReply {
                ok: false,
                status: st.status.clone(),
                error: Some("no active stream to seek".into()),
            };
        };
        let target_s = match validate_seek_position(position_s, st.status.duration_s) {
            Ok(v) => v,
            Err(msg) => {
                return DaemonReply {
                    ok: false,
                    status: st.status.clone(),
                    error: Some(msg),
                };
            }
        };
        let mut cfg = st.output_cfg.clone();
        cfg.dsee = st.settings.dsee;
        (
            job.plan.clone(),
            target_s,
            st.status.state == PlayState::Paused,
            st.queue_service,
            st.queue_index,
            st.status.duration_s,
            cfg,
            st.epoch,
        )
    };

    // Verify seekability outside the state lock so a non-seekable stream never interrupts playback.
    if target_s > 0.0 {
        match &plan.source {
            StreamSource::DashSegments {
                urls,
                timescale,
                segment_durations,
                ..
            } => {
                let media_count = urls.len().saturating_sub(1);
                if media_count == 0
                    || dash_seek_target(
                        media_count,
                        *timescale,
                        segment_durations,
                        duration_s,
                        target_s,
                    )
                    .is_none()
                {
                    return error_reply(shared, "active DASH stream is not seekable".into());
                }
            }
            StreamSource::DirectUrl { url, .. } => {
                match RangeHttpMediaSource::probe_seekable(url) {
                    Ok(Some(_)) => {}
                    Ok(None) => {
                        return error_reply(
                        shared,
                        "active stream is not seekable (server does not support HTTP byte ranges)".into(),
                    );
                    }
                    Err(e) => {
                        return error_reply(shared, format!("active stream is not seekable: {e}"));
                    }
                }
            }
        }
    }

    output_cfg.kbps_hint = kbps_for_quality(&plan.quality);
    let ctrl = PlaybackControl::new();
    if was_paused {
        ctrl.pause();
    }
    let ctrl_bg = ctrl.clone();

    let (new_epoch, status_snapshot) = {
        let mut st = shared.lock().unwrap_or_else(|e| e.into_inner());
        if st.epoch != old_epoch || st.active.is_none() {
            return DaemonReply {
                ok: false,
                status: st.status.clone(),
                error: Some("active track changed during seek".into()),
            };
        }
        st.epoch += 1;
        let new_epoch = st.epoch;
        if let Some(old_job) = st.active.take() {
            old_job.ctrl.stop();
        }
        st.status.elapsed_s = target_s;
        st.status.error = None;
        st.active = Some(ActiveJob {
            _epoch: new_epoch,
            ctrl,
            plan: plan.clone(),
        });
        st.persist();
        (new_epoch, st.status.clone())
    };

    let shared_bg = Arc::clone(shared);
    thread::spawn(move || {
        run_plan_playback(
            &shared_bg,
            new_epoch,
            service,
            idx,
            &plan,
            target_s,
            &output_cfg,
            ctrl_bg,
        );
    });

    DaemonReply {
        ok: true,
        status: status_snapshot,
        error: None,
    }
}

fn fail_service(
    shared: &Arc<Mutex<DaemonState>>,
    epoch: u64,
    service: ServiceId,
    e: StreamError,
) -> DaemonReply {
    note_service_result(shared, service, Some(&e));
    fail_play(shared, epoch, e.to_string())
}

fn fail_play(shared: &Arc<Mutex<DaemonState>>, epoch: u64, msg: String) -> DaemonReply {
    let msg = crate::redact::public_error(&msg);
    let mut st = shared.lock().unwrap_or_else(|e| e.into_inner());
    if st.epoch == epoch {
        st.status.active = false;
        st.status.state = PlayState::Error;
        st.status.error = Some(msg.clone());
        st.persist();
    }
    DaemonReply {
        ok: false,
        status: st.status.clone(),
        error: Some(msg),
    }
}

/// SIGTERM/SIGINT/SIGHUP: stop, close the DAC, drop the playback hold, leave an idle stream.json, exit 0.
fn spawn_signal_handler(shared: Arc<Mutex<DaemonState>>, sock: PathBuf) -> Result<()> {
    use signal_hook::consts::{SIGHUP, SIGINT, SIGTERM};
    let mut signals = signal_hook::iterator::Signals::new([SIGTERM, SIGINT, SIGHUP])?;
    thread::Builder::new()
        .name("signals".into())
        .spawn(move || {
            if let Some(sig) = signals.forever().next() {
                eprintln!("capstan-stream: signal {sig}, shutting down");
                let ctrl = {
                    let mut st = shared.lock().unwrap_or_else(|e| e.into_inner());
                    let c = st.active.as_ref().map(|j| j.ctrl.clone());
                    st.shutdown();
                    c
                };
                // Give the playback thread a moment to close the device cleanly.
                for _ in 0..20 {
                    if !ctrl.as_ref().is_some_and(|c| c.device_held()) {
                        break;
                    }
                    thread::sleep(Duration::from_millis(50));
                }
                let _ = fs::remove_file(&sock);
                std::process::exit(0);
            }
        })?;
    Ok(())
}

/// Stop any active (playing, buffering, or paused) stream when local MPD playback starts.
/// Returns true if a stream was stopped and persisted.
fn stop_for_local_mpd(st: &mut DaemonState) -> bool {
    if !(st.active.is_some() || st.status.active) {
        return false;
    }
    eprintln!("capstan-stream: local playback started (MPD play): stopping the stream");
    st.stop_active_quiet(false);
    st.status.error = Some("stopped: local playback started".into());
    st.persist();
    true
}

/// Step aside when local playback starts: wait in MPD `idle player` (no polling, no wakeups) and, if MPD goes to
/// "play" while capstan-stream is active (playing, buffering, or paused), stop streaming and clear stream.json so
/// MPD takes the DAC and the player/mini-player UI switches cleanly back to the local library.
fn spawn_mpd_watcher(shared: Arc<Mutex<DaemonState>>) {
    let addr = shared
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .output_cfg
        .mpd_addr
        .clone();
    let _ = thread::Builder::new()
        .name("mpd-watch".into())
        .spawn(move || {
            let mut backoff = 2u64;
            loop {
                let Some(mut m) = Mpd::connect(&addr) else {
                    thread::sleep(Duration::from_secs(backoff));
                    backoff = (backoff * 2).min(60);
                    continue;
                };
                backoff = 2;
                loop {
                    m.set_timeout(None);
                    if m.cmd("idle player").is_err() {
                        break;
                    }
                    m.set_timeout(Some(Duration::from_millis(800)));
                    let Some(state) = m.state() else { break };
                    if state != "play" {
                        continue;
                    }
                    let mut st = shared.lock().unwrap_or_else(|e| e.into_inner());
                    stop_for_local_mpd(&mut st);
                }
                thread::sleep(Duration::from_secs(1));
            }
        });
}

pub fn send_request(run_dir: &Path, req: &DaemonRequest) -> Result<DaemonReply> {
    let sock = socket_path(run_dir);
    let mut stream = UnixStream::connect(&sock).map_err(|e| {
        StreamError::Io(std::io::Error::new(
            e.kind(),
            format!("{}: {e}", sock.display()),
        ))
    })?;
    let mut payload = serde_json::to_string(req)?;
    payload.push('\n');
    stream.write_all(payload.as_bytes())?;
    let mut reader = BufReader::new(stream);
    let mut line = String::new();
    reader.read_line(&mut line)?;
    let reply: DaemonReply = serde_json::from_str(line.trim())?;
    Ok(reply)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hold_rule() {
        assert!(wants_hold(PlayState::Playing, true));
        assert!(wants_hold(PlayState::Buffering, false));
        assert!(
            wants_hold(PlayState::Paused, true),
            "pause grace: DAC still ours"
        );
        assert!(
            !wants_hold(PlayState::Paused, false),
            "grace over: device closed"
        );
        assert!(!wants_hold(PlayState::Stopped, false));
        assert!(!wants_hold(PlayState::Error, false));
    }

    #[test]
    fn status_json_carries_pid_and_no_spotify() {
        let s = StreamStatus::idle("auto");
        let v: serde_json::Value =
            serde_json::from_str(&serde_json::to_string(&s).unwrap()).unwrap();
        assert_eq!(v["pid"].as_u64().unwrap(), std::process::id() as u64);
        assert_eq!(v["device_held"], serde_json::Value::Bool(false));
        assert!(serde_json::from_str::<ServiceId>("\"spotify\"").is_err());
        assert_eq!(ServiceId::Qobuz.label(), "QOBUZ");
    }

    fn test_dir(tag: &str) -> PathBuf {
        let n = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let d = std::env::temp_dir().join(format!(
            "capstan-stream-daemon-test-{tag}-{}-{n}",
            std::process::id()
        ));
        fs::create_dir_all(d.join("cfg")).unwrap();
        fs::create_dir_all(d.join("run")).unwrap();
        fs::create_dir_all(d.join("playback.d")).unwrap();
        d
    }

    fn test_state(d: &Path) -> Arc<Mutex<DaemonState>> {
        let run = d.join("run");
        let shared = Arc::new(Mutex::new(DaemonState {
            epoch: 0,
            status: StreamStatus::idle("null"),
            active: None,
            queue_service: ServiceId::Tidal,
            queue_quality: AudioQuality::HiRes,
            queue: Vec::new(),
            queue_meta: Vec::new(),
            queue_index: 0,
            status_file: status_path(&run),
            run_dir: run,
            output_cfg: OutputConfig::default(),
            config_dir: Some(d.join("cfg")),
            hold: PlaybackHold::new(d.join("playback.d")),
            last_write: None,
            health: std::collections::BTreeMap::new(),
            published: Snapshot::new(),
            services_rev: 0,
            settings: settings::load(&d.join("state")),
            names: account::load_names(&d.join("state")),
            settings_dir: d.join("state"),
            settings_rev: 1,
            logins: std::collections::BTreeMap::new(),
            login_gen: 0,
            name_fetch_at: std::collections::BTreeMap::new(),
            account_rev: 1,
            persist_log: Vec::new(),
        }));
        refresh_services(&shared);
        shared
    }

    /// One request over a real unix socket pair through handle_client, as the UI sends it.
    fn ask(shared: &Arc<Mutex<DaemonState>>, line: &str) -> (serde_json::Value, Duration) {
        let (mut ui, daemon) = UnixStream::pair().unwrap();
        let st = Arc::clone(shared);
        let t0 = std::time::Instant::now();
        let h = thread::spawn(move || handle_client(daemon, st));
        ui.write_all(line.as_bytes()).unwrap();
        let mut out = String::new();
        BufReader::new(&mut ui).read_line(&mut out).unwrap();
        let took = t0.elapsed();
        h.join().unwrap();
        (serde_json::from_str(out.trim()).unwrap(), took)
    }

    fn rev_in_stream_json(d: &Path) -> u64 {
        let v: serde_json::Value =
            serde_json::from_str(&fs::read_to_string(d.join("run/stream.json")).unwrap()).unwrap();
        v["services_rev"].as_u64().unwrap()
    }

    #[test]
    fn stream_json_error_has_no_country_code() {
        let d = test_dir("redact");
        let shared = test_state(&d);
        let epoch = shared.lock().unwrap().epoch;
        let e = StreamError::Http(
            "TIDAL v1 track lookup failed: https://api.tidal.com/v1/tracks/1?countryCode=PT: Dns Failed: no host \
             {\"countryCode\":\"PT\",\"userMessage\":\"x\"}"
                .into(),
        );
        let reply = fail_service(&shared, epoch, ServiceId::Tidal, e);
        let on_disk = fs::read_to_string(d.join("run/stream.json")).unwrap();
        let v: serde_json::Value = serde_json::from_str(&on_disk).unwrap();
        let err = v["error"].as_str().unwrap();
        assert!(err.starts_with("HTTP error: TIDAL v1 track lookup failed: https://api.tidal.com/v1/tracks/1: Dns Failed"), "{err}");
        for text in [
            on_disk.as_str(),
            reply.error.as_deref().unwrap(),
            reply.status.error.as_deref().unwrap(),
        ] {
            assert!(!text.to_ascii_lowercase().contains("countrycode"), "{text}");
            assert!(!text.contains("\"PT\""), "{text}");
        }
        // Any other writer (the CLI's one-shot play) is trimmed too.
        let mut s = StreamStatus::idle("null");
        s.error = Some("x https://h/p?countryCode=US&a=1 y".into());
        let f = d.join("run/other.json");
        write_status_atomic(&f, &s).unwrap();
        let v: serde_json::Value = serde_json::from_str(&fs::read_to_string(&f).unwrap()).unwrap();
        assert_eq!(v["error"], "x https://h/p y");
        let _ = fs::remove_dir_all(&d);
    }

    #[test]
    fn services_call_reports_sign_in_without_secrets() {
        let d = test_dir("svc");
        let shared = test_state(&d);
        let (v, took) = ask(&shared, "{\"cmd\":\"services\"}\n");
        assert_eq!(v["ok"], true);
        assert_eq!(v["services"]["tidal"]["signed_in"], false);
        assert_eq!(v["services"]["qobuz"]["signed_in"], false);
        assert_eq!(v["services_rev"], 1, "start-up publishes rev 1");
        assert!(took < Duration::from_millis(50), "answered in {took:?}");

        fs::write(
            d.join("cfg/tidal-session.json"),
            r#"{"access_token":"FAKE-ACCESS","refresh_token":"FAKE-REFRESH","user_id":123456789,"country_code":"PT","token_type":"Bearer","expires_at":0}"#,
        )
        .unwrap();
        let (v, _) = ask(&shared, "{\"cmd\":\"services\"}\n");
        let text = v.to_string();
        assert_eq!(
            v["services"]["tidal"],
            serde_json::json!({"signed_in": true, "offline": false, "error": null})
        );
        assert_eq!(v["services"]["qobuz"]["signed_in"], false);
        assert_eq!(
            v["services_rev"], 2,
            "sign-in noticed at request time bumps the rev"
        );
        assert_eq!(
            rev_in_stream_json(&d),
            2,
            "stream.json carries services_rev"
        );
        for leak in ["FAKE", "123456789", "\"PT\"", "Bearer", "session", "cfg"] {
            assert!(!text.contains(leak), "services reply leaks {leak}: {text}");
        }
        // Unchanged state: same rev, no rewrite needed.
        let (v, _) = ask(&shared, "{\"cmd\":\"services\"}\n");
        assert_eq!(v["services_rev"], 2);
        let _ = fs::remove_dir_all(&d);
    }

    #[test]
    fn cli_login_reload_bumps_rev_and_logout_too() {
        let d = test_dir("reload");
        let shared = test_state(&d);
        fs::write(
            d.join("cfg/qobuz-session.json"),
            r#"{"user_auth_token":"FAKE-Q","user_id":5,"country_code":"PT"}"#,
        )
        .unwrap();
        let (v, _) = ask(&shared, "{\"cmd\":\"reload_sessions\"}\n");
        assert_eq!(v["ok"], true);
        assert_eq!(v["status"]["services_rev"], 2);
        assert_eq!(rev_in_stream_json(&d), 2);
        // notify_sessions_changed is what the login CLI calls: a no-op without a daemon, never an error.
        notify_sessions_changed(&d.join("nonexistent-run"));
        fs::remove_file(d.join("cfg/qobuz-session.json")).unwrap();
        let (v, _) = ask(&shared, "{\"cmd\":\"services\"}\n");
        assert_eq!(v["services"]["qobuz"]["signed_in"], false);
        assert_eq!(v["services_rev"], 3, "sign-out bumps too");
        let _ = fs::remove_dir_all(&d);
    }

    #[test]
    fn offline_and_auth_expired_from_service_calls() {
        let d = test_dir("health");
        let shared = test_state(&d);
        fs::write(
            d.join("cfg/tidal-session.json"),
            r#"{"access_token":"FAKE"}"#,
        )
        .unwrap();
        fs::write(
            d.join("cfg/qobuz-session.json"),
            r#"{"user_auth_token":"FAKE-Q"}"#,
        )
        .unwrap();
        refresh_services(&shared);
        let net = StreamError::Http(
            "https://api.tidal.example/v1/x: Dns Failed: no such host api.tidal.example".into(),
        );
        note_service_result(&shared, ServiceId::Tidal, Some(&net));
        let (v, _) = ask(&shared, "{\"cmd\":\"services\"}\n");
        assert_eq!(
            v["services"]["tidal"],
            serde_json::json!({"signed_in": true, "offline": true, "error": "network"})
        );
        assert_eq!(
            v["services"]["qobuz"]["offline"], false,
            "one service offline, the other not"
        );
        assert!(!v.to_string().contains("tidal.example"), "no upstream text");
        let rev_off = v["services_rev"].as_u64().unwrap();
        assert_eq!(rev_in_stream_json(&d), rev_off);
        note_service_result(&shared, ServiceId::Tidal, None);
        let (v, _) = ask(&shared, "{\"cmd\":\"services\"}\n");
        assert_eq!(
            v["services"]["tidal"]["offline"], false,
            "cleared on the next success"
        );
        assert_eq!(v["services_rev"].as_u64().unwrap(), rev_off + 1);
        let auth = StreamError::Auth(
            "token refresh failed: HTTP 400: {\"error\":\"invalid_grant\",\"sub\":\"user 42\"}"
                .into(),
        );
        note_service_result(&shared, ServiceId::Qobuz, Some(&auth));
        let (v, _) = ask(&shared, "{\"cmd\":\"services\"}\n");
        assert_eq!(
            v["services"]["qobuz"],
            serde_json::json!({"signed_in": false, "offline": false, "error": "auth_expired"})
        );
        assert!(!v.to_string().contains("invalid_grant"));
        let _ = fs::remove_dir_all(&d);
    }

    #[test]
    fn unknown_cmd_still_answers_and_status_unchanged() {
        let d = test_dir("compat");
        let shared = test_state(&d);
        let (v, _) = ask(&shared, "{\"cmd\":\"status\"}\n");
        assert_eq!(v["ok"], true);
        assert_eq!(v["status"]["services_rev"], 1);
        let (v, _) = ask(&shared, "{\"cmd\":\"bogus\"}\n");
        assert_eq!(v["ok"], false);
        let _ = fs::remove_dir_all(&d);
    }

    #[test]
    fn settings_get_set_persist_and_bump_rev() {
        let d = test_dir("settings");
        let shared = test_state(&d);
        let (v, took) = ask(&shared, "{\"cmd\":\"get_settings\"}\n");
        assert_eq!(
            v,
            serde_json::json!({"ok": true, "settings": {"dsee": false, "quality": {"tidal": "hi_res", "qobuz": "hi_res"}}, "settings_rev": 1}),
            "off by default"
        );
        assert!(took < Duration::from_millis(50), "answered in {took:?}");
        assert!(
            !d.join("state/settings.json").exists(),
            "nothing written until a change"
        );

        let (v, _) = ask(&shared, "{\"cmd\":\"set_settings\",\"dsee\":true}\n");
        assert_eq!(
            v,
            serde_json::json!({"ok": true, "settings": {"dsee": true, "quality": {"tidal": "hi_res", "qobuz": "hi_res"}}, "settings_rev": 2})
        );
        let saved: serde_json::Value =
            serde_json::from_str(&fs::read_to_string(d.join("state/settings.json")).unwrap())
                .unwrap();
        assert_eq!(
            saved,
            serde_json::json!({"dsee": true, "quality": {"tidal": "hi_res", "qobuz": "hi_res"}})
        );
        let sj: serde_json::Value =
            serde_json::from_str(&fs::read_to_string(d.join("run/stream.json")).unwrap()).unwrap();
        assert_eq!(sj["settings_rev"], 2, "stream.json carries settings_rev");
        assert_eq!(sj["dsee_active"], false, "nothing playing");
        assert!(
            !d.join("cfg/settings.json").exists(),
            "never in the config (sessions) directory"
        );

        // same value again: no change, same rev; a set without keys is a no-op too
        let (v, _) = ask(&shared, "{\"cmd\":\"set_settings\",\"dsee\":true}\n");
        assert_eq!(v["settings_rev"], 2);
        let (v, _) = ask(&shared, "{\"cmd\":\"set_settings\"}\n");
        assert_eq!(
            (v["ok"].clone(), v["settings_rev"].clone()),
            (serde_json::json!(true), serde_json::json!(2))
        );
        // a wrong type is refused and changes nothing
        let (v, _) = ask(&shared, "{\"cmd\":\"set_settings\",\"dsee\":\"yes\"}\n");
        assert_eq!(v["ok"], false);
        let (v, _) = ask(&shared, "{\"cmd\":\"get_settings\"}\n");
        assert_eq!(v["settings"]["dsee"], true);

        // a new daemon (a restart) loads the saved value
        let again = test_state(&d);
        let (v, _) = ask(&again, "{\"cmd\":\"get_settings\"}\n");
        assert_eq!(v["settings"]["dsee"], true);
        let (v, _) = ask(&again, "{\"cmd\":\"set_settings\",\"dsee\":false}\n");
        assert_eq!(v["settings"]["dsee"], false);
        let _ = fs::remove_dir_all(&d);
    }

    #[test]
    fn settings_save_failure_keeps_the_old_value() {
        let d = test_dir("settings-ro");
        let shared = test_state(&d);
        fs::write(d.join("state"), "a file where the directory should be").unwrap();
        let (v, _) = ask(&shared, "{\"cmd\":\"set_settings\",\"dsee\":true}\n");
        assert_eq!(v["ok"], false);
        assert!(
            v["error"]
                .as_str()
                .unwrap()
                .starts_with("settings not saved")
        );
        let (v, _) = ask(&shared, "{\"cmd\":\"get_settings\"}\n");
        assert_eq!(
            (v["settings"]["dsee"].clone(), v["settings_rev"].clone()),
            (serde_json::json!(false), serde_json::json!(1))
        );
        let _ = fs::remove_dir_all(&d);
    }

    #[test]
    fn quality_setting_is_the_play_default() {
        let d = test_dir("quality");
        let shared = test_state(&d);
        let (v, _) = ask(
            &shared,
            "{\"cmd\":\"set_settings\",\"quality\":{\"qobuz\":\"lossy\"}}\n",
        );
        assert_eq!(
            v["settings"]["quality"],
            serde_json::json!({"tidal": "hi_res", "qobuz": "lossy"})
        );
        assert_eq!(v["settings"]["dsee"], false, "other keys untouched");
        assert_eq!(v["settings_rev"], 2);
        let (v, _) = ask(
            &shared,
            "{\"cmd\":\"set_settings\",\"quality\":{\"tidal\":\"cd\"},\"dsee\":true}\n",
        );
        assert_eq!(
            v["settings"],
            serde_json::json!({"dsee": true, "quality": {"tidal": "cd", "qobuz": "lossy"}})
        );
        for bad in [
            r#"{"quality":{"tidal":"ultra"}}"#,
            r#"{"quality":{"spotify":"cd"}}"#,
            r#"{"quality":"cd"}"#,
        ] {
            let line = format!("{{\"cmd\":\"set_settings\",{}\n", &bad[1..]);
            let (v, _) = ask(&shared, &line);
            assert_eq!(v["ok"], false, "{bad}");
            assert!(
                v["error"].as_str().unwrap().starts_with("invalid request"),
                "same error shape"
            );
        }
        let (v, _) = ask(&shared, "{\"cmd\":\"get_settings\"}\n");
        assert_eq!(
            v["settings"]["quality"],
            serde_json::json!({"tidal": "cd", "qobuz": "lossy"}),
            "refused sets change nothing"
        );
        // play without a quality: the service's setting (no app config here, so the play itself fails fast)
        ask(
            &shared,
            "{\"cmd\":\"play\",\"service\":\"qobuz\",\"track_id\":\"1\"}\n",
        );
        assert_eq!(shared.lock().unwrap().queue_quality, AudioQuality::High);
        ask(
            &shared,
            "{\"cmd\":\"play_queue\",\"service\":\"tidal\",\"track_ids\":[\"1\"]}\n",
        );
        assert_eq!(shared.lock().unwrap().queue_quality, AudioQuality::Lossless);
        ask(
            &shared,
            "{\"cmd\":\"play\",\"service\":\"tidal\",\"track_id\":\"1\",\"quality\":\"hi-res\"}\n",
        );
        assert_eq!(
            shared.lock().unwrap().queue_quality,
            AudioQuality::HiRes,
            "an explicit quality still wins"
        );
        let again = test_state(&d);
        let (v, _) = ask(&again, "{\"cmd\":\"get_settings\"}\n");
        assert_eq!(
            v["settings"]["quality"]["tidal"], "cd",
            "saved across a restart"
        );
        let _ = fs::remove_dir_all(&d);
    }

    // ---- Account / login tests: fake app configs in temp dirs, a local mock HTTP server. ------------------------

    type Handler = Arc<dyn Fn(&str, &str) -> (u16, String) + Send + Sync>;

    /// A tiny HTTP/1.1 server on 127.0.0.1: `handler(path, body) -> (status, json body)`. Records every body.
    fn mock_http(handler: Handler) -> (String, Arc<Mutex<Vec<String>>>) {
        use std::net::TcpListener;
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let seen = Arc::new(Mutex::new(Vec::new()));
        let seen_srv = Arc::clone(&seen);
        thread::spawn(move || {
            for conn in listener.incoming() {
                let Ok(mut sock) = conn else { continue };
                let mut reader = BufReader::new(sock.try_clone().unwrap());
                let mut req = String::new();
                if reader.read_line(&mut req).unwrap_or(0) == 0 {
                    continue;
                }
                let mut len = 0usize;
                loop {
                    let mut h = String::new();
                    if reader.read_line(&mut h).unwrap_or(0) == 0 || h == "\r\n" {
                        break;
                    }
                    if let Some(v) = h.to_ascii_lowercase().strip_prefix("content-length:") {
                        len = v.trim().parse().unwrap_or(0);
                    }
                }
                let mut body = vec![0u8; len];
                let _ = reader.read_exact(&mut body);
                let body = String::from_utf8_lossy(&body).into_owned();
                let path = req.split_whitespace().nth(1).unwrap_or("/").to_string();
                seen_srv.lock().unwrap().push(format!("{path} {body}"));
                let (code, out) = handler(&path, &body);
                let reason = if code == 200 { "OK" } else { "Error" };
                let _ = write!(
                    sock,
                    "HTTP/1.1 {code} {reason}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{out}",
                    out.len()
                );
            }
        });
        (base, seen)
    }

    fn fake_tidal_toml(d: &Path, base: &str, mode: &str) {
        fs::write(
            d.join("cfg/tidal.toml"),
            format!(
                "client_id = \"FAKE-client\"\nclient_secret = \"FAKE-app-secret\"\napi_mode = \"{mode}\"\n\
                 redirect_uri = \"http://127.0.0.1:1/cb\"\nlogin_base = \"{base}/login\"\nauth_base = \"{base}/oauth2\"\n\
                 api_base = \"{base}/v1\"\nopenapi_base = \"{base}/v2\"\n"
            ),
        )
        .unwrap();
    }

    fn fake_qobuz_toml(d: &Path, base: &str) {
        fs::write(
            d.join("cfg/qobuz.toml"),
            format!(
                "app_id = \"FAKE-app\"\napp_secret = \"FAKE-qsecret\"\napi_base = \"{base}\"\n"
            ),
        )
        .unwrap();
    }

    /// Ask `account` until `pred` holds (or panic after 15 s).
    fn wait_account(
        shared: &Arc<Mutex<DaemonState>>,
        pred: impl Fn(&serde_json::Value) -> bool,
    ) -> serde_json::Value {
        let t0 = std::time::Instant::now();
        loop {
            let (v, _) = ask(shared, "{\"cmd\":\"account\"}\n");
            if pred(&v) {
                return v;
            }
            assert!(
                t0.elapsed() < Duration::from_secs(15),
                "timed out; last reply {v}"
            );
            thread::sleep(Duration::from_millis(50));
        }
    }

    fn assert_no_secrets(text: &str) {
        for leak in [
            "FAKE",
            "tok-",
            "ref-",
            "dev-code",
            "Bearer",
            "client",
            "secret",
            "77",
            "cfg",
            "session.json",
            "5f4dcc3b",
        ] {
            assert!(!text.contains(leak), "reply leaks {leak}: {text}");
        }
    }

    #[test]
    fn account_without_sessions() {
        let d = test_dir("acct");
        let shared = test_state(&d);
        let (v, took) = ask(&shared, "{\"cmd\":\"account\"}\n");
        let off = serde_json::json!({"signed_in": false, "offline": false, "error": null, "display_name": null, "login": null});
        assert_eq!(
            v,
            serde_json::json!({"ok": true, "accounts": {"tidal": off, "qobuz": off}, "services_rev": 1, "account_rev": 1})
        );
        assert!(took < Duration::from_millis(200), "answered in {took:?}");
        let (s, _) = ask(&shared, "{\"cmd\":\"login_status\"}\n");
        assert_eq!(s, v, "login_status is the same reply");
        let _ = fs::remove_dir_all(&d);
    }

    #[test]
    fn tidal_device_login_end_to_end() {
        let d = test_dir("tdl");
        let polls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let p = Arc::clone(&polls);
        let (base, seen) = mock_http(Arc::new(move |path: &str, _body: &str| {
            if path.starts_with("/oauth2/device_authorization") {
                (200, r#"{"deviceCode":"dev-code-FAKE","userCode":"ABCDE","verificationUri":"link.tidal.example","verificationUriComplete":"link.tidal.example/ABCDE","expiresIn":300,"interval":1}"#.into())
            } else if path.starts_with("/oauth2/token") {
                if p.fetch_add(1, std::sync::atomic::Ordering::SeqCst) == 0 {
                    (400, r#"{"error":"authorization_pending"}"#.into())
                } else {
                    (200, r#"{"access_token":"tok-FAKE","refresh_token":"ref-FAKE","token_type":"Bearer","expires_in":3600,"user":{"userId":77,"countryCode":"US"}}"#.into())
                }
            } else if path.starts_with("/v1/users/77") {
                (
                    200,
                    r#"{"id":77,"username":"listener@example.com","firstName":"Alex"}"#.into(),
                )
            } else {
                (404, "{}".into())
            }
        }));
        fake_tidal_toml(&d, &base, "v1");
        let shared = test_state(&d);
        let (v, _) = ask(&shared, "{\"cmd\":\"login_start\",\"service\":\"tidal\"}\n");
        assert_eq!(v["ok"], true);
        assert!(
            v["accounts"]["tidal"]["login"]["state"] == "starting"
                || v["accounts"]["tidal"]["login"]["state"] == "waiting"
        );
        let v = wait_account(&shared, |v| {
            v["accounts"]["tidal"]["login"]["state"] != "starting"
        });
        let login = &v["accounts"]["tidal"]["login"];
        if login["state"] == "waiting" {
            assert_eq!(login["user_code"], "ABCDE");
            assert_eq!(login["verification_uri"], "link.tidal.example");
            assert_eq!(
                login["verification_uri_complete"],
                "link.tidal.example/ABCDE"
            );
            assert!(login["expires_in"].as_u64().unwrap() > 290);
            assert_no_secrets(&v.to_string());
        }
        // a second start while one runs: same login, not a new one
        let (again, _) = ask(&shared, "{\"cmd\":\"login_start\",\"service\":\"tidal\"}\n");
        assert_eq!(again["ok"], true);
        let v = wait_account(&shared, |v| {
            v["accounts"]["tidal"]["display_name"].is_string()
        });
        assert_eq!(v["accounts"]["tidal"]["signed_in"], true);
        assert_eq!(
            v["accounts"]["tidal"]["display_name"],
            "listener@example.com"
        );
        assert_eq!(
            v["accounts"]["tidal"]["login"],
            serde_json::json!({"state": "signed_in"})
        );
        assert_eq!(v["accounts"]["qobuz"]["signed_in"], false);
        assert_no_secrets(&v.to_string());
        assert_eq!(
            seen.lock()
                .unwrap()
                .iter()
                .filter(|r| r.starts_with("/oauth2/device_authorization"))
                .count(),
            1
        );
        let mode = |p: &Path| fs::metadata(p).unwrap().permissions().mode() & 0o777;
        assert_eq!(
            mode(&d.join("cfg/tidal-session.json")),
            0o600,
            "the daemon saved its own session"
        );
        assert_eq!(mode(&d.join("state/accounts.json")), 0o600);
        let names = fs::read_to_string(d.join("state/accounts.json")).unwrap();
        assert!(
            !names.contains("tok-") && !names.contains("ref-"),
            "the name cache holds no token"
        );
        let sj: serde_json::Value =
            serde_json::from_str(&fs::read_to_string(d.join("run/stream.json")).unwrap()).unwrap();
        assert_eq!(
            sj["account_rev"], v["account_rev"],
            "stream.json carries account_rev"
        );
        assert!(v["account_rev"].as_u64().unwrap() > 1);
        assert_eq!(v["services_rev"], 2, "the sign-in bumped services_rev");

        // sign out: session and cached name gone, services_rev bumps
        let (v, _) = ask(&shared, "{\"cmd\":\"logout\",\"service\":\"tidal\"}\n");
        assert_eq!(v["ok"], true);
        assert_eq!(
            v["accounts"]["tidal"],
            serde_json::json!({"signed_in": false, "offline": false, "error": null, "display_name": null, "login": null})
        );
        assert_eq!(v["services_rev"], 3);
        assert!(!d.join("cfg/tidal-session.json").exists());
        assert!(
            !fs::read_to_string(d.join("state/accounts.json"))
                .unwrap()
                .contains("listener")
        );
        let (v, _) = ask(&shared, "{\"cmd\":\"logout\",\"service\":\"tidal\"}\n");
        assert_eq!(v["ok"], true, "signing out twice is fine");
        let _ = fs::remove_dir_all(&d);
    }

    #[test]
    fn tidal_login_cancel_expire_and_unsupported_configs() {
        let d = test_dir("tdl2");
        let expire = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let e = Arc::clone(&expire);
        let (base, _) = mock_http(Arc::new(move |path: &str, _b: &str| {
            if path.starts_with("/oauth2/device_authorization") {
                (200, r#"{"deviceCode":"dev-code-FAKE","userCode":"WXYZ","verificationUri":"link.tidal.example","verificationUriComplete":"link.tidal.example/WXYZ","expiresIn":300,"interval":1}"#.into())
            } else if e.load(std::sync::atomic::Ordering::SeqCst) {
                (
                    400,
                    r#"{"error":"expired_token","sub":"FAKE upstream text"}"#.into(),
                )
            } else {
                (400, r#"{"error":"authorization_pending"}"#.into())
            }
        }));
        let shared = test_state(&d);
        // no app config at all
        let (v, _) = ask(&shared, "{\"cmd\":\"login_start\",\"service\":\"tidal\"}\n");
        assert_eq!(v["ok"], false);
        assert!(v["error"].as_str().unwrap().contains("(config)"));
        assert!(v["status"].is_object(), "the usual error shape");
        assert_no_secrets(&v.to_string());
        // a browser (PKCE) app config: refused with a reason
        fake_tidal_toml(&d, &base, "v2");
        let (v, _) = ask(&shared, "{\"cmd\":\"login_start\",\"service\":\"tidal\"}\n");
        assert_eq!(v["ok"], false);
        assert!(v["error"].as_str().unwrap().contains("browser"));
        // device-code config: start, then cancel
        fake_tidal_toml(&d, &base, "v1");
        ask(&shared, "{\"cmd\":\"login_start\",\"service\":\"tidal\"}\n");
        wait_account(&shared, |v| {
            v["accounts"]["tidal"]["login"]["state"] == "waiting"
        });
        let (v, _) = ask(
            &shared,
            "{\"cmd\":\"login_cancel\",\"service\":\"tidal\"}\n",
        );
        assert_eq!(
            v["accounts"]["tidal"]["login"],
            serde_json::json!({"state": "cancelled"})
        );
        thread::sleep(Duration::from_millis(1300));
        let (v, _) = ask(&shared, "{\"cmd\":\"account\"}\n");
        assert_eq!(
            v["accounts"]["tidal"]["login"]["state"], "cancelled",
            "the worker stopped"
        );
        assert!(!d.join("cfg/tidal-session.json").exists());
        // start again; the code expires upstream
        ask(&shared, "{\"cmd\":\"login_start\",\"service\":\"tidal\"}\n");
        wait_account(&shared, |v| {
            v["accounts"]["tidal"]["login"]["user_code"] == "WXYZ"
        });
        expire.store(true, std::sync::atomic::Ordering::SeqCst);
        let v = wait_account(&shared, |v| {
            v["accounts"]["tidal"]["login"]["state"] == "failed"
        });
        assert_eq!(
            v["accounts"]["tidal"]["login"],
            serde_json::json!({"state": "failed", "error": "expired"})
        );
        assert_eq!(v["accounts"]["tidal"]["signed_in"], false);
        assert_no_secrets(&v.to_string());
        let _ = fs::remove_dir_all(&d);
    }

    #[test]
    fn qobuz_login_takes_an_md5_never_a_password() {
        let d = test_dir("qdl");
        let pw_md5 = crate::qobuz::md5_hex(b"password");
        let pw_md5_upper = pw_md5.to_ascii_uppercase();
        let expected_pair = format!("password={pw_md5}");
        let (base, seen) = mock_http(Arc::new(move |path: &str, body: &str| {
            if path.starts_with("/user/login") {
                if body.contains(&expected_pair) {
                    (200, r#"{"user_auth_token":"tok-FAKE-Q","user":{"id":77,"country_code":"US","display_name":"Alex Q","email":"r@example.com","credential":{"label":"Studio"}}}"#.into())
                } else {
                    (
                        401,
                        r#"{"status":"error","message":"FAKE invalid credentials"}"#.into(),
                    )
                }
            } else {
                (404, "{}".into())
            }
        }));
        fake_qobuz_toml(&d, &base);
        let shared = test_state(&d);
        // a clear password is refused, and never echoed
        let (v, _) = ask(
            &shared,
            "{\"cmd\":\"login_start\",\"service\":\"qobuz\",\"email\":\"r@example.com\",\"password\":\"FAKE-clear\"}\n",
        );
        assert_eq!(v["ok"], false);
        assert!(v["error"].as_str().unwrap().contains("password_md5"));
        let (v, _) = ask(
            &shared,
            "{\"cmd\":\"login_start\",\"service\":\"qobuz\",\"email\":\"r@example.com\",\"password_md5\":\"FAKE-clear\"}\n",
        );
        assert_eq!(v["ok"], false, "not an md5");
        let (v, _) = ask(
            &shared,
            "{\"cmd\":\"login_start\",\"service\":\"qobuz\",\"email\":7,\"password_md5\":\"FAKE-clear\"}\n",
        );
        assert_eq!(
            v["error"], "invalid request",
            "a malformed login line gets no serde detail"
        );
        let no_email = format!(
            "{{\"cmd\":\"login_start\",\"service\":\"qobuz\",\"password_md5\":\"{pw_md5}\"}}\n"
        );
        let (v, _) = ask(&shared, &no_email);
        assert_eq!(v["error"], "qobuz: email is required");
        assert!(!v.to_string().contains("FAKE-clear") && !v.to_string().contains(&pw_md5));
        assert!(seen.lock().unwrap().is_empty(), "nothing went upstream yet");

        // wrong password: failed / auth, no upstream text
        let bad = "{\"cmd\":\"login_start\",\"service\":\"qobuz\",\"email\":\"r@example.com\",\"password_md5\":\"00000000000000000000000000000000\"}\n";
        let (v, _) = ask(&shared, bad);
        assert_eq!(v["ok"], true);
        let v = wait_account(&shared, |v| {
            v["accounts"]["qobuz"]["login"]["state"] == "failed"
        });
        assert_eq!(
            v["accounts"]["qobuz"]["login"],
            serde_json::json!({"state": "failed", "error": "auth"})
        );
        assert!(!v.to_string().contains("invalid credentials"));
        // right one
        let good = format!(
            "{{\"cmd\":\"login_start\",\"service\":\"qobuz\",\"email\":\"R@example.com \",\"password_md5\":\"{pw_md5_upper}\"}}\n"
        );
        let (v, _) = ask(&shared, &good);
        assert_eq!(v["ok"], true);
        assert_no_secrets(&v.to_string());
        let v = wait_account(&shared, |v| {
            v["accounts"]["qobuz"]["login"]["state"] == "signed_in"
        });
        assert_eq!(v["accounts"]["qobuz"]["signed_in"], true);
        assert_eq!(v["accounts"]["qobuz"]["display_name"], "Alex Q");
        assert_no_secrets(&v.to_string());
        let sent = seen.lock().unwrap().last().cloned().unwrap();
        assert!(
            sent.contains("email=r%40example.com"),
            "trimmed, lower-cased: {sent}"
        );
        let sess = fs::read_to_string(d.join("cfg/qobuz-session.json")).unwrap();
        assert!(!sess.contains(&pw_md5), "the md5 is not stored");
        assert!(
            !fs::read_to_string(d.join("state/accounts.json"))
                .unwrap()
                .contains(&pw_md5)
        );
        // a restart keeps the name (cache matches the session file)
        let again = test_state(&d);
        let (v, _) = ask(&again, "{\"cmd\":\"account\"}\n");
        assert_eq!(v["accounts"]["qobuz"]["display_name"], "Alex Q");
        assert!(v["accounts"]["qobuz"]["login"].is_null());
        let (v, _) = ask(&again, "{\"cmd\":\"logout\",\"service\":\"qobuz\"}\n");
        assert_eq!(v["accounts"]["qobuz"]["signed_in"], false);
        assert!(!d.join("cfg/qobuz-session.json").exists());
        let _ = fs::remove_dir_all(&d);
    }

    #[test]
    fn name_is_fetched_for_a_cli_login() {
        let d = test_dir("lazy");
        let (base, _) = mock_http(Arc::new(|path: &str, _b: &str| {
            if path.starts_with("/v1/users/5") {
                (
                    200,
                    r#"{"id":5,"username":"","firstName":"Ana","lastName":"Silva"}"#.into(),
                )
            } else {
                (404, "{}".into())
            }
        }));
        fake_tidal_toml(&d, &base, "v1");
        let far = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs()
            + 3600;
        fs::write(
            d.join("cfg/tidal-session.json"),
            format!(r#"{{"access_token":"FAKE-A","refresh_token":"FAKE-R","token_type":"Bearer","expires_at":{far},"user_id":5,"country_code":"US","api_mode":"v1"}}"#),
        )
        .unwrap();
        let shared = test_state(&d);
        let (v, _) = ask(&shared, "{\"cmd\":\"account\"}\n");
        assert_eq!(v["accounts"]["tidal"]["signed_in"], true);
        let rev0 = v["account_rev"].as_u64().unwrap();
        let v = wait_account(&shared, |v| {
            v["accounts"]["tidal"]["display_name"].is_string()
        });
        assert_eq!(v["accounts"]["tidal"]["display_name"], "Ana Silva");
        assert!(
            v["account_rev"].as_u64().unwrap() > rev0,
            "the name's arrival bumps account_rev"
        );
        assert_no_secrets(&v.to_string());
        // the session file is rewritten (a token refresh): the name stays visible while it is re-checked
        thread::sleep(Duration::from_millis(20));
        let sess = fs::read_to_string(d.join("cfg/tidal-session.json")).unwrap();
        fs::write(
            d.join("cfg/tidal-session.json"),
            sess.replace("FAKE-A", "FAKE-A2"),
        )
        .unwrap();
        let (v, _) = ask(&shared, "{\"cmd\":\"account\"}\n");
        assert_eq!(v["accounts"]["tidal"]["display_name"], "Ana Silva");
        let tag_now =
            account::session_tag(&services::probe_session(&d.join("cfg"), ServiceId::Tidal))
                .unwrap();
        let t0 = std::time::Instant::now();
        while account::load_names(&d.join("state"))
            .get("tidal")
            .map(|e| e.session.clone())
            != Some(tag_now.clone())
        {
            assert!(
                t0.elapsed() < Duration::from_secs(10),
                "name re-stored for the new session file"
            );
            thread::sleep(Duration::from_millis(50));
        }
        let _ = fs::remove_dir_all(&d);
    }

    #[test]
    fn lossy_bitrate_from_quality_labels() {
        assert_eq!(kbps_for_quality("HIGH"), Some(320));
        assert_eq!(kbps_for_quality("AACLC"), Some(320));
        assert_eq!(kbps_for_quality("LOW"), Some(96));
        assert_eq!(kbps_for_quality("HEAACV1"), Some(96));
        assert_eq!(kbps_for_quality("MP3_320"), Some(320));
        assert_eq!(kbps_for_quality("MP3_320_PREVIEW"), Some(320));
        for q in [
            "LOSSLESS",
            "HI_RES",
            "HI_RES_LOSSLESS",
            "FLAC",
            "FLAC_HIRES",
            "HI_RES_96",
            "",
        ] {
            assert_eq!(kbps_for_quality(q), None, "{q}");
        }
    }

    #[test]
    fn runtime_dir_is_own_space() {
        // SAFETY: test-local env use.
        unsafe {
            std::env::remove_var("CAPSTAN_STREAM_RUN_DIR");
            std::env::set_var("XDG_RUNTIME_DIR", "/run/user/1000");
        }
        assert_eq!(
            runtime_dir(),
            PathBuf::from("/run/user/1000/capstan-stream")
        );
    }

    #[test]
    fn browse_rpc_tidal_v1_playlists_albums_favorites_and_qobuz_token_login() {
        let d = test_dir("browse");
        let (base, _) = mock_http(Arc::new(|path: &str, _b: &str| {
            if path.starts_with("/v1/users/5/playlists") {
                (200, r#"{"items":[{"uuid":"pl-1","title":"Late Night","description":"Chill","numberOfTracks":2,"duration":420}]}"#.into())
            } else if path.starts_with("/v1/users/5/favorites/playlists") {
                (200, r#"{"items":[]}"#.into())
            } else if path.starts_with("/v1/users/5/favorites/tracks") {
                (200, r#"{"items":[{"item":{"id":101,"title":"Blue in Green","duration":337,"trackNumber":3,"audioQuality":"HI_RES","artist":{"name":"Miles Davis"},"album":{"title":"Kind of Blue","cover":"a1b2c3d4-e5f6-1111-2222-333344445555"}}}]}"#.into())
            } else if path.starts_with("/v1/users/5/favorites/albums") {
                (200, r#"{"items":[{"item":{"id":500,"title":"Kind of Blue","numberOfTracks":5,"duration":2700,"cover":"a1b2c3d4-e5f6-1111-2222-333344445555","audioQuality":"HI_RES","artist":{"name":"Miles Davis"}}}]}"#.into())
            } else if path.starts_with("/v1/albums/500/tracks") {
                (200, r#"{"items":[{"id":101,"title":"So What","duration":562,"trackNumber":1,"audioQuality":"HI_RES","artist":{"name":"Miles Davis"},"album":{"title":"Kind of Blue","cover":"a1b2c3d4-e5f6-1111-2222-333344445555"}}]}"#.into())
            } else if path.starts_with("/user/get") {
                (200, r#"{"id":88,"country_code":"US","display_name":"Token User","email":"t@example.com","credential":{"label":"Studio"}}"#.into())
            } else {
                (404, "{}".into())
            }
        }));
        fake_tidal_toml(&d, &base, "v1");
        fake_qobuz_toml(&d, &base);
        let far = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs()
            + 3600;
        fs::write(
            d.join("cfg/tidal-session.json"),
            format!(r#"{{"access_token":"FAKE-A","refresh_token":"FAKE-R","token_type":"Bearer","expires_at":{far},"user_id":5,"country_code":"US","api_mode":"v1"}}"#),
        )
        .unwrap();
        let shared = test_state(&d);

        let (v, _) = ask(
            &shared,
            "{\"cmd\":\"browse\",\"service\":\"tidal\",\"kind\":\"playlists\"}\n",
        );
        assert_eq!(v["ok"], true);
        assert_eq!(v["playlists"][0]["id"], "pl-1");
        assert_eq!(v["playlists"][0]["name"], "Late Night");

        let (v, _) = ask(
            &shared,
            "{\"cmd\":\"browse\",\"service\":\"tidal\",\"kind\":\"favorite_tracks\",\"limit\":10}\n",
        );
        assert_eq!(v["ok"], true);
        assert_eq!(v["tracks"][0]["title"], "Blue in Green");

        let (v, _) = ask(
            &shared,
            "{\"cmd\":\"browse\",\"service\":\"tidal\",\"kind\":\"favorite_albums\",\"limit\":10}\n",
        );
        assert_eq!(v["ok"], true);
        assert_eq!(v["albums"][0]["title"], "Kind of Blue");

        let (v, _) = ask(
            &shared,
            "{\"cmd\":\"browse\",\"service\":\"tidal\",\"kind\":\"album_tracks\",\"id\":\"500\"}\n",
        );
        assert_eq!(v["ok"], true);
        assert_eq!(v["tracks"][0]["title"], "So What");

        // Qobuz user_auth_token login validates via /user/get
        let (v, _) = ask(
            &shared,
            "{\"cmd\":\"login_start\",\"service\":\"qobuz\",\"user_auth_token\":\"tok-FAKE-QT\"}\n",
        );
        assert_eq!(v["ok"], true);
        assert_no_secrets(&v.to_string());
        let v = wait_account(&shared, |v| {
            v["accounts"]["qobuz"]["login"]["state"] == "signed_in"
        });
        assert_eq!(v["accounts"]["qobuz"]["signed_in"], true);
        assert_eq!(v["accounts"]["qobuz"]["display_name"], "Token User");

        // get_queue reflects play_queue metadata and prev restarts at >3 s
        {
            let mut st = shared.lock().unwrap();
            st.queue_service = ServiceId::Tidal;
            st.queue = vec!["101".into(), "102".into()];
            st.queue_meta = vec![
                Some(TrackMeta {
                    service: ServiceId::Tidal,
                    id: "101".into(),
                    title: "Track One".into(),
                    artist: "Miles".into(),
                    album: "KOB".into(),
                    duration_s: 300,
                    cover_url: None,
                    quality_tag: Some("HI_RES".into()),
                    track_number: Some(1),
                }),
                None,
            ];
            st.queue_index = 1;
            st.status.elapsed_s = 12.0;
        }
        let (q, _) = ask(&shared, "{\"cmd\":\"get_queue\"}\n");
        assert_eq!(q["ok"], true);
        assert_eq!(q["index"], 1);
        assert_eq!(q["tracks"][0]["title"], "Track One");
        assert_eq!(q["tracks"][1]["id"], "102");

        // Prev with elapsed_s = 12.0 (>3s) restarts index 1 rather than jumping to 0
        let (p, _) = ask(&shared, "{\"cmd\":\"prev\"}\n");
        assert_eq!(p["ok"], true);
        assert_eq!(p["status"]["queue_index"], 1);

        let _ = fs::remove_dir_all(&d);
    }

    #[test]
    fn auto_skip_decision_handles_per_track_unavailability_cap_and_fatal_errors() {
        let http = |s: &str| StreamError::Http(s.into());

        // Per-track unavailable errors auto-skip on auto_advance when next track exists and streak < MAX_CONSECUTIVE_SKIPS
        for err in [
            http("HTTP 404: track not found"),
            http("HTTP 410 Gone"),
            http("HTTP 451 Unavailable For Legal Reasons"),
            http("HTTP 403: track geo-blocked in territory"),
            http("Qobuz returned a 30 s preview only"),
            StreamError::Manifest("encrypted BTS streams (OLD_AES) are not supported".into()),
        ] {
            assert!(
                should_auto_skip(true, 0, 0, 3, &err),
                "should auto-skip: {err}"
            );
            assert!(
                should_auto_skip(true, MAX_CONSECUTIVE_SKIPS - 1, 0, 3, &err),
                "below cap: {err}"
            );
            assert!(
                !should_auto_skip(true, MAX_CONSECUTIVE_SKIPS, 0, 3, &err),
                "at consecutive skip cap: {err}"
            );
            assert!(
                !should_auto_skip(true, 0, 2, 3, &err),
                "no next track at end of queue: {err}"
            );
            assert!(
                !should_auto_skip(false, 0, 0, 3, &err),
                "manual play surfaces error: {err}"
            );
        }

        // Auth-expired, network/timeout, server outage, config, and DAC/output errors MUST NOT auto-skip
        for err in [
            http("HTTP 401: invalid access token"),
            http("HTTP 403: session expired"),
            StreamError::Auth("token refresh failed: HTTP 400".into()),
            StreamError::Network("timed out".into()),
            http("https://api.tidal.com/v1/tracks/1: Dns Failed"),
            http("HTTP 503 Service Unavailable"),
            StreamError::Config("missing tidal.toml".into()),
            StreamError::Busy("hw:0".into()),
            StreamError::Output("ALSA prepare failed".into()),
            StreamError::Decode("bad frame".into()),
        ] {
            assert!(
                !should_auto_skip(true, 0, 0, 5, &err),
                "must stop cleanly on: {err}"
            );
        }
    }

    #[test]
    fn track_switch_does_not_publish_intermediate_inactive_status() {
        let d = test_dir("no-flicker");
        // Write a minimal tidal.toml so start_queue_index passes the sync config check and
        // publishes Buffering cleanly without immediately hitting fail_service.
        fs::write(
            d.join("cfg/tidal.toml"),
            "client_id = \"cid\"\nclient_secret = \"sec\"\napi_mode = \"v1\"\n",
        )
        .unwrap();
        let shared = test_state(&d);
        {
            let mut st = shared.lock().unwrap();
            st.queue_service = ServiceId::Tidal;
            st.queue = vec!["track-1".into(), "track-2".into()];
            st.queue_meta = vec![None, None];
            st.queue_index = 0;
            st.status.active = true;
            st.status.state = PlayState::Playing;
            st.status.track_id = Some("track-1".into());
            st.persist_log.clear();
        }

        // Transition directly from track-1 to track-2 (Next -> start_queue_index(1)).
        let rep = start_queue_index(&shared, 1, false, 0);
        assert!(rep.ok);
        assert!(rep.status.active);
        assert_eq!(rep.status.state, PlayState::Buffering);
        assert_eq!(rep.status.track_id.as_deref(), Some("track-2"));

        let first_persist = shared.lock().unwrap().persist_log[0];
        assert_eq!(
            first_persist,
            (true, PlayState::Buffering),
            "track switch must publish active=true directly without intermediate active=false"
        );

        // Explicit Stop MUST still publish active=false, Stopped.
        {
            let mut st = shared.lock().unwrap();
            st.persist_log.clear();
            st.stop_active(true);
            assert_eq!(st.persist_log, vec![(false, PlayState::Stopped)]);
        }
        let _ = fs::remove_dir_all(&d);
    }

    #[test]
    fn cover_commit_writes_unlocked_and_rejects_stale_track() {
        let d = test_dir("cover-commit");
        let shared = test_state(&d);
        let dest = cover_cache_path(&d.join("run"));

        let epoch = {
            let mut st = shared.lock().unwrap();
            st.epoch = 5;
            st.status.active = true;
            st.status.track_id = Some("track-A".into());
            st.status.cover_path = None;
            st.epoch
        };

        // 1) Normal commit: verify mutex is UNLOCKED while writing the cover file to disk.
        let unlocked_during_write = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let flag = Arc::clone(&unlocked_during_write);
        let sh_check = Arc::clone(&shared);
        let ok = commit_cover_for_track_with(&shared, epoch, "track-A", &dest, move |p| {
            // If DaemonState mutex were held here, try_lock() would return Err(WouldBlock).
            flag.store(sh_check.try_lock().is_ok(), Ordering::SeqCst);
            write_cover_temp(b"cover-bytes-A", p)
        });
        assert!(ok);
        assert!(
            unlocked_during_write.load(Ordering::SeqCst),
            "DaemonState mutex must not be held during cover disk write"
        );
        assert_eq!(fs::read(&dest).unwrap(), b"cover-bytes-A");
        assert_eq!(
            shared.lock().unwrap().status.cover_path.as_deref(),
            Some(dest.to_string_lossy().as_ref())
        );

        // 2) Stale track_id change while unlocked: must NOT overwrite dest or update cover_path, and cleans up temp.
        let mut created_tmp: Option<PathBuf> = None;
        let sh_mut = Arc::clone(&shared);
        let ok2 = commit_cover_for_track_with(&shared, epoch, "track-A", &dest, |p| {
            let tmp = write_cover_temp(b"stale-bytes-A", p)?;
            created_tmp = Some(tmp.clone());
            // Simulate switching to track-B while disk write was in flight.
            let mut st = sh_mut.lock().unwrap();
            st.status.track_id = Some("track-B".into());
            st.status.cover_path = None;
            Ok(tmp)
        });
        assert!(!ok2, "must not commit cover after track_id changed");
        assert_eq!(
            fs::read(&dest).unwrap(),
            b"cover-bytes-A",
            "dest must not be clobbered by stale track"
        );
        assert_eq!(shared.lock().unwrap().status.cover_path, None);
        assert!(
            !created_tmp.unwrap().exists(),
            "temp file must be removed on stale commit"
        );

        let _ = fs::remove_dir_all(&d);
    }

    #[test]
    fn seek_rpc_handles_idle_invalid_nonseekable_and_dash_segment_jump() {
        let d = test_dir("seek-rpc");
        let shared = test_state(&d);

        // 1) Seek while idle -> ok: false
        let (v, _) = ask(&shared, "{\"cmd\":\"seek\",\"position_s\":10.0}\n");
        assert_eq!(v["ok"], false);
        assert!(v["error"].as_str().unwrap().contains("no active stream"));

        // 2) Mock HTTP server serving a non-seekable direct URL (200 ignoring Range) and DASH segments.
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let seen_paths = Arc::new(Mutex::new(Vec::<String>::new()));
        let seen_srv = Arc::clone(&seen_paths);
        let srv_done = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let srv_done_bg = Arc::clone(&srv_done);
        let _srv = thread::spawn(move || {
            listener.set_nonblocking(true).unwrap();
            let t0 = std::time::Instant::now();
            while !srv_done_bg.load(Ordering::SeqCst) && t0.elapsed() < Duration::from_secs(5) {
                match listener.accept() {
                    Ok((mut sock, _)) => {
                        let _ = sock.set_nonblocking(false);
                        let mut reader = BufReader::new(sock.try_clone().unwrap());
                        let mut req = String::new();
                        if reader.read_line(&mut req).unwrap_or(0) == 0 {
                            continue;
                        }
                        loop {
                            let mut h = String::new();
                            if reader.read_line(&mut h).unwrap_or(0) == 0 || h == "\r\n" {
                                break;
                            }
                        }
                        let path = req.split_whitespace().nth(1).unwrap_or("/").to_string();
                        seen_srv.lock().unwrap().push(path.clone());
                        // Return 200 OK (ignoring Range) so /nonseekable reports non-seekable,
                        // and minimal body for DASH segments so PrefetchHttpReader finishes quickly.
                        let resp =
                            "HTTP/1.1 200 OK\r\nContent-Length: 4\r\nConnection: close\r\n\r\ntest";
                        let _ = sock.write_all(resp.as_bytes());
                        let _ = sock.flush();
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                        thread::sleep(Duration::from_millis(5));
                    }
                    Err(_) => break,
                }
            }
        });

        let dummy_track = TrackMeta {
            service: ServiceId::Tidal,
            id: "t1".into(),
            title: "Track".into(),
            artist: "Artist".into(),
            album: "Album".into(),
            duration_s: 14,
            cover_url: None,
            quality_tag: Some("HI_RES".into()),
            track_number: Some(1),
        };

        // Install an active non-seekable DirectUrl job.
        let orig_ctrl = PlaybackControl::new();
        {
            let mut st = shared.lock().unwrap();
            st.epoch = 10;
            st.status.active = true;
            st.status.state = PlayState::Playing;
            st.status.duration_s = 14.0;
            st.active = Some(ActiveJob {
                _epoch: 10,
                ctrl: orig_ctrl.clone(),
                plan: StreamPlan {
                    track: dummy_track.clone(),
                    source: StreamSource::DirectUrl {
                        url: format!("http://{addr}/nonseekable"),
                        mime: "audio/flac".into(),
                        codec: "flac".into(),
                    },
                    quality: "LOSSLESS".into(),
                    sample_rate_hint: Some(44_100),
                    bit_depth_hint: Some(16),
                    replaygain_db: None,
                    peak: None,
                },
            });
        }

        // Negative position rejected without touching active playback.
        let (v, _) = ask(&shared, "{\"cmd\":\"seek\",\"position_s\":-5.0}\n");
        assert_eq!(v["ok"], false);
        assert_eq!(orig_ctrl.get(), crate::decoder::CTRL_PLAYING);

        // Non-seekable HTTP stream returns ok: false and preserves active playback.
        let (v, _) = ask(&shared, "{\"cmd\":\"seek\",\"position_s\":5.0}\n");
        assert_eq!(v["ok"], false);
        assert!(v["error"].as_str().unwrap().contains("not seekable"));
        assert_eq!(
            orig_ctrl.get(),
            crate::decoder::CTRL_PLAYING,
            "non-seekable seek must not stop active track"
        );

        // 3) Install a DASH segmented stream (init + 4 segments: 3x4s + 1x2s at 192kHz) and seek to 9.5s -> seg 3 (index 2).
        let dash_ctrl = PlaybackControl::new();
        {
            let mut st = shared.lock().unwrap();
            st.epoch = 20;
            st.output_cfg.kind = crate::output::OutputKind::Null;
            st.status.active = true;
            st.status.state = PlayState::Playing;
            st.status.duration_s = 14.0;
            st.active = Some(ActiveJob {
                _epoch: 20,
                ctrl: dash_ctrl.clone(),
                plan: StreamPlan {
                    track: dummy_track,
                    source: StreamSource::DashSegments {
                        urls: vec![
                            format!("http://{addr}/dash/init.mp4"),
                            format!("http://{addr}/dash/seg-1.m4s"),
                            format!("http://{addr}/dash/seg-2.m4s"),
                            format!("http://{addr}/dash/seg-3.m4s"),
                            format!("http://{addr}/dash/seg-4.m4s"),
                        ],
                        mime: "audio/mp4".into(),
                        codec: "flac".into(),
                        timescale: 192_000,
                        segment_durations: vec![768_000, 768_000, 768_000, 384_000],
                    },
                    quality: "HI_RES_LOSSLESS".into(),
                    sample_rate_hint: Some(192_000),
                    bit_depth_hint: Some(24),
                    replaygain_db: None,
                    peak: None,
                },
            });
        }
        seen_paths.lock().unwrap().clear();

        let (v, _) = ask(&shared, "{\"cmd\":\"seek\",\"position_s\":9.5}\n");
        assert_eq!(v["ok"], true, "DASH seek must succeed: {v}");
        assert!((v["status"]["elapsed_s"].as_f64().unwrap() - 9.5).abs() < 1e-6);
        assert_eq!(
            dash_ctrl.get(),
            crate::decoder::CTRL_STOP,
            "old decoder control must be stopped"
        );

        // Wait briefly for PrefetchHttpReader to request the init segment + target segment seg-3.
        let t0 = std::time::Instant::now();
        while t0.elapsed() < Duration::from_secs(2) {
            let paths = seen_paths.lock().unwrap().clone();
            if paths.iter().any(|p| p == "/dash/init.mp4")
                && paths.iter().any(|p| p == "/dash/seg-3.m4s")
            {
                break;
            }
            thread::sleep(Duration::from_millis(10));
        }
        let paths = seen_paths.lock().unwrap().clone();
        assert!(
            paths.iter().any(|p| p == "/dash/init.mp4"),
            "init segment must be re-sent: {paths:?}"
        );
        assert!(
            paths.iter().any(|p| p == "/dash/seg-3.m4s"),
            "target segment seg-3 must be fetched: {paths:?}"
        );
        assert!(
            !paths
                .iter()
                .any(|p| p == "/dash/seg-1.m4s" || p == "/dash/seg-2.m4s"),
            "earlier segments must be skipped: {paths:?}"
        );

        srv_done.store(true, Ordering::SeqCst);
        let _ = fs::remove_dir_all(&d);
    }

    #[test]
    fn remove_queue_index_and_clear_queue_rpc() {
        let d = test_dir("qedit");
        let shared = test_state(&d);
        {
            let mut st = shared.lock().unwrap();
            st.queue = vec!["t1".into(), "t2".into(), "t3".into()];
            st.queue_meta = vec![
                Some(TrackMeta {
                    service: ServiceId::Tidal,
                    id: "t1".into(),
                    title: "One".into(),
                    artist: "A".into(),
                    album: "Al".into(),
                    duration_s: 100,
                    cover_url: None,
                    quality_tag: None,
                    track_number: Some(1),
                }),
                Some(TrackMeta {
                    service: ServiceId::Tidal,
                    id: "t2".into(),
                    title: "Two".into(),
                    artist: "A".into(),
                    album: "Al".into(),
                    duration_s: 110,
                    cover_url: None,
                    quality_tag: None,
                    track_number: Some(2),
                }),
                Some(TrackMeta {
                    service: ServiceId::Tidal,
                    id: "t3".into(),
                    title: "Three".into(),
                    artist: "A".into(),
                    album: "Al".into(),
                    duration_s: 120,
                    cover_url: None,
                    quality_tag: None,
                    track_number: Some(3),
                }),
            ];
            st.queue_index = 1;
        }

        // Removing an earlier item shifts queue_index down cleanly.
        let (v, _) = ask(&shared, "{\"cmd\":\"remove_queue_index\",\"index\":0}\n");
        assert_eq!(v["ok"], true);
        assert_eq!(v["index"], 0);
        assert_eq!(v["tracks"].as_array().unwrap().len(), 2);
        assert_eq!(v["tracks"][0]["id"], "t2");

        // Removing an out-of-bounds item fails cleanly.
        let (bad, _) = ask(&shared, "{\"cmd\":\"remove_queue_index\",\"index\":99}\n");
        assert_eq!(bad["ok"], false);

        // Clear queue empties queue and stops playback.
        let (cleared, _) = ask(&shared, "{\"cmd\":\"clear_queue\"}\n");
        assert_eq!(cleared["ok"], true);
        assert_eq!(cleared["tracks"].as_array().unwrap().len(), 0);
        let _ = fs::remove_dir_all(&d);
    }

    #[test]
    fn stop_for_local_mpd_stops_paused_and_playing_streams() {
        let d = test_dir("mpd-handoff");
        let shared = test_state(&d);
        {
            let mut st = shared.lock().unwrap();
            st.persist_log.clear();
            // Already idle: no-op
            assert!(!stop_for_local_mpd(&mut st));
            assert!(st.persist_log.is_empty());

            // Paused stream (device_held = false, active = true): MUST still stop & clear stream.json
            let ctrl = PlaybackControl::new();
            ctrl.pause();
            assert!(!ctrl.device_held());
            st.status.active = true;
            st.status.service = Some(ServiceId::Tidal);
            st.status.state = PlayState::Paused;
            st.status.title = Some("Previous Stream Track".into());
            st.active = Some(ActiveJob {
                _epoch: 1,
                ctrl: ctrl.clone(),
                plan: StreamPlan {
                    track: TrackMeta {
                        service: ServiceId::Tidal,
                        id: "t1".into(),
                        title: "Previous Stream Track".into(),
                        artist: "Artist".into(),
                        album: "Album".into(),
                        duration_s: 180,
                        cover_url: None,
                        quality_tag: None,
                        track_number: Some(1),
                    },
                    source: StreamSource::DirectUrl {
                        url: "http://127.0.0.1/t1.flac".into(),
                        mime: "audio/flac".into(),
                        codec: "flac".into(),
                    },
                    quality: "LOSSLESS".into(),
                    sample_rate_hint: Some(44_100),
                    bit_depth_hint: Some(16),
                    replaygain_db: None,
                    peak: None,
                },
            });
            assert!(stop_for_local_mpd(&mut st));
            assert_eq!(ctrl.get(), crate::decoder::CTRL_STOP);
            assert!(!st.status.active);
            assert_eq!(st.status.state, PlayState::Stopped);
            assert!(st.active.is_none());
            assert_eq!(st.persist_log.last(), Some(&(false, PlayState::Stopped)));

            // Buffering / status-only active stream (st.active == None, st.status.active == true)
            st.status.active = true;
            st.status.state = PlayState::Buffering;
            assert!(stop_for_local_mpd(&mut st));
            assert!(!st.status.active);
            assert_eq!(st.status.state, PlayState::Stopped);
        }
        let _ = fs::remove_dir_all(&d);
    }
}
