// SPDX-License-Identifier: MIT
use std::fs;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpListener;
use std::os::unix::fs::PermissionsExt;
use std::path::PathBuf;
use std::sync::Arc;
use std::thread;

use base64::Engine;

use capstan_stream::daemon::{status_path, write_status_atomic};
use capstan_stream::decoder::{PlaybackControl, decode_and_play_reader, play_http_source};
use capstan_stream::output::{OutputConfig, OutputKind};
use capstan_stream::provider::{AudioQuality, PlayState, ServiceId, StreamStatus};
use capstan_stream::tidal::{ApiMode, TidalAppConfig, TidalClient};

/// Generate a valid 24-bit / 96 kHz stereo WAV containing a 1 kHz sine tone (4096 frames).
fn make_24bit_96k_wav(frames: usize) -> Vec<u8> {
    make_24bit_wav(96_000, frames)
}

fn make_24bit_wav(sample_rate: u32, frames: usize) -> Vec<u8> {
    let channels: u16 = 2;
    let bits: u16 = 24;
    let block_align: u16 = channels * (bits / 8);
    let byte_rate: u32 = sample_rate * (block_align as u32);
    let data_bytes: u32 = (frames as u32) * (block_align as u32);
    let riff_size: u32 = 36 + data_bytes;

    let mut out = Vec::with_capacity(44 + data_bytes as usize);
    out.extend_from_slice(b"RIFF");
    out.extend_from_slice(&riff_size.to_le_bytes());
    out.extend_from_slice(b"WAVE");
    out.extend_from_slice(b"fmt ");
    out.extend_from_slice(&16u32.to_le_bytes());
    out.extend_from_slice(&1u16.to_le_bytes()); // PCM
    out.extend_from_slice(&channels.to_le_bytes());
    out.extend_from_slice(&sample_rate.to_le_bytes());
    out.extend_from_slice(&byte_rate.to_le_bytes());
    out.extend_from_slice(&block_align.to_le_bytes());
    out.extend_from_slice(&bits.to_le_bytes());
    out.extend_from_slice(b"data");
    out.extend_from_slice(&data_bytes.to_le_bytes());

    for i in 0..frames {
        let phase = 2.0 * std::f64::consts::PI * 1000.0 * (i as f64) / (sample_rate as f64);
        let sample = (phase.sin() * 4_000_000.0) as i32; // 24-bit signed amplitude
        let b = sample.to_le_bytes();
        // L + R identical 24-bit little-endian
        out.extend_from_slice(&b[0..3]);
        out.extend_from_slice(&b[0..3]);
    }
    out
}

