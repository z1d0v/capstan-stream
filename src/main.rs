// SPDX-License-Identifier: MIT
use std::path::PathBuf;

use clap::{Parser, Subcommand, ValueEnum};

use capstan_stream::daemon::{
    DaemonRequest, run_daemon, runtime_dir, send_request, status_path, write_status_atomic,
};
use capstan_stream::decoder::{PlaybackControl, play_http_source};
use capstan_stream::error::Result;
use capstan_stream::hold::{PlaybackHold, cleanup_stale, playback_dir};
use capstan_stream::output::{OutputConfig, OutputKind};
use capstan_stream::provider::{AudioQuality, PlayState, ServiceId, StreamPlan, StreamStatus};
use capstan_stream::qobuz::{QobuzClient, load_app_config as load_qobuz_config};
use capstan_stream::tidal::{TidalClient, load_app_config};

#[derive(Parser)]
#[command(
    name = "capstan-stream",
    version,
    about = "Bit-perfect native streaming audio engine for Capstan"
)]
struct Cli {
    /// Override runtime directory (default: $XDG_RUNTIME_DIR/capstan-stream)
    #[arg(long)]
    run_dir: Option<PathBuf>,

    /// Override config directory (default: ~/.config/capstan-stream)
    #[arg(long)]
    config_dir: Option<PathBuf>,

    /// Local MPD host:port (TCP fallback; the session's MPD unix sockets are tried first) for the DAC handoff
    #[arg(long, default_value = "127.0.0.1:6600")]
    mpd_addr: String,

    #[command(subcommand)]
    command: Commands,
}

#[derive(Clone, Copy, ValueEnum)]
enum QualityArg {
    HiRes,
    Lossless,
    High,
    Low,
}

impl From<QualityArg> for AudioQuality {
    fn from(q: QualityArg) -> Self {
        match q {
            QualityArg::HiRes => AudioQuality::HiRes,
            QualityArg::Lossless => AudioQuality::Lossless,
            QualityArg::High => AudioQuality::High,
            QualityArg::Low => AudioQuality::Low,
        }
    }
}

#[derive(Clone, Copy, ValueEnum)]
enum OutputArg {
    /// Follow MPD's live output: capstan-dsp when an effect is on, else bit-perfect to the DAC
    Auto,
    Alsa,
    Dsp,
    Stdout,
    Null,
}

impl From<OutputArg> for OutputKind {
    fn from(o: OutputArg) -> Self {
        match o {
            OutputArg::Auto => OutputKind::Auto,
            OutputArg::Alsa => OutputKind::Alsa,
            OutputArg::Dsp => OutputKind::CapstanDsp,
            OutputArg::Stdout => OutputKind::Stdout,
            OutputArg::Null => OutputKind::Null,
        }
    }
}

#[derive(Subcommand)]
enum Commands {
    /// TIDAL provider commands (login, search, playlists, album, direct play)
    Tidal {
        #[command(subcommand)]
        action: TidalCommands,
    },
    /// Qobuz provider commands (login, search, playlists, album, direct play)
    Qobuz {
        #[command(subcommand)]
        action: QobuzCommands,
    },
    /// Run background streaming daemon (stream.sock + atomic stream.json)
    Daemon {
        #[arg(long, value_enum, default_value = "auto")]
        output: OutputArg,
        #[arg(long, default_value = "hw:imxaudiocxd3778,0")]
        device: String,
        #[arg(long, default_value = "/usr/bin/capstan-dsp")]
        dsp_bin: String,
    },
    /// Query current daemon playback status (JSON)
    Status,
    /// Ask the daemon which services are signed in / offline (JSON; no tokens or account details)
    Services,
    /// Show capstan-stream's own settings (daemon), or change them: `settings --dsee on|off`
    Settings {
        /// DSEE on streams: 44.1/48 kHz stereo PCM only, hi-res stays bit-perfect (applies from the next track)
        #[arg(long, value_parser = ["on", "off"])]
        dsee: Option<String>,
    },
    /// Pause active daemon playback
    Pause,
    /// Resume paused daemon playback
    Resume,
    /// Skip to next queued track in daemon
    Next,
    /// Go to previous queued track in daemon
    Prev,
    /// Stop active daemon playback and release the ALSA DAC
    Stop,
    /// After the daemon exited (systemd ExecStopPost): drop a stale playback-hook entry and stream.json state
    Cleanup,
    /// Ask capstan-audio to wake the DAC from idle standby (what playback does before opening it); plays nothing
    DacWake,
}