fn spawn_mock_tidal_server(wav: Arc<Vec<u8>>) -> (String, thread::JoinHandle<()>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap().to_string();
    let base = format!("http://{addr}");
    let base_srv = base.clone();

    let handle = thread::spawn(move || {
        // Serve up to 6 requests cleanly (device_auth, token, track, playbackinfo, audio x2)
        for _ in 0..6 {
            let Ok((mut sock, _)) = listener.accept() else {
                break;
            };
            let mut reader = BufReader::new(sock.try_clone().unwrap());
            let mut req_line = String::new();
            if reader.read_line(&mut req_line).unwrap_or(0) == 0 {
                continue;
            }
            let mut content_len = 0usize;
            loop {
                let mut h = String::new();
                if reader.read_line(&mut h).unwrap_or(0) == 0 || h == "\r\n" {
                    break;
                }
                if let Some(rest) = h.to_ascii_lowercase().strip_prefix("content-length:") {
                    content_len = rest.trim().parse().unwrap_or(0);
                }
            }
            if content_len > 0 {
                let mut body = vec![0u8; content_len];
                let _ = reader.read_exact(&mut body);
            }

            let path = req_line.split_whitespace().nth(1).unwrap_or("/");
            let (status, ctype, payload): (&str, &str, Vec<u8>) = if path
                .starts_with("/oauth2/device_authorization")
            {
                (
                    "200 OK",
                    "application/json",
                    br#"{
                            "deviceCode": "dev-123",
                            "userCode": "ABCDE",
                            "verificationUri": "link.tidal.com",
                            "verificationUriComplete": "link.tidal.com/ABCDE",
                            "expiresIn": 300,
                            "interval": 1
                        }"#
                    .to_vec(),
                )
            } else if path.starts_with("/oauth2/token") {
                (
                    "200 OK",
                    "application/json",
                    br#"{
                            "access_token": "tok-live",
                            "refresh_token": "ref-live",
                            "token_type": "Bearer",
                            "expires_in": 3600,
                            "user": {"userId": 77, "countryCode": "US"}
                        }"#
                    .to_vec(),
                )
            } else if path.starts_with("/v1/tracks/4242/playbackinfopostpaywall") {
                let bts = format!(
                    r#"{{"mimeType":"audio/wav","codecs":"pcm","encryptionType":"NONE","urls":["{base_srv}/audio/track.wav"]}}"#
                );
                let b64 = base64::engine::general_purpose::STANDARD.encode(bts);
                let body = format!(
                    r#"{{"audioQuality":"HI_RES_LOSSLESS","manifestMimeType":"application/vnd.tidal.bts","manifest":"{b64}","bitDepth":24,"sampleRate":96000}}"#
                );
                ("200 OK", "application/json", body.into_bytes())
            } else if path.starts_with("/v1/tracks/4242") {
                (
                        "200 OK",
                        "application/json",
                        br#"{
                            "id": 4242,
                            "title": "Time",
                            "duration": 413,
                            "trackNumber": 4,
                            "audioQuality": "HI_RES_LOSSLESS",
                            "artists": [{"name": "Pink Floyd"}],
                            "album": {"title": "The Dark Side of the Moon", "cover": "1111-2222-3333"}
                        }"#
                        .to_vec(),
                    )
            } else if path.starts_with("/audio/track.wav") {
                ("200 OK", "audio/wav", (*wav).clone())
            } else {
                ("404 Not Found", "text/plain", b"not found".to_vec())
            };

            let hdr = format!(
                "HTTP/1.1 {status}\r\nContent-Type: {ctype}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                payload.len()
            );
            let _ = sock.write_all(hdr.as_bytes());
            let _ = sock.write_all(&payload);
            let _ = sock.flush();
        }
    });

    (base, handle)
}

#[test]
fn end_to_end_tidal_login_resolve_decode_dsp_pipe_and_status_json() {
    let frames = 4096usize;
    let wav = Arc::new(make_24bit_96k_wav(frames));
    let (base, srv) = spawn_mock_tidal_server(wav);

    let tmp = PathBuf::from(format!("/tmp/capstan-stream-test-{}", std::process::id()));
    let _ = fs::remove_dir_all(&tmp);
    fs::create_dir_all(&tmp).unwrap();

    // 1) Device-code OAuth login -> persists tidal-session.json with 0600 permissions
    let app = TidalAppConfig {
        client_id: "test-client".into(),
        client_secret: "test-secret".into(),
        redirect_uri: None,
        api_mode: Some(ApiMode::V1),
        scope: Some("r_usr+w_usr+w_sub".into()),
        login_base: format!("{base}/login"),
        auth_base: format!("{base}/oauth2"),
        api_base: format!("{base}/v1"),
        openapi_base: format!("{base}/v2"),
    };
    let mut client = TidalClient::new(app, Some(&tmp)).unwrap();
    let auth = client.start_device_login().unwrap();
    assert_eq!(auth.user_code, "ABCDE");
    let sess = client.poll_device_login(&auth).unwrap();
    assert_eq!(sess.country_code, "US");
    let sess_mode = fs::metadata(tmp.join("tidal-session.json"))
        .unwrap()
        .permissions()
        .mode()
        & 0o777;
    assert_eq!(sess_mode, 0o600);

    // 2) Resolve 24-bit / 96 kHz stream plan
    let plan = client.resolve_stream("4242", AudioQuality::HiRes).unwrap();
    assert_eq!(plan.track.artist, "Pink Floyd");
    assert_eq!(plan.track.title, "Time");
    assert_eq!(plan.sample_rate_hint, Some(96_000));
    assert_eq!(plan.bit_depth_hint, Some(24));

    // 3) Play through a mock capstan-dsp script that records CLI args and stdin PCM byte count
    let mock_dsp = tmp.join("mock-capstan-dsp.sh");
    let args_log = tmp.join("dsp-args.txt");
    let bytes_log = tmp.join("dsp-bytes.txt");
    let env_log = tmp.join("dsp-env.txt");
    fs::write(
        &mock_dsp,
        format!(
            "#!/bin/sh\necho \"$*\" > \"{}\"\n\
             echo \"$CAPSTAN_DSP_TRACK|$CAPSTAN_DSP_TRACK_SUFFIX|$CAPSTAN_DSP_TRACK_KBPS|$CAPSTAN_DSP_SET\" > \"{}\"\n\
             wc -c > \"{}\"\n",
            args_log.display(),
            env_log.display(),
            bytes_log.display()
        ),
    )
    .unwrap();
    fs::set_permissions(&mock_dsp, fs::Permissions::from_mode(0o755)).unwrap();

    let out_cfg = OutputConfig {
        kind: OutputKind::CapstanDsp,
        device: "hw:imxaudiocxd3778,0".into(),
        dsp_bin: mock_dsp.to_string_lossy().into_owned(),
        mpd_addr: "127.0.0.1:1".into(), // no MPD here: the handoff skips it, the device state is unknown
        dsee: true,                     // on, but a 96 kHz source: capstan-dsp is told DSEE off
        kbps_hint: None,
    };

    let st_file = status_path(&tmp);
    let mut status = StreamStatus::idle("dsp");
    status.active = true;
    status.service = Some(ServiceId::Tidal);
    status.service_label = Some("TIDAL".into());
    status.title = Some(plan.track.title.clone());
    status.artist = Some(plan.track.artist.clone());
    status.state = PlayState::Playing;

    let summary = play_http_source(
        &plan.source,
        &out_cfg,
        PlaybackControl::new(),
        |fmt, elapsed, _| {
            status.sample_rate = Some(fmt.sample_rate);
            status.bits = Some(fmt.bits);
            status.channels = Some(fmt.channels);
            status.codec = Some(fmt.codec.clone());
            status.elapsed_s = elapsed;
            write_status_atomic(&st_file, &status).unwrap();
        },
    )
    .unwrap();

    // Verify exact 24-bit / 96 kHz decode + exact stereo S32_LE byte count piped to capstan-dsp
    assert_eq!(summary.format.sample_rate, 96_000);
    assert_eq!(summary.format.bits, 24);
    assert_eq!(summary.frames_played, frames as u64);

    let dsp_args = fs::read_to_string(&args_log).unwrap();
    assert!(
        dsp_args.contains("--rate 96000 --format 32 --device hw:imxaudiocxd3778,0"),
        "unexpected capstan-dsp args: {dsp_args}"
    );
    assert_eq!(
        fs::read_to_string(&env_log).unwrap().trim(),
        "96000:24:2|wav||dsee=off",
        "capstan-dsp is told the stream's own track, and no DSEE for hi-res"
    );
    assert!(!summary.format.dsee);
    let piped_bytes: usize = fs::read_to_string(&bytes_log)
        .unwrap()
        .trim()
        .parse()
        .unwrap();
    assert_eq!(piped_bytes, frames * 2 * 4); // frames * stereo * 4 bytes (S32_LE)

    // Verify atomic stream.json contract (gold badge service_label = "TIDAL")
    let st_json: serde_json::Value =
        serde_json::from_str(&fs::read_to_string(&st_file).unwrap()).unwrap();
    assert_eq!(st_json["service"], "tidal");
    assert_eq!(st_json["service_label"], "TIDAL");
    assert_eq!(st_json["sample_rate"], 96_000);
    assert_eq!(st_json["bits"], 24);

    // 4) Also exercise NullSink cleanly on a second playback
    let null_cfg = OutputConfig {
        kind: OutputKind::Null,
        ..Default::default()
    };
    let s2 = play_http_source(
        &plan.source,
        &null_cfg,
        PlaybackControl::new(),
        |_, _, _| {},
    )
    .unwrap();
    assert_eq!(s2.frames_played, frames as u64);

    srv.join().unwrap();
    let _ = fs::remove_dir_all(&tmp);
}