#[derive(Subcommand)]
enum TidalCommands {
    /// Authenticate with TIDAL (OAuth 2.0 PKCE for developer.tidal.com apps, or --device for v1)
    Login {
        /// Force legacy OAuth 2.0 device-code flow instead of PKCE
        #[arg(long)]
        device: bool,
        /// Do not auto-open the browser (just print the URL)
        #[arg(long)]
        no_browser: bool,
    },
    /// Search TIDAL tracks
    Search {
        query: String,
        #[arg(long, default_value_t = 10)]
        limit: usize,
        #[arg(long)]
        json: bool,
    },
    /// List your TIDAL playlists (OpenAPI v2)
    Playlists {
        #[arg(long)]
        json: bool,
    },
    /// List tracks in a TIDAL playlist (OpenAPI v2)
    Playlist {
        playlist_id: String,
        #[arg(long)]
        json: bool,
    },
    /// List tracks in a TIDAL album (OpenAPI v2)
    Album {
        album_id: String,
        #[arg(long)]
        json: bool,
    },
    /// Resolve and play a TIDAL track immediately (foreground, bit-perfect)
    Play {
        track_id: String,
        #[arg(long, value_enum, default_value = "hi-res")]
        quality: QualityArg,
        #[arg(long, value_enum, default_value = "auto")]
        output: OutputArg,
        #[arg(long, default_value = "hw:imxaudiocxd3778,0")]
        device: String,
        #[arg(long, default_value = "/usr/bin/capstan-dsp")]
        dsp_bin: String,
    },
}

#[derive(Subcommand)]
enum QobuzCommands {
    /// Authenticate with Qobuz (email/password prompt or --token)
    Login {
        #[arg(long)]
        email: Option<String>,
        /// Supply an existing user_auth_token directly instead of password login
        #[arg(long)]
        token: Option<String>,
        #[arg(long, default_value = "US")]
        country: String,
    },
    /// Search Qobuz tracks
    Search {
        query: String,
        #[arg(long, default_value_t = 10)]
        limit: usize,
        #[arg(long)]
        json: bool,
    },
    /// List your Qobuz playlists
    Playlists {
        #[arg(long)]
        json: bool,
    },
    /// List tracks in a Qobuz playlist
    Playlist {
        playlist_id: String,
        #[arg(long)]
        json: bool,
    },
    /// List tracks in a Qobuz album
    Album {
        album_id: String,
        #[arg(long)]
        json: bool,
    },
    /// Resolve and play a Qobuz track immediately (foreground, bit-perfect Hi-Res FLAC)
    Play {
        track_id: String,
        #[arg(long, value_enum, default_value = "hi-res")]
        quality: QualityArg,
        #[arg(long, value_enum, default_value = "auto")]
        output: OutputArg,
        #[arg(long, default_value = "hw:imxaudiocxd3778,0")]
        device: String,
        #[arg(long, default_value = "/usr/bin/capstan-dsp")]
        dsp_bin: String,
    },
}

fn main() {
    if let Err(e) = run() {
        eprintln!("capstan-stream: {e}");
        std::process::exit(1);
    }
}