#[test]
fn official_v2_pkce_search_and_track_manifests_end_to_end() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap().to_string();
    let base = format!("http://{addr}");
    let base_srv = base.clone();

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
            let mut content_len = 0usize;
            loop {
                let mut h = String::new();
                if reader.read_line(&mut h).unwrap_or(0) == 0 || h == "\r\n" {
                    break;
                }
                if let Some(rest) = h.to_ascii_lowercase().strip_prefix("content-length:") {
                    content_len = rest.trim().parse().unwrap_or(0);
                }
            }
            if content_len > 0 {
                let mut body = vec![0u8; content_len];
                let _ = reader.read_exact(&mut body);
            }
            let path = req_line.split_whitespace().nth(1).unwrap_or("/");
            let (ctype, body): (&str, String) = if path.starts_with("/oauth2/token") {
                (
                    "application/json",
                    r#"{"access_token":"v2-tok","refresh_token":"v2-ref","token_type":"Bearer","expires_in":3600,"user_id":99}"#.into(),
                )
            } else if path.starts_with("/v2/users/me") {
                (
                    "application/vnd.api+json",
                    r#"{"data":{"id":"99","type":"users","attributes":{"country":"PT"}}}"#.into(),
                )
            } else if path.starts_with("/v2/searchResults") {
                (
                    "application/vnd.api+json",
                    r#"{
                        "included": [
                            {"id":"a1","type":"artists","attributes":{"name":"Miles Davis"}},
                            {"id":"al1","type":"albums","attributes":{"title":"Kind of Blue","imageLinks":[{"href":"https://img/640.jpg"}]}},
                            {"id":"85905134","type":"tracks","attributes":{"title":"So What","duration":"PT9M22S","mediaTags":["HIRES_LOSSLESS"]},"relationships":{"artists":{"data":[{"id":"a1","type":"artists"}]},"albums":{"data":[{"id":"al1","type":"albums"}]}}}
                        ]
                    }"#.into(),
                )
            } else if path.starts_with("/v2/tracks/85905134") {
                (
                    "application/vnd.api+json",
                    r#"{
                        "data":{"id":"85905134","type":"tracks","attributes":{"title":"So What","duration":"PT9M22S","mediaTags":["HIRES_LOSSLESS"]},"relationships":{"artists":{"data":[{"id":"a1","type":"artists"}]},"albums":{"data":[{"id":"al1","type":"albums"}]}}},
                        "included":[
                            {"id":"a1","type":"artists","attributes":{"name":"Miles Davis"}},
                            {"id":"al1","type":"albums","attributes":{"title":"Kind of Blue"}}
                        ]
                    }"#.into(),
                )
            } else if path.starts_with("/v2/trackManifests/85905134") {
                let xml = format!(
                    r#"<MPD><Period><AdaptationSet mimeType="audio/mp4"><Representation codecs="flac" bandwidth="5000000"><SegmentTemplate initialization="{base_srv}/init.mp4" media="{base_srv}/$Number$.mp4" startNumber="1"><SegmentTimeline><S d="1000" r="1"/></SegmentTimeline></SegmentTemplate></Representation></AdaptationSet></Period></MPD>"#
                );
                let b64 = base64::engine::general_purpose::STANDARD.encode(xml);
                (
                    "application/vnd.api+json",
                    format!(
                        r#"{{"data":{{"id":"85905134","type":"trackManifests","attributes":{{"formats":["FLAC_HIRES"],"uri":"data:application/dash+xml;base64,{b64}"}}}}}}"#
                    ),
                )
            } else {
                ("text/plain", "not found".into())
            };

            let hdr = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: {ctype}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                body.len()
            );
            let _ = sock.write_all(hdr.as_bytes());
            let _ = sock.write_all(body.as_bytes());
            let _ = sock.flush();
        }
    });

    let tmp = PathBuf::from(format!(
        "/tmp/capstan-stream-v2-test-{}",
        std::process::id()
    ));
    let _ = fs::remove_dir_all(&tmp);
    fs::create_dir_all(&tmp).unwrap();

    let app = TidalAppConfig {
        client_id: "dev-client".into(),
        client_secret: "dev-secret".into(),
        redirect_uri: Some("http://127.0.0.1:8765/callback".into()),
        api_mode: Some(ApiMode::V2),
        scope: None,
        login_base: format!("{base}/login"),
        auth_base: format!("{base}/oauth2"),
        api_base: format!("{base}/v1"),
        openapi_base: format!("{base}/v2"),
    };
    let mut client = TidalClient::new(app, Some(&tmp)).unwrap();
    let ch = client.begin_pkce_login().unwrap();
    let sess = client.exchange_pkce_code(&ch, "auth-code-xyz").unwrap();
    assert_eq!(sess.country_code, "PT");
    assert_eq!(sess.api_mode, Some(ApiMode::V2));

    let hits = client.search_tracks("Kind of Blue", 5).unwrap();
    assert_eq!(hits.len(), 1);
    assert_eq!(hits[0].title, "So What");
    assert_eq!(hits[0].artist, "Miles Davis");
    assert_eq!(hits[0].duration_s, 562);

    let plan = client
        .resolve_stream("85905134", AudioQuality::HiRes)
        .unwrap();
    assert_eq!(plan.quality, "FLAC_HIRES");
    match plan.source {
        capstan_stream::provider::StreamSource::DashSegments { urls, codec, .. } => {
            assert_eq!(codec, "flac");
            assert_eq!(urls.len(), 3); // init + 2 segments
        }
        other => panic!("expected DashSegments, got {other:?}"),
    }

    srv.join().unwrap();
    let _ = fs::remove_dir_all(&tmp);
}

#[test]
fn qobuz_login_search_signed_url_and_decode_end_to_end() {
    use capstan_stream::qobuz::{QobuzAppConfig, QobuzClient, compute_file_url_sig};

    let frames = 2048usize;
    let wav = Arc::new(make_24bit_96k_wav(frames));
    let wav_srv = Arc::clone(&wav);

    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap().to_string();
    let base = format!("http://{addr}");
    let base_srv = base.clone();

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
            let mut content_len = 0usize;
            loop {
                let mut h = String::new();
                if reader.read_line(&mut h).unwrap_or(0) == 0 || h == "\r\n" {
                    break;
                }
                if let Some(rest) = h.to_ascii_lowercase().strip_prefix("content-length:") {
                    content_len = rest.trim().parse().unwrap_or(0);
                }
            }
            if content_len > 0 {
                let mut body = vec![0u8; content_len];
                let _ = reader.read_exact(&mut body);
            }
            let path = req_line.split_whitespace().nth(1).unwrap_or("/");
            let (status, ctype, payload): (&str, &str, Vec<u8>) = if path.starts_with("/user/login")
            {
                (
                    "200 OK",
                    "application/json",
                    br#"{"user_auth_token":"qtok-xyz","user":{"id":55,"country_code":"PT","credential":{"label":"Studio Sublime"}}}"#.to_vec(),
                )
            } else if path.starts_with("/track/search") {
                (
                    "200 OK",
                    "application/json",
                    br#"{"tracks":{"items":[{"id":9001,"title":"So What","duration":562,"track_number":1,"maximum_bit_depth":24,"maximum_sampling_rate":192.0,"hires_streamable":true,"performer":{"name":"Miles Davis"},"album":{"title":"Kind of Blue","image":{"large":"https://img/kob.jpg"}}}]}}"#.to_vec(),
                )
            } else if path.starts_with("/track/getFileUrl") {
                // Verify exact MD5 request_sig sent by QobuzClient
                let qs = path.split_once('?').map(|(_, q)| q).unwrap_or("");
                let mut ts = 0u64;
                let mut got_sig = String::new();
                for pair in qs.split('&') {
                    if let Some((k, v)) = pair.split_once('=') {
                        if k == "request_ts" {
                            ts = v.parse().unwrap_or(0);
                        } else if k == "request_sig" {
                            got_sig = v.to_string();
                        }
                    }
                }
                let expected = compute_file_url_sig("9001", 27, "stream", ts, "qsecret");
                assert_eq!(got_sig, expected, "Qobuz MD5 request_sig mismatch");
                let body = format!(
                    r#"{{"url":"{base_srv}/audio/9001.wav","format_id":27,"mime_type":"audio/wav","sampling_rate":96.0,"bit_depth":24,"sample":false}}"#
                );
                ("200 OK", "application/json", body.into_bytes())
            } else if path.starts_with("/track/get") {
                (
                    "200 OK",
                    "application/json",
                    br#"{"id":9001,"title":"So What","duration":562,"track_number":1,"maximum_bit_depth":24,"maximum_sampling_rate":192.0,"hires_streamable":true,"performer":{"name":"Miles Davis"},"album":{"title":"Kind of Blue","image":{"large":"https://img/kob.jpg"}}}"#.to_vec(),
                )
            } else if path.starts_with("/audio/9001.wav") {
                ("200 OK", "audio/wav", (*wav_srv).clone())
            } else {
                ("404 Not Found", "text/plain", b"not found".to_vec())
            };

            let hdr = format!(
                "HTTP/1.1 {status}\r\nContent-Type: {ctype}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                payload.len()
            );
            let _ = sock.write_all(hdr.as_bytes());
            let _ = sock.write_all(&payload);
            let _ = sock.flush();
        }
    });

    let tmp = PathBuf::from(format!(
        "/tmp/capstan-stream-qobuz-test-{}",
        std::process::id()
    ));
    let _ = fs::remove_dir_all(&tmp);
    fs::create_dir_all(&tmp).unwrap();

    let app = QobuzAppConfig {
        app_id: "qapp-1".into(),
        app_secret: "qsecret".into(),
        api_base: base,
    };
    let mut client = QobuzClient::new(app, Some(&tmp)).unwrap();
    let sess = client.login_email("test@example.com", "pw").unwrap();
    assert_eq!(sess.country_code, "PT");
    assert_eq!(sess.subscription.as_deref(), Some("Studio Sublime"));
    let sess_mode = fs::metadata(tmp.join("qobuz-session.json"))
        .unwrap()
        .permissions()
        .mode()
        & 0o777;
    assert_eq!(sess_mode, 0o600);

    let hits = client.search_tracks("Kind of Blue", 5).unwrap();
    assert_eq!(hits.len(), 1);
    assert_eq!(hits[0].service, ServiceId::Qobuz);
    assert_eq!(hits[0].title, "So What");
    assert_eq!(hits[0].quality_tag.as_deref(), Some("HIRES_LOSSLESS"));

    let plan = client.resolve_stream("9001", AudioQuality::HiRes).unwrap();
    assert_eq!(plan.quality, "HI_RES_96");
    assert_eq!(plan.sample_rate_hint, Some(96_000));
    assert_eq!(plan.bit_depth_hint, Some(24));

    let st_file = status_path(&tmp);
    let mut status = StreamStatus::idle("null");
    status.active = true;
    status.service = Some(ServiceId::Qobuz);
    status.service_label = Some(ServiceId::Qobuz.label().into());
    let summary = play_http_source(
        &plan.source,
        &OutputConfig {
            kind: OutputKind::Null,
            ..Default::default()
        },
        PlaybackControl::new(),
        |fmt, elapsed, _| {
            status.sample_rate = Some(fmt.sample_rate);
            status.bits = Some(fmt.bits);
            status.elapsed_s = elapsed;
            write_status_atomic(&st_file, &status).unwrap();
        },
    )
    .unwrap();
    assert_eq!(summary.frames_played, frames as u64);
    assert_eq!(summary.format.sample_rate, 96_000);
    assert_eq!(summary.format.bits, 24);
    let st_json: serde_json::Value =
        serde_json::from_str(&fs::read_to_string(&st_file).unwrap()).unwrap();
    assert_eq!(st_json["service"], "qobuz");
    assert_eq!(st_json["service_label"], "QOBUZ");

    srv.join().unwrap();
    let _ = fs::remove_dir_all(&tmp);
}