fn run() -> Result<()> {
    let cli = Cli::parse();
    let rdir = cli.run_dir.unwrap_or_else(runtime_dir);

    match cli.command {
        Commands::Tidal { action } => match action {
            TidalCommands::Login { device, no_browser } => {
                let app = load_app_config(cli.config_dir.as_deref())?;
                let use_pkce =
                    !device && app.effective_mode() == capstan_stream::tidal::ApiMode::V2;
                let mut client = TidalClient::new(app, cli.config_dir.as_deref())?;
                if use_pkce {
                    let ch = client.begin_pkce_login()?;
                    println!("Open this URL to sign in with your TIDAL account:");
                    println!("  {}", ch.authorize_url);
                    println!("Waiting for OAuth callback on {} ...", ch.redirect_uri);
                    let _ = std::io::Write::flush(&mut std::io::stdout());
                    if !no_browser {
                        let _ = std::process::Command::new("xdg-open")
                            .arg(&ch.authorize_url)
                            .stdout(std::process::Stdio::null())
                            .stderr(std::process::Stdio::null())
                            .spawn();
                    }
                    let sess = client.complete_pkce_login_via_loopback(&ch)?;
                    capstan_stream::daemon::notify_sessions_changed(&rdir);
                    println!(
                        "Logged in to TIDAL OpenAPI v2 (country={}, user_id={:?}).",
                        sess.country_code, sess.user_id
                    );
                } else {
                    let auth = client.start_device_login()?;
                    println!("Open on your phone or browser:");
                    println!(
                        "  https://{}",
                        auth.verification_uri_complete
                            .trim_start_matches("https://")
                    );
                    println!("  Code: {}", auth.user_code);
                    println!("Waiting for approval (expires in {} s)...", auth.expires_in);
                    let _ = std::io::Write::flush(&mut std::io::stdout());
                    let sess = client.poll_device_login(&auth)?;
                    capstan_stream::daemon::notify_sessions_changed(&rdir);
                    println!(
                        "Logged in to TIDAL (country={}, user_id={:?}).",
                        sess.country_code, sess.user_id
                    );
                }
            }
            TidalCommands::Search { query, limit, json } => {
                let app = load_app_config(cli.config_dir.as_deref())?;
                let mut client = TidalClient::new(app, cli.config_dir.as_deref())?;
                let tracks = client.search_tracks(&query, limit)?;
                if json {
                    println!("{}", serde_json::to_string_pretty(&tracks)?);
                } else {
                    for t in tracks {
                        let q = t.quality_tag.as_deref().unwrap_or("-");
                        println!(
                            "{:>10}  {:>3}:{:02}  [{:<15}]  {} — {} ({})",
                            t.id,
                            t.duration_s / 60,
                            t.duration_s % 60,
                            q,
                            t.artist,
                            t.title,
                            t.album
                        );
                    }
                }
            }
            TidalCommands::Playlists { json } => {
                let app = load_app_config(cli.config_dir.as_deref())?;
                let mut client = TidalClient::new(app, cli.config_dir.as_deref())?;
                let lists = client.list_playlists()?;
                if json {
                    println!("{}", serde_json::to_string_pretty(&lists)?);
                } else {
                    for p in lists {
                        println!("{}  ({} tracks)  {}", p.id, p.track_count, p.name);
                    }
                }
            }
            TidalCommands::Playlist { playlist_id, json } => {
                let app = load_app_config(cli.config_dir.as_deref())?;
                let mut client = TidalClient::new(app, cli.config_dir.as_deref())?;
                let tracks = client.get_playlist_tracks(&playlist_id)?;
                if json {
                    println!("{}", serde_json::to_string_pretty(&tracks)?);
                } else {
                    for t in tracks {
                        println!("{:>10}  {} — {} ({})", t.id, t.artist, t.title, t.album);
                    }
                }
            }
            TidalCommands::Album { album_id, json } => {
                let app = load_app_config(cli.config_dir.as_deref())?;
                let mut client = TidalClient::new(app, cli.config_dir.as_deref())?;
                let tracks = client.get_album_tracks(&album_id)?;
                if json {
                    println!("{}", serde_json::to_string_pretty(&tracks)?);
                } else {
                    for t in tracks {
                        let num = t.track_number.unwrap_or(0);
                        println!("{:>2}. {:>10}  {} — {}", num, t.id, t.artist, t.title);
                    }
                }
            }
            TidalCommands::Play {
                track_id,
                quality,
                output,
                device,
                dsp_bin,
            } => {
                let app = load_app_config(cli.config_dir.as_deref())?;
                let mut client = TidalClient::new(app, cli.config_dir.as_deref())?;
                let plan = client.resolve_stream(&track_id, quality.into())?;
                play_foreground(
                    ServiceId::Tidal,
                    plan,
                    &rdir,
                    OutputConfig {
                        kind: output.into(),
                        device,
                        dsp_bin,
                        mpd_addr: cli.mpd_addr.clone(),
                        dsee:
                            capstan_stream::settings::load(&capstan_stream::settings::state_dir())
                                .dsee,
                        kbps_hint: None,
                    },
                )?;
            }
        },
        Commands::Qobuz { action } => match action {
            QobuzCommands::Login {
                email,
                token,
                country,
            } => {
                let app = load_qobuz_config(cli.config_dir.as_deref())?;
                let mut client = QobuzClient::new(app, cli.config_dir.as_deref())?;
                if let Some(tok) = token {
                    let sess = client.login_token(&tok, &country)?;
                    capstan_stream::daemon::notify_sessions_changed(&rdir);
                    println!("Saved Qobuz token session (country={}).", sess.country_code);
                } else {
                    let em = match email {
                        Some(e) => e,
                        None => prompt_line("Qobuz email: ")?,
                    };
                    let pw = match std::env::var("QOBUZ_PASSWORD") {
                        Ok(p) if !p.is_empty() => p,
                        _ => prompt_line("Qobuz password: ")?,
                    };
                    let sess = client.login_email(&em, &pw)?;
                    capstan_stream::daemon::notify_sessions_changed(&rdir);
                    println!(
                        "Logged in to Qobuz (country={}, user_id={:?}, plan={:?}).",
                        sess.country_code, sess.user_id, sess.subscription
                    );
                }
            }
            QobuzCommands::Search { query, limit, json } => {
                let app = load_qobuz_config(cli.config_dir.as_deref())?;
                let client = QobuzClient::new(app, cli.config_dir.as_deref())?;
                let tracks = client.search_tracks(&query, limit)?;
                if json {
                    println!("{}", serde_json::to_string_pretty(&tracks)?);
                } else {
                    for t in tracks {
                        let q = t.quality_tag.as_deref().unwrap_or("-");
                        println!(
                            "{:>10}  {:>3}:{:02}  [{:<15}]  {} — {} ({})",
                            t.id,
                            t.duration_s / 60,
                            t.duration_s % 60,
                            q,
                            t.artist,
                            t.title,
                            t.album
                        );
                    }
                }
            }
            QobuzCommands::Playlists { json } => {
                let app = load_qobuz_config(cli.config_dir.as_deref())?;
                let client = QobuzClient::new(app, cli.config_dir.as_deref())?;
                let lists = client.list_playlists()?;
                if json {
                    println!("{}", serde_json::to_string_pretty(&lists)?);
                } else {
                    for p in lists {
                        println!("{}  ({} tracks)  {}", p.id, p.track_count, p.name);
                    }
                }
            }
            QobuzCommands::Playlist { playlist_id, json } => {
                let app = load_qobuz_config(cli.config_dir.as_deref())?;
                let client = QobuzClient::new(app, cli.config_dir.as_deref())?;
                let tracks = client.get_playlist_tracks(&playlist_id)?;
                if json {
                    println!("{}", serde_json::to_string_pretty(&tracks)?);
                } else {
                    for t in tracks {
                        println!("{:>10}  {} — {} ({})", t.id, t.artist, t.title, t.album);
                    }
                }
            }
            QobuzCommands::Album { album_id, json } => {
                let app = load_qobuz_config(cli.config_dir.as_deref())?;
                let client = QobuzClient::new(app, cli.config_dir.as_deref())?;
                let tracks = client.get_album_tracks(&album_id)?;
                if json {
                    println!("{}", serde_json::to_string_pretty(&tracks)?);
                } else {
                    for t in tracks {
                        let num = t.track_number.unwrap_or(0);
                        println!("{:>2}. {:>10}  {} — {}", num, t.id, t.artist, t.title);
                    }
                }
            }
            QobuzCommands::Play {
                track_id,
                quality,
                output,
                device,
                dsp_bin,
            } => {
                let app = load_qobuz_config(cli.config_dir.as_deref())?;
                let client = QobuzClient::new(app, cli.config_dir.as_deref())?;
                let plan = client.resolve_stream(&track_id, quality.into())?;
                play_foreground(
                    ServiceId::Qobuz,
                    plan,
                    &rdir,
                    OutputConfig {
                        kind: output.into(),
                        device,
                        dsp_bin,
                        mpd_addr: cli.mpd_addr.clone(),
                        dsee:
                            capstan_stream::settings::load(&capstan_stream::settings::state_dir())
                                .dsee,
                        kbps_hint: None,
                    },
                )?;
            }
        },
        Commands::Daemon {
            output,
            device,
            dsp_bin,
        } => {
            let out_cfg = OutputConfig {
                kind: output.into(),
                device,
                dsp_bin,
                mpd_addr: cli.mpd_addr.clone(),
                dsee: false, // per track, from the daemon's settings
                kbps_hint: None,
            };
            run_daemon(rdir, out_cfg, cli.config_dir)?;
        }
        Commands::Services => {
            let sock = capstan_stream::daemon::socket_path(&rdir);
            let mut s = std::os::unix::net::UnixStream::connect(&sock)?;
            s.set_read_timeout(Some(std::time::Duration::from_secs(2)))?;
            std::io::Write::write_all(&mut s, b"{\"cmd\":\"services\"}\n")?;
            let mut line = String::new();
            std::io::BufRead::read_line(&mut std::io::BufReader::new(s), &mut line)?;
            let v: serde_json::Value = serde_json::from_str(line.trim())?;
            println!("{}", serde_json::to_string_pretty(&v)?);
        }
        Commands::Settings { dsee } => {
            let req = match dsee {
                Some(v) => format!(
                    "{}\n",
                    serde_json::json!({"cmd": "set_settings", "dsee": v == "on"})
                ),
                None => "{\"cmd\":\"get_settings\"}\n".to_string(),
            };
            let sock = capstan_stream::daemon::socket_path(&rdir);
            let mut s = std::os::unix::net::UnixStream::connect(&sock)?;
            s.set_read_timeout(Some(std::time::Duration::from_secs(2)))?;
            std::io::Write::write_all(&mut s, req.as_bytes())?;
            let mut line = String::new();
            std::io::BufRead::read_line(&mut std::io::BufReader::new(s), &mut line)?;
            let v: serde_json::Value = serde_json::from_str(line.trim())?;
            println!("{}", serde_json::to_string_pretty(&v)?);
        }
        Commands::Status => {
            let rep = send_request(&rdir, &DaemonRequest::Status)?;
            println!("{}", serde_json::to_string_pretty(&rep)?);
        }
        Commands::Pause => {
            let rep = send_request(&rdir, &DaemonRequest::Pause)?;
            println!("{}", serde_json::to_string_pretty(&rep)?);
        }
        Commands::Resume => {
            let rep = send_request(&rdir, &DaemonRequest::Resume)?;
            println!("{}", serde_json::to_string_pretty(&rep)?);
        }
        Commands::Next => {
            let rep = send_request(&rdir, &DaemonRequest::Next)?;
            println!("{}", serde_json::to_string_pretty(&rep)?);
        }
        Commands::Prev => {
            let rep = send_request(&rdir, &DaemonRequest::Prev)?;
            println!("{}", serde_json::to_string_pretty(&rep)?);
        }
        Commands::Stop => {
            let rep = send_request(&rdir, &DaemonRequest::Stop)?;
            println!("{}", serde_json::to_string_pretty(&rep)?);
        }
        Commands::DacWake => {
            let out = capstan_stream::dacwake::request_wake(
                &capstan_stream::dacwake::audio_sock(),
                &capstan_stream::dacwake::next_reason(),
                capstan_stream::dacwake::WAKE_TIMEOUT,
            );
            let (state, ms) = match &out {
                capstan_stream::dacwake::WakeOutcome::Woke { ms, .. } => ("woke", Some(*ms)),
                capstan_stream::dacwake::WakeOutcome::Awake { ms } => ("awake", Some(*ms)),
                capstan_stream::dacwake::WakeOutcome::Disabled => ("disabled", None),
                capstan_stream::dacwake::WakeOutcome::Unavailable(_) => ("unavailable", None),
                capstan_stream::dacwake::WakeOutcome::Failed(_) => ("failed", None),
            };
            let apply = match &out {
                capstan_stream::dacwake::WakeOutcome::Woke { apply_ms, .. } => *apply_ms,
                _ => None,
            };
            println!(
                "{}",
                serde_json::json!({"dac_wake": state, "ms": ms, "apply_ms": apply, "detail": out.describe()})
            );
        }
        Commands::Cleanup => {
            if cleanup_stale(&playback_dir()) {
                eprintln!("capstan-stream: removed stale playback hook entry");
            }
            let st_file = status_path(&rdir);
            let stale = std::fs::read_to_string(&st_file)
                .ok()
                .and_then(|t| serde_json::from_str::<StreamStatus>(&t).ok())
                .is_some_and(|s| !capstan_stream::hold::pid_alive(s.pid));
            if stale {
                let _ = write_status_atomic(&st_file, &StreamStatus::idle("auto"));
            }
        }
    }
    Ok(())
}