/// The stream DSEE setting on and a 44.1 kHz source under `--output auto` with MPD on bit-perfect (here: no MPD at
/// all): the track goes through capstan-dsp, which is told the track and dsee=on.
#[test]
fn auto_with_stream_dsee_sends_a_cd_rate_track_through_capstan_dsp() {
    let tmp = PathBuf::from(format!(
        "/tmp/capstan-stream-dsee-test-{}",
        std::process::id()
    ));
    let _ = fs::remove_dir_all(&tmp);
    fs::create_dir_all(&tmp).unwrap();
    let mock_dsp = tmp.join("mock-capstan-dsp.sh");
    let env_log = tmp.join("dsp-env.txt");
    let bytes_log = tmp.join("dsp-bytes.txt");
    fs::write(
        &mock_dsp,
        format!(
            "#!/bin/sh\necho \"$CAPSTAN_DSP_TRACK|$CAPSTAN_DSP_TRACK_SUFFIX|$CAPSTAN_DSP_TRACK_KBPS|$CAPSTAN_DSP_SET\" > \"{}\"\n\
             wc -c > \"{}\"\n",
            env_log.display(),
            bytes_log.display()
        ),
    )
    .unwrap();
    fs::set_permissions(&mock_dsp, fs::Permissions::from_mode(0o755)).unwrap();
    let frames = 4096;
    let cfg = OutputConfig {
        kind: OutputKind::Auto,
        dsp_bin: mock_dsp.to_string_lossy().into_owned(),
        mpd_addr: "127.0.0.1:1".into(),
        dsee: true,
        kbps_hint: Some(320),
        ..Default::default()
    };
    let mut seen_dsee = false;
    let summary = decode_and_play_reader(
        Box::new(std::io::Cursor::new(make_24bit_wav(44_100, frames))),
        Some("audio/wav"),
        &cfg,
        PlaybackControl::new(),
        |fmt, _, _| seen_dsee |= fmt.dsee,
    )
    .unwrap();
    assert!(
        summary.format.dsee && seen_dsee,
        "the progress callback (stream.json dsee_active) sees it"
    );
    assert_eq!(
        fs::read_to_string(&env_log).unwrap().trim(),
        "44100:24:2|wav||dsee=on",
        "lossless: no kbps"
    );
    let piped: usize = fs::read_to_string(&bytes_log)
        .unwrap()
        .trim()
        .parse()
        .unwrap();
    assert_eq!(piped, frames * 2 * 4);
    let _ = fs::remove_dir_all(&tmp);
}

#[test]
fn capstan_dsp_pause_clears_device_held_and_reopens_on_resume() {
    let tmp = PathBuf::from(format!(
        "/tmp/capstan-stream-pause-test-{}",
        std::process::id()
    ));
    let _ = fs::remove_dir_all(&tmp);
    fs::create_dir_all(&tmp).unwrap();
    let mock_dsp = tmp.join("mock-capstan-dsp.sh");
    let spawns_log = tmp.join("spawns.txt");
    fs::write(
        &mock_dsp,
        format!(
            "#!/bin/sh\necho spawn >> \"{}\"\ncat >/dev/null\n",
            spawns_log.display()
        ),
    )
    .unwrap();
    fs::set_permissions(&mock_dsp, fs::Permissions::from_mode(0o755)).unwrap();

    // Enough frames so playback pauses mid-stream before EOF.
    let frames = 44_100;
    let wav = make_24bit_wav(44_100, frames);
    let cfg = OutputConfig {
        kind: OutputKind::CapstanDsp,
        dsp_bin: mock_dsp.to_string_lossy().into_owned(),
        mpd_addr: "127.0.0.1:1".into(),
        ..Default::default()
    };

    let ctrl = PlaybackControl::new();
    let ctrl_cb = ctrl.clone();
    let spawns_check = spawns_log.clone();
    let mut paused_once = false;
    let mut saw_held_false_while_paused = false;
    let mut saw_held_true_after_resume = false;

    let summary = decode_and_play_reader(
        Box::new(std::io::Cursor::new(wav)),
        Some("audio/wav"),
        &cfg,
        ctrl.clone(),
        |_fmt, _elapsed, paused| {
            if !paused && !paused_once {
                paused_once = true;
                assert!(ctrl_cb.device_held(), "device must be held when playing");
                // Wait briefly for the first mock-capstan-dsp child to record its startup before SIGKILLing on pause.
                for _ in 0..100 {
                    if fs::read_to_string(&spawns_check).is_ok_and(|s| !s.is_empty()) {
                        break;
                    }
                    thread::sleep(std::time::Duration::from_millis(5));
                }
                ctrl_cb.pause();
            } else if paused {
                // CapstanDspSink::pause_hold() must immediately release device_held (not wait 30s).
                if !ctrl_cb.device_held() {
                    saw_held_false_while_paused = true;
                    ctrl_cb.resume();
                }
            } else if saw_held_false_while_paused && ctrl_cb.device_held() {
                saw_held_true_after_resume = true;
            }
        },
    )
    .unwrap();

    assert_eq!(summary.frames_played, frames as u64);
    assert!(
        saw_held_false_while_paused,
        "device_held must become false immediately on CapstanDsp pause"
    );
    assert!(
        saw_held_true_after_resume,
        "device_held must return to true after reopening sink on resume"
    );
    let spawns = fs::read_to_string(&spawns_log).unwrap();
    assert_eq!(
        spawns.lines().count(),
        2,
        "capstan-dsp should spawn once initially and once on resume"
    );
    let _ = fs::remove_dir_all(&tmp);
}