fn prompt_line(label: &str) -> Result<String> {
    eprint!("{label}");
    let _ = std::io::Write::flush(&mut std::io::stderr());
    let mut buf = String::new();
    std::io::stdin().read_line(&mut buf)?;
    Ok(buf.trim().to_string())
}

fn play_foreground(
    service: ServiceId,
    plan: StreamPlan,
    rdir: &std::path::Path,
    out_cfg: OutputConfig,
) -> Result<()> {
    let mut out_cfg = out_cfg;
    out_cfg.kbps_hint = capstan_stream::daemon::kbps_for_quality(&plan.quality);
    let mut hold = PlaybackHold::new(playback_dir());
    hold.acquire();
    let st_file = status_path(rdir);
    let mut status = StreamStatus::idle(out_cfg.kind.as_str());
    status.active = true;
    status.service = Some(service);
    status.service_label = Some(service.label().to_string());
    status.state = PlayState::Playing;
    status.track_id = Some(plan.track.id.clone());
    status.title = Some(plan.track.title.clone());
    status.artist = Some(plan.track.artist.clone());
    status.album = Some(plan.track.album.clone());
    status.cover_url = plan.track.cover_url.clone();
    status.quality = Some(plan.quality.clone());
    status.duration_s = plan.track.duration_s as f64;
    let _ = write_status_atomic(&st_file, &status);

    eprintln!(
        "[{}] {} — {} ({}) [{}]",
        service.label(),
        plan.track.artist,
        plan.track.title,
        plan.track.album,
        plan.quality
    );

    let summary = play_http_source(
        &plan.source,
        &out_cfg,
        PlaybackControl::new(),
        |fmt, elapsed, paused| {
            status.sample_rate = Some(fmt.sample_rate);
            status.bits = Some(fmt.bits);
            status.channels = Some(fmt.channels);
            status.codec = Some(fmt.codec.clone());
            status.dsee_active = fmt.dsee;
            status.elapsed_s = elapsed;
            status.state = if paused {
                PlayState::Paused
            } else {
                PlayState::Playing
            };
            let _ = write_status_atomic(&st_file, &status);
        },
    )?;

    let _ = write_status_atomic(&st_file, &StreamStatus::idle(out_cfg.kind.as_str()));
    eprintln!(
        "Done: {} Hz / {}-bit / {} ch ({}), {} frames",
        summary.format.sample_rate,
        summary.format.bits,
        summary.format.channels,
        summary.format.codec,
        summary.frames_played
    );
    Ok(())
}
