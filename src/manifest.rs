// SPDX-License-Identifier: MIT
use base64::Engine;
use quick_xml::Reader;
use quick_xml::events::Event;
use serde::Deserialize;

use crate::error::{Result, StreamError};
use crate::provider::StreamSource;

#[derive(Debug, Deserialize)]
struct BtsManifest {
    #[serde(rename = "mimeType")]
    mime_type: String,
    codecs: String,
    #[serde(rename = "encryptionType")]
    encryption_type: Option<String>,
    urls: Vec<String>,
}

/// Decode a TIDAL base64-encoded playback manifest (`application/vnd.tidal.bts` or `application/dash+xml`).
pub fn parse_tidal_manifest(manifest_mime: &str, manifest_b64: &str) -> Result<StreamSource> {
    let raw = base64::engine::general_purpose::STANDARD
        .decode(manifest_b64.trim())
        .map_err(|e| StreamError::Manifest(format!("invalid base64 manifest: {e}")))?;
    let text = String::from_utf8(raw)
        .map_err(|e| StreamError::Manifest(format!("manifest is not UTF-8: {e}")))?;

    match manifest_mime.trim().to_ascii_lowercase().as_str() {
        "application/vnd.tidal.bts" => parse_bts_json(&text),
        "application/dash+xml" => parse_dash_mpd(&text),
        other => Err(StreamError::Manifest(format!(
            "unsupported TIDAL manifest MIME type: {other}"
        ))),
    }
}

fn parse_bts_json(text: &str) -> Result<StreamSource> {
    let bts: BtsManifest = serde_json::from_str(text)
        .map_err(|e| StreamError::Manifest(format!("invalid BTS manifest JSON: {e}")))?;
    if let Some(enc) = bts.encryption_type.as_deref() {
        if !enc.eq_ignore_ascii_case("NONE") && !enc.is_empty() {
            return Err(StreamError::Manifest(format!(
                "encrypted BTS streams ({enc}) are not supported"
            )));
        }
    }
    let url = bts
        .urls
        .into_iter()
        .next()
        .ok_or_else(|| StreamError::Manifest("BTS manifest contains no URLs".into()))?;
    Ok(StreamSource::DirectUrl {
        url,
        mime: bts.mime_type,
        codec: bts.codecs,
    })
}

fn codec_supported(codec: Option<&str>, mime: Option<&str>) -> bool {
    if let Some(m) = mime {
        let ml = m.to_ascii_lowercase();
        if ml.starts_with("video/") || ml.starts_with("text/") || ml.starts_with("image/") {
            return false;
        }
    }
    let Some(c) = codec else {
        return true;
    };
    let cl = c.trim().to_ascii_lowercase();
    if cl.is_empty() {
        return true;
    }
    // Reject Dolby Atmos / AC-3 / AC-4 / MPEG-H / video codecs that Symphonia cannot decode.
    for unsupported in [
        "ec-3", "ac-3", "ac-4", "mhm1", "mha1", "avc1", "hvc1", "hev1", "dvhe", "vp09", "av01",
    ] {
        if cl.starts_with(unsupported) {
            return false;
        }
    }
    true
}

fn resolve_dash_url(base: Option<&str>, raw: &str) -> String {
    if raw.starts_with("http://") || raw.starts_with("https://") {
        return raw.to_string();
    }
    let Some(b) = base.filter(|s| !s.is_empty()) else {
        return raw.to_string();
    };
    if raw.starts_with('/') {
        if let Some(scheme_end) = b.find("://") {
            if let Some(rel_slash) = b[scheme_end + 3..].find('/') {
                return format!("{}{}", &b[..scheme_end + 3 + rel_slash], raw);
            }
            return format!("{b}{raw}");
        }
    }
    if b.ends_with('/') {
        format!("{b}{raw}")
    } else if let Some(slash) = b.rfind('/') {
        if let Some(scheme_end) = b.find("://") {
            if slash <= scheme_end + 2 {
                return format!("{b}/{raw}");
            }
        }
        format!("{}{raw}", &b[..=slash])
    } else {
        format!("{b}/{raw}")
    }
}

/// Resolve nested DASH `<BaseURL>` elements in RFC 3986 / ISO 23009-1 hierarchy order
/// (`MPD` -> `Period` -> `AdaptationSet` -> `Representation`).
fn chain_base_urls(levels: &[Option<&str>]) -> Option<String> {
    let mut acc: Option<String> = None;
    for level in levels.iter().flatten() {
        let s = level.trim();
        if s.is_empty() {
            continue;
        }
        acc = Some(resolve_dash_url(acc.as_deref(), s));
    }
    acc
}

#[derive(Default, Clone)]
struct DashTemplate {
    init: Option<String>,
    media: Option<String>,
    start: u64,
    timescale: u64,
    fixed_duration: u64,
    durations: Vec<u64>,
    times: Vec<u64>,
    next_time: u64,
}

impl DashTemplate {
    fn new() -> Self {
        Self {
            start: 1,
            ..Default::default()
        }
    }

    fn push_timeline_entry(&mut self, t: Option<u64>, dur: u64, count: usize) {
        if let Some(explicit_t) = t {
            self.next_time = explicit_t;
        }
        for _ in 0..count {
            self.times.push(self.next_time);
            self.durations.push(dur);
            self.next_time = self.next_time.saturating_add(dur);
        }
    }

    fn resolve_durations(&self, total_duration_s: Option<f64>) -> (u64, Vec<u64>, Vec<u64>) {
        if !self.durations.is_empty() {
            return (self.timescale, self.durations.clone(), self.times.clone());
        }
        if self.fixed_duration > 0 && self.timescale > 0 {
            if let Some(total_s) = total_duration_s.filter(|d| d.is_finite() && *d > 0.0) {
                let seg_s = self.fixed_duration as f64 / self.timescale as f64;
                if seg_s > 0.0 {
                    let count = (total_s / seg_s).ceil().max(1.0) as usize;
                    let times: Vec<u64> = (0..count)
                        .map(|i| (i as u64).saturating_mul(self.fixed_duration))
                        .collect();
                    return (self.timescale, vec![self.fixed_duration; count], times);
                }
            }
        }
        (self.timescale, Vec::new(), Vec::new())
    }
}

struct ChosenDash {
    init_url: String,
    media_tpl: String,
    start: u64,
    timescale: u64,
    durations: Vec<u64>,
    times: Vec<u64>,
    mime: String,
    codec: String,
    bandwidth: u64,
}

/// Compute the 0-based media segment index (where `urls[0]` is init and `urls[1 + idx]` is the
/// target media segment) and its start time in seconds for seeking a DASH stream to `position_s`.
///
/// Supports per-segment `SegmentTimeline` durations (`timescale > 0`), fixed `duration/timescale`
/// templates, and proportional fallback when `timescale == 0` but `track_duration_s > 0.0`.
pub fn dash_seek_target(
    media_segment_count: usize,
    timescale: u64,
    segment_durations: &[u64],
    track_duration_s: f64,
    position_s: f64,
) -> Option<(usize, f64)> {
    if media_segment_count == 0 || !position_s.is_finite() || position_s < 0.0 {
        return None;
    }
    if position_s == 0.0 {
        return Some((0, 0.0));
    }
    if timescale > 0 && segment_durations.len() == media_segment_count {
        let mut acc: u64 = 0;
        for (idx, &dur) in segment_durations.iter().enumerate() {
            let start_s = acc as f64 / timescale as f64;
            acc = acc.saturating_add(dur);
            let end_s = acc as f64 / timescale as f64;
            if position_s < end_s || idx + 1 == media_segment_count {
                return Some((idx, start_s));
            }
        }
    }
    if track_duration_s.is_finite() && track_duration_s > 0.0 {
        if segment_durations.len() == media_segment_count {
            let total_ticks: u64 = segment_durations.iter().copied().sum();
            if total_ticks > 0 {
                let frac = (position_s / track_duration_s).clamp(0.0, 1.0);
                let target_ticks = frac * (total_ticks as f64);
                let mut acc: u64 = 0;
                for (idx, &dur) in segment_durations.iter().enumerate() {
                    let start_s = (acc as f64 / total_ticks as f64) * track_duration_s;
                    acc = acc.saturating_add(dur);
                    if target_ticks < acc as f64 || idx + 1 == media_segment_count {
                        return Some((idx, start_s));
                    }
                }
            }
        }
        let seg_len = track_duration_s / (media_segment_count as f64);
        if seg_len > 0.0 {
            let idx = ((position_s / seg_len).floor() as usize).min(media_segment_count - 1);
            return Some((idx, idx as f64 * seg_len));
        }
    }
    None
}

/// Parse ISO-8601 duration strings like `PT3M45.5S` or `PT1H2M3.25S` into fractional seconds.
fn parse_iso8601_duration_f64(s: &str) -> Option<f64> {
    let s = s.trim().strip_prefix('P')?.trim_start_matches('T');
    let mut total = 0.0f64;
    let mut num_buf = String::new();
    let mut saw_unit = false;
    for ch in s.chars() {
        if ch.is_ascii_digit() || ch == '.' || ch == ',' {
            num_buf.push(if ch == ',' { '.' } else { ch });
        } else {
            let val = num_buf.parse::<f64>().ok()?;
            num_buf.clear();
            saw_unit = true;
            match ch {
                'H' => total += val * 3600.0,
                'M' => total += val * 60.0,
                'S' => total += val,
                _ => return None,
            }
        }
    }
    (saw_unit && total.is_finite() && total > 0.0).then_some(total)
}

/// Parse a TIDAL DASH-MPD XML manifest into an ordered list of segment URLs:
/// `[initialization_url, segment_start, segment_start+1, ...]`.
///
/// Supports nested `<BaseURL>` chaining (MPD/Period/AdaptationSet/Representation),
/// `SegmentTemplate` with `$Number$` (and `$Number%0Nd$`), `$RepresentationID$`,
/// `SegmentTimeline` `<S d="..." r="..." t="..."/>` expansion, and fixed `duration`/`timescale`.
pub fn parse_dash_mpd(xml: &str) -> Result<StreamSource> {
    let mut reader = Reader::from_str(xml);
    reader.config_mut().trim_text(true);

    let mut best: Option<ChosenDash> = None;

    // Fallback for a valid audio AdaptationSet that carries a SegmentTemplate with no Representation children.
    let mut saw_any_rep = false;
    let mut adapt_had_rep = false;
    let mut fallback_adapt: Option<ChosenDash> = None;

    // Outer (MPD / Period / AdaptationSet / Representation) state.
    let mut mpd_duration_s: Option<f64> = None;
    let mut period_duration_s: Option<f64> = None;
    let mut mpd_base_url: Option<String> = None;
    let mut period_base_url: Option<String> = None;
    let mut adapt_base_url: Option<String> = None;
    let mut rep_base_url: Option<String> = None;
    let mut in_base_url = false;
    let mut base_url_buf = String::new();
    let mut in_period = false;
    let mut in_adapt = false;
    let mut adapt_is_audio = true;
    let mut adapt_mime: Option<String> = None;
    let mut adapt_codec: Option<String> = None;
    let mut adapt_tpl = DashTemplate::new();

    let mut in_timeline = false;
    let mut in_rep = false;
    let mut rep_id: Option<String> = None;
    let mut rep_mime: Option<String> = None;
    let mut rep_codec: Option<String> = None;
    let mut rep_bw: u64 = 0;
    let mut cur_tpl = DashTemplate::new();

    let mut consider_rep = |rep_id: &Option<String>,
                            rep_mime: &Option<String>,
                            rep_codec: &Option<String>,
                            rep_bw: u64,
                            cur_tpl: &DashTemplate,
                            rep_base_url: &Option<String>,
                            adapt_is_audio: bool,
                            adapt_tpl: &DashTemplate,
                            adapt_base_url: &Option<String>,
                            period_base_url: &Option<String>,
                            mpd_base_url: &Option<String>,
                            total_dur_s: Option<f64>| {
        if !adapt_is_audio || !codec_supported(rep_codec.as_deref(), rep_mime.as_deref()) {
            return;
        }
        let Some(raw_init) = cur_tpl.init.as_ref().or(adapt_tpl.init.as_ref()) else {
            return;
        };
        let Some(raw_media) = cur_tpl.media.as_ref().or(adapt_tpl.media.as_ref()) else {
            return;
        };
        let needs_rid =
            raw_init.contains("$RepresentationID$") || raw_media.contains("$RepresentationID$");
        let rid = rep_id.as_deref().map(str::trim).filter(|s| !s.is_empty());
        if needs_rid && rid.is_none() {
            return;
        }
        let (cur_ts, cur_durs, cur_times) = cur_tpl.resolve_durations(total_dur_s);
        let (adapt_ts, adapt_durs, adapt_times) = adapt_tpl.resolve_durations(total_dur_s);
        let (use_ts, use_durs, use_times) = if !cur_durs.is_empty() {
            (
                if cur_ts > 0 { cur_ts } else { adapt_ts },
                cur_durs,
                cur_times,
            )
        } else {
            (adapt_ts, adapt_durs, adapt_times)
        };
        if use_durs.is_empty() || best.as_ref().is_some_and(|b| rep_bw < b.bandwidth) {
            return;
        }
        let use_start = if cur_tpl.media.is_some() {
            cur_tpl.start
        } else {
            adapt_tpl.start
        };
        let base = chain_base_urls(&[
            mpd_base_url.as_deref(),
            period_base_url.as_deref(),
            adapt_base_url.as_deref(),
            rep_base_url.as_deref(),
        ]);
        let rid_str = rid.unwrap_or("");
        let init_sub = raw_init.replace("$RepresentationID$", rid_str);
        let media_sub = raw_media.replace("$RepresentationID$", rid_str);
        best = Some(ChosenDash {
            init_url: resolve_dash_url(base.as_deref(), &init_sub),
            media_tpl: resolve_dash_url(base.as_deref(), &media_sub),
            start: use_start,
            timescale: use_ts,
            durations: use_durs,
            times: use_times,
            mime: rep_mime.clone().unwrap_or_else(|| "audio/mp4".into()),
            codec: rep_codec.clone().unwrap_or_else(|| "flac".into()),
            bandwidth: rep_bw,
        });
    };

    let mut buf = Vec::new();
    loop {
        match reader.read_event_into(&mut buf) {
            Ok(Event::Start(ref e)) => {
                let tag = String::from_utf8_lossy(e.local_name().as_ref()).to_string();
                match tag.as_str() {
                    "MPD" => {
                        mpd_duration_s = attr_str(e, b"mediaPresentationDuration")
                            .as_deref()
                            .and_then(parse_iso8601_duration_f64);
                    }
                    "BaseURL" => {
                        in_base_url = true;
                        base_url_buf.clear();
                    }
                    "Period" => {
                        in_period = true;
                        period_base_url = None;
                        period_duration_s = attr_str(e, b"duration")
                            .as_deref()
                            .and_then(parse_iso8601_duration_f64);
                    }
                    "AdaptationSet" => {
                        in_adapt = true;
                        adapt_had_rep = false;
                        let ct = attr_str(e, b"contentType");
                        adapt_mime = attr_str(e, b"mimeType");
                        adapt_codec = attr_str(e, b"codecs");
                        adapt_is_audio = ct
                            .as_deref()
                            .map(|s| s.eq_ignore_ascii_case("audio"))
                            .unwrap_or(true)
                            && codec_supported(adapt_codec.as_deref(), adapt_mime.as_deref());
                        adapt_base_url = None;
                        adapt_tpl = DashTemplate::new();
                    }
                    "Representation" => {
                        saw_any_rep = true;
                        adapt_had_rep = true;
                        in_rep = true;
                        rep_id = attr_str(e, b"id");
                        rep_mime = attr_str(e, b"mimeType").or_else(|| adapt_mime.clone());
                        rep_codec = attr_str(e, b"codecs").or_else(|| adapt_codec.clone());
                        rep_bw = attr_str(e, b"bandwidth")
                            .and_then(|s| s.parse().ok())
                            .unwrap_or(1);
                        rep_base_url = None;
                        cur_tpl = DashTemplate::new();
                    }
                    "SegmentTemplate" => {
                        let tpl = if in_rep { &mut cur_tpl } else { &mut adapt_tpl };
                        tpl.init = attr_str(e, b"initialization");
                        tpl.media = attr_str(e, b"media");
                        tpl.start = attr_str(e, b"startNumber")
                            .and_then(|s| s.parse().ok())
                            .unwrap_or(1);
                        tpl.timescale = attr_str(e, b"timescale")
                            .and_then(|s| s.parse().ok())
                            .unwrap_or(0);
                        tpl.fixed_duration = attr_str(e, b"duration")
                            .and_then(|s| s.parse().ok())
                            .unwrap_or(0);
                    }
                    "SegmentTimeline" => in_timeline = true,
                    "S" if in_timeline => {
                        let repeat: i64 =
                            attr_str(e, b"r").and_then(|s| s.parse().ok()).unwrap_or(0);
                        if repeat < 0 {
                            return Err(StreamError::Manifest(
                                "unbounded negative SegmentTimeline r is not supported".into(),
                            ));
                        }
                        let t_attr: Option<u64> = attr_str(e, b"t").and_then(|s| s.parse().ok());
                        let dur: u64 = attr_str(e, b"d").and_then(|s| s.parse().ok()).unwrap_or(0);
                        let count = 1usize + (repeat as usize);
                        let tpl = if in_rep { &mut cur_tpl } else { &mut adapt_tpl };
                        tpl.push_timeline_entry(t_attr, dur, count);
                    }
                    _ => {}
                }
            }
            Ok(Event::Empty(ref e)) => {
                let tag = String::from_utf8_lossy(e.local_name().as_ref()).to_string();
                match tag.as_str() {
                    "Representation" => {
                        // Self-closing <Representation .../> inheriting AdaptationSet SegmentTemplate.
                        saw_any_rep = true;
                        adapt_had_rep = true;
                        let eid = attr_str(e, b"id");
                        let emime = attr_str(e, b"mimeType").or_else(|| adapt_mime.clone());
                        let ecodec = attr_str(e, b"codecs").or_else(|| adapt_codec.clone());
                        let ebw = attr_str(e, b"bandwidth")
                            .and_then(|s| s.parse().ok())
                            .unwrap_or(1);
                        let empty_tpl = DashTemplate::new();
                        consider_rep(
                            &eid,
                            &emime,
                            &ecodec,
                            ebw,
                            &empty_tpl,
                            &None,
                            adapt_is_audio,
                            &adapt_tpl,
                            &adapt_base_url,
                            &period_base_url,
                            &mpd_base_url,
                            period_duration_s.or(mpd_duration_s),
                        );
                    }
                    "SegmentTemplate" => {
                        let tpl = if in_rep { &mut cur_tpl } else { &mut adapt_tpl };
                        tpl.init = attr_str(e, b"initialization");
                        tpl.media = attr_str(e, b"media");
                        tpl.start = attr_str(e, b"startNumber")
                            .and_then(|s| s.parse().ok())
                            .unwrap_or(1);
                        tpl.timescale = attr_str(e, b"timescale")
                            .and_then(|s| s.parse().ok())
                            .unwrap_or(0);
                        tpl.fixed_duration = attr_str(e, b"duration")
                            .and_then(|s| s.parse().ok())
                            .unwrap_or(0);
                    }
                    "S" if in_timeline => {
                        let repeat: i64 =
                            attr_str(e, b"r").and_then(|s| s.parse().ok()).unwrap_or(0);
                        if repeat < 0 {
                            return Err(StreamError::Manifest(
                                "unbounded negative SegmentTimeline r is not supported".into(),
                            ));
                        }
                        let t_attr: Option<u64> = attr_str(e, b"t").and_then(|s| s.parse().ok());
                        let dur: u64 = attr_str(e, b"d").and_then(|s| s.parse().ok()).unwrap_or(0);
                        let count = 1usize + (repeat as usize);
                        let tpl = if in_rep { &mut cur_tpl } else { &mut adapt_tpl };
                        tpl.push_timeline_entry(t_attr, dur, count);
                    }
                    _ => {}
                }
            }
            Ok(Event::Text(ref e)) if in_base_url => {
                if let Ok(txt) = e.unescape() {
                    base_url_buf.push_str(&txt);
                }
            }
            Ok(Event::End(ref e)) => {
                let tag = String::from_utf8_lossy(e.local_name().as_ref()).to_string();
                match tag.as_str() {
                    "BaseURL" => {
                        in_base_url = false;
                        let s = base_url_buf.trim().to_string();
                        base_url_buf.clear();
                        if !s.is_empty() {
                            // Keep the first sibling <BaseURL> at each hierarchy level (additional
                            // siblings are mirror alternatives, not chained subpaths).
                            if in_rep {
                                if rep_base_url.is_none() {
                                    rep_base_url = Some(s);
                                }
                            } else if in_adapt {
                                if adapt_base_url.is_none() {
                                    adapt_base_url = Some(s);
                                }
                            } else if in_period {
                                if period_base_url.is_none() {
                                    period_base_url = Some(s);
                                }
                            } else if mpd_base_url.is_none() {
                                mpd_base_url = Some(s);
                            }
                        }
                    }
                    "SegmentTimeline" => in_timeline = false,
                    "Period" => {
                        in_period = false;
                        period_base_url = None;
                        period_duration_s = None;
                    }
                    "AdaptationSet" => {
                        let (ts, durs, times) =
                            adapt_tpl.resolve_durations(period_duration_s.or(mpd_duration_s));
                        if adapt_is_audio
                            && !adapt_had_rep
                            && fallback_adapt.is_none()
                            && !durs.is_empty()
                        {
                            if let (Some(raw_init), Some(raw_media)) =
                                (&adapt_tpl.init, &adapt_tpl.media)
                            {
                                if !raw_init.contains("$RepresentationID$")
                                    && !raw_media.contains("$RepresentationID$")
                                {
                                    let base = chain_base_urls(&[
                                        mpd_base_url.as_deref(),
                                        period_base_url.as_deref(),
                                        adapt_base_url.as_deref(),
                                    ]);
                                    fallback_adapt = Some(ChosenDash {
                                        init_url: resolve_dash_url(base.as_deref(), raw_init),
                                        media_tpl: resolve_dash_url(base.as_deref(), raw_media),
                                        start: adapt_tpl.start,
                                        timescale: ts,
                                        durations: durs,
                                        times,
                                        mime: adapt_mime
                                            .clone()
                                            .unwrap_or_else(|| "audio/mp4".into()),
                                        codec: adapt_codec.clone().unwrap_or_else(|| "flac".into()),
                                        bandwidth: 0,
                                    });
                                }
                            }
                        }
                        in_adapt = false;
                        adapt_base_url = None;
                        adapt_codec = None;
                    }
                    "Representation" if in_rep => {
                        consider_rep(
                            &rep_id,
                            &rep_mime,
                            &rep_codec,
                            rep_bw,
                            &cur_tpl,
                            &rep_base_url,
                            adapt_is_audio,
                            &adapt_tpl,
                            &adapt_base_url,
                            &period_base_url,
                            &mpd_base_url,
                            period_duration_s.or(mpd_duration_s),
                        );
                        in_rep = false;
                        rep_base_url = None;
                    }
                    _ => {}
                }
            }
            Ok(Event::Eof) => break,
            Err(e) => {
                return Err(StreamError::Manifest(format!(
                    "malformed DASH MPD XML: {e}"
                )));
            }
            _ => {}
        }
        buf.clear();
    }

    let chosen = if let Some(b) = best {
        b
    } else if !saw_any_rep {
        fallback_adapt.ok_or_else(|| {
            StreamError::Manifest("DASH MPD missing supported audio SegmentTemplate".into())
        })?
    } else {
        return Err(StreamError::Manifest(
            "DASH MPD contains no supported audio representation".into(),
        ));
    };

    if chosen.init_url.contains("$RepresentationID$")
        || chosen.media_tpl.contains("$RepresentationID$")
    {
        return Err(StreamError::Manifest(
            "DASH MPD template contains unexpanded $RepresentationID$".into(),
        ));
    }
    if chosen.durations.is_empty() {
        return Err(StreamError::Manifest(
            "DASH MPD SegmentTimeline produced 0 segments".into(),
        ));
    }

    let mut urls = Vec::with_capacity(1 + chosen.durations.len());
    urls.push(chosen.init_url);
    for idx in 0..chosen.durations.len() {
        let num = chosen.start + (idx as u64);
        let seg_time = chosen.times.get(idx).copied().unwrap_or(0);
        let expanded = expand_token_template(
            &expand_number_template(&chosen.media_tpl, num),
            "Time",
            seg_time,
        );
        urls.push(expanded);
    }

    Ok(StreamSource::DashSegments {
        urls,
        mime: chosen.mime,
        codec: chosen.codec,
        timescale: chosen.timescale,
        segment_durations: chosen.durations,
    })
}

fn attr_str(e: &quick_xml::events::BytesStart<'_>, name: &[u8]) -> Option<String> {
    for attr in e.attributes().flatten() {
        if attr.key.as_ref() == name {
            if let Ok(val) = attr.unescape_value() {
                return Some(val.into_owned());
            }
        }
    }
    None
}

fn expand_token_template(tpl: &str, token: &str, value: u64) -> String {
    let exact = format!("${token}$");
    if tpl.contains(&exact) {
        return tpl.replace(&exact, &value.to_string());
    }
    // Support printf-style width specifiers like $Number%05d$ or $Time%08d$
    let prefix = format!("${token}%");
    if let Some(start) = tpl.find(&prefix) {
        let after = start + prefix.len();
        if let Some(rel_end) = tpl[after..].find("d$") {
            let width_str = &tpl[after..after + rel_end];
            if let Ok(width) = width_str.parse::<usize>() {
                let formatted = format!("{value:0width$}");
                let end = after + rel_end + 2;
                let mut out = String::with_capacity(tpl.len() + 8);
                out.push_str(&tpl[..start]);
                out.push_str(&formatted);
                out.push_str(&tpl[end..]);
                return out;
            }
        }
    }
    tpl.to_string()
}

fn expand_number_template(tpl: &str, number: u64) -> String {
    expand_token_template(tpl, "Number", number)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_bts_flac_manifest() {
        let json = r#"{
            "mimeType": "audio/flac",
            "codecs": "flac",
            "encryptionType": "NONE",
            "urls": ["https://cdn.example/track.flac?token=abc"]
        }"#;
        let b64 = base64::engine::general_purpose::STANDARD.encode(json);
        let src = parse_tidal_manifest("application/vnd.tidal.bts", &b64).unwrap();
        assert_eq!(
            src,
            StreamSource::DirectUrl {
                url: "https://cdn.example/track.flac?token=abc".into(),
                mime: "audio/flac".into(),
                codec: "flac".into(),
            }
        );
    }

    #[test]
    fn rejects_encrypted_bts_manifest() {
        let json = r#"{
            "mimeType": "audio/flac",
            "codecs": "flac",
            "encryptionType": "OLD_AES",
            "urls": ["https://cdn.example/track.flac"]
        }"#;
        let b64 = base64::engine::general_purpose::STANDARD.encode(json);
        assert!(parse_tidal_manifest("application/vnd.tidal.bts", &b64).is_err());
    }

    #[test]
    fn parses_hires_dash_mpd_with_segment_timeline() {
        let xml = r#"<?xml version="1.0" encoding="UTF-8"?>
        <MPD xmlns="urn:mpeg:dash:schema:mpd:2011">
          <Period>
            <AdaptationSet mimeType="audio/mp4" contentType="audio">
              <Representation id="0" codecs="flac" bandwidth="5600000">
                <SegmentTemplate timescale="192000"
                    initialization="https://cdn.example/0.mp4?sig=a&amp;b=1"
                    media="https://cdn.example/$Number$.mp4?sig=a&amp;b=1"
                    startNumber="1">
                  <SegmentTimeline>
                    <S d="768000" r="2"/>
                    <S d="384000"/>
                  </SegmentTimeline>
                </SegmentTemplate>
              </Representation>
            </AdaptationSet>
          </Period>
        </MPD>"#;
        let b64 = base64::engine::general_purpose::STANDARD.encode(xml);
        let src = parse_tidal_manifest("application/dash+xml", &b64).unwrap();
        assert_eq!(
            src,
            StreamSource::DashSegments {
                urls: vec![
                    "https://cdn.example/0.mp4?sig=a&b=1".into(),
                    "https://cdn.example/1.mp4?sig=a&b=1".into(),
                    "https://cdn.example/2.mp4?sig=a&b=1".into(),
                    "https://cdn.example/3.mp4?sig=a&b=1".into(),
                    "https://cdn.example/4.mp4?sig=a&b=1".into(),
                ],
                mime: "audio/mp4".into(),
                codec: "flac".into(),
                timescale: 192_000,
                segment_durations: vec![768_000, 768_000, 768_000, 384_000],
            }
        );
    }

    #[test]
    fn expands_zero_padded_dash_numbers() {
        assert_eq!(
            expand_number_template("https://cdn.example/seg-$Number%05d$.m4s", 12),
            "https://cdn.example/seg-00012.m4s"
        );
    }

    #[test]
    fn resolves_base_url_rep_id_self_closing_and_skips_atmos() {
        let xml = r#"<?xml version="1.0" encoding="UTF-8"?>
<MPD xmlns="urn:mpeg:dash:schema:mpd:2011">
  <BaseURL>https://cdn.tidal.example/audio/</BaseURL>
  <Period>
    <AdaptationSet mimeType="audio/mp4" contentType="audio">
      <SegmentTemplate initialization="$RepresentationID$/init.mp4" media="$RepresentationID$/seg-$Number$.m4s" startNumber="1">
        <SegmentTimeline>
          <S d="176400" r="1"/>
        </SegmentTimeline>
      </SegmentTemplate>
      <Representation id="atmos" codecs="ec-3" bandwidth="768000"/>
      <Representation id="flac24" codecs="flac" bandwidth="512000"/>
    </AdaptationSet>
  </Period>
</MPD>"#;
        let b64 = base64::engine::general_purpose::STANDARD.encode(xml);
        let src = parse_tidal_manifest("application/dash+xml", &b64).unwrap();
        assert_eq!(
            src,
            StreamSource::DashSegments {
                urls: vec![
                    "https://cdn.tidal.example/audio/flac24/init.mp4".into(),
                    "https://cdn.tidal.example/audio/flac24/seg-1.m4s".into(),
                    "https://cdn.tidal.example/audio/flac24/seg-2.m4s".into(),
                ],
                mime: "audio/mp4".into(),
                codec: "flac".into(),
                timescale: 0,
                segment_durations: vec![176_400, 176_400],
            }
        );
    }

    #[test]
    fn chains_nested_base_urls_across_mpd_period_adapt_rep_with_rep_id() {
        let xml = r#"<?xml version="1.0" encoding="UTF-8"?>
<MPD xmlns="urn:mpeg:dash:schema:mpd:2011">
  <BaseURL>https://cdn.example/root/</BaseURL>
  <BaseURL>https://mirror.example/root/</BaseURL>
  <Period>
    <BaseURL>track42/</BaseURL>
    <AdaptationSet mimeType="audio/mp4" contentType="audio">
      <BaseURL>audio/</BaseURL>
      <SegmentTemplate initialization="$RepresentationID$/init.mp4" media="$RepresentationID$/chunk-$Number%03d$.m4s" startNumber="1">
        <SegmentTimeline>
          <S d="192000" r="1"/>
        </SegmentTimeline>
      </SegmentTemplate>
      <Representation id="hires-flac" codecs="flac" bandwidth="4800000">
        <BaseURL>streams/</BaseURL>
      </Representation>
    </AdaptationSet>
  </Period>
</MPD>"#;
        let src = parse_dash_mpd(xml).unwrap();
        assert_eq!(
            src,
            StreamSource::DashSegments {
                urls: vec![
                    "https://cdn.example/root/track42/audio/streams/hires-flac/init.mp4".into(),
                    "https://cdn.example/root/track42/audio/streams/hires-flac/chunk-001.m4s"
                        .into(),
                    "https://cdn.example/root/track42/audio/streams/hires-flac/chunk-002.m4s"
                        .into(),
                ],
                mime: "audio/mp4".into(),
                codec: "flac".into(),
                timescale: 0,
                segment_durations: vec![192_000, 192_000],
            }
        );
    }

    #[test]
    fn nested_base_url_handles_root_relative_and_absolute_overrides() {
        let xml_root_rel = r#"<?xml version="1.0" encoding="UTF-8"?>
<MPD xmlns="urn:mpeg:dash:schema:mpd:2011">
  <BaseURL>https://cdn.example/v1/old/</BaseURL>
  <Period>
    <BaseURL>/v2/tracks/</BaseURL>
    <AdaptationSet mimeType="audio/mp4" contentType="audio">
      <BaseURL>hires/</BaseURL>
      <Representation id="r7" codecs="flac" bandwidth="3200000">
        <SegmentTemplate initialization="$RepresentationID$-init.mp4" media="$RepresentationID$-$Number$.m4s" startNumber="1">
          <SegmentTimeline><S d="96000"/></SegmentTimeline>
        </SegmentTemplate>
      </Representation>
    </AdaptationSet>
  </Period>
</MPD>"#;
        assert_eq!(
            parse_dash_mpd(xml_root_rel).unwrap(),
            StreamSource::DashSegments {
                urls: vec![
                    "https://cdn.example/v2/tracks/hires/r7-init.mp4".into(),
                    "https://cdn.example/v2/tracks/hires/r7-1.m4s".into(),
                ],
                mime: "audio/mp4".into(),
                codec: "flac".into(),
                timescale: 0,
                segment_durations: vec![96_000],
            }
        );

        let xml_abs_override = r#"<?xml version="1.0" encoding="UTF-8"?>
<MPD xmlns="urn:mpeg:dash:schema:mpd:2011">
  <BaseURL>https://cdn.example/root/</BaseURL>
  <Period>
    <AdaptationSet mimeType="audio/mp4" contentType="audio">
      <Representation id="r8" codecs="flac" bandwidth="3200000">
        <BaseURL>https://edge.example/direct/</BaseURL>
        <SegmentTemplate initialization="$RepresentationID$/init.mp4" media="$RepresentationID$/$Number$.m4s" startNumber="1">
          <SegmentTimeline><S d="96000"/></SegmentTimeline>
        </SegmentTemplate>
      </Representation>
    </AdaptationSet>
  </Period>
</MPD>"#;
        assert_eq!(
            parse_dash_mpd(xml_abs_override).unwrap(),
            StreamSource::DashSegments {
                urls: vec![
                    "https://edge.example/direct/r8/init.mp4".into(),
                    "https://edge.example/direct/r8/1.m4s".into(),
                ],
                mime: "audio/mp4".into(),
                codec: "flac".into(),
                timescale: 0,
                segment_durations: vec![96_000],
            }
        );
    }

    #[test]
    fn rejects_unsupported_adaptation_set_instead_of_falling_back_unexpanded() {
        // Only Dolby Atmos (ec-3) representation present under an AdaptationSet with $RepresentationID$:
        // must fail cleanly instead of falling back to adapt_init with unexpanded $RepresentationID$.
        let atmos_only = r#"<?xml version="1.0" encoding="UTF-8"?>
<MPD xmlns="urn:mpeg:dash:schema:mpd:2011">
  <BaseURL>https://cdn.example/audio/</BaseURL>
  <Period>
    <AdaptationSet mimeType="audio/mp4" contentType="audio">
      <SegmentTemplate initialization="$RepresentationID$/init.mp4" media="$RepresentationID$/seg-$Number$.m4s" startNumber="1">
        <SegmentTimeline><S d="176400" r="2"/></SegmentTimeline>
      </SegmentTemplate>
      <Representation id="atmos" codecs="ec-3" bandwidth="768000"/>
    </AdaptationSet>
  </Period>
</MPD>"#;
        assert!(
            parse_dash_mpd(atmos_only).is_err(),
            "Atmos-only MPD must be rejected rather than falling back to AdaptationSet template"
        );

        // Video-only AdaptationSet must also never be picked via fallback.
        let video_only = r#"<?xml version="1.0" encoding="UTF-8"?>
<MPD xmlns="urn:mpeg:dash:schema:mpd:2011">
  <BaseURL>https://cdn.example/</BaseURL>
  <Period>
    <AdaptationSet mimeType="video/mp4" contentType="video">
      <SegmentTemplate initialization="init.mp4" media="seg-$Number$.m4s" startNumber="1">
        <SegmentTimeline><S d="90000" r="1"/></SegmentTimeline>
      </SegmentTemplate>
      <Representation id="v1" codecs="avc1.640028" bandwidth="5000000"/>
    </AdaptationSet>
  </Period>
</MPD>"#;
        assert!(parse_dash_mpd(video_only).is_err());

        // Representation missing id when SegmentTemplate requires $RepresentationID$ must be rejected.
        let missing_rep_id = r#"<?xml version="1.0" encoding="UTF-8"?>
<MPD xmlns="urn:mpeg:dash:schema:mpd:2011">
  <BaseURL>https://cdn.example/</BaseURL>
  <Period>
    <AdaptationSet mimeType="audio/mp4" contentType="audio">
      <SegmentTemplate initialization="$RepresentationID$/init.mp4" media="$RepresentationID$/seg-$Number$.m4s" startNumber="1">
        <SegmentTimeline><S d="96000"/></SegmentTimeline>
      </SegmentTemplate>
      <Representation codecs="flac" bandwidth="1411000"/>
    </AdaptationSet>
  </Period>
</MPD>"#;
        assert!(parse_dash_mpd(missing_rep_id).is_err());
    }

    #[test]
    fn dash_seek_target_computes_segment_index_for_timeline_and_fixed_duration() {
        // Variable SegmentTimeline: 3 segments of 4.0s (768000 / 192000) + 1 tail segment of 2.0s (384000 / 192000)
        let durs = [768_000u64, 768_000, 768_000, 384_000];
        assert_eq!(
            dash_seek_target(4, 192_000, &durs, 14.0, 0.0),
            Some((0, 0.0))
        );
        assert_eq!(
            dash_seek_target(4, 192_000, &durs, 14.0, 3.99),
            Some((0, 0.0))
        );
        assert_eq!(
            dash_seek_target(4, 192_000, &durs, 14.0, 4.0),
            Some((1, 4.0))
        );
        assert_eq!(
            dash_seek_target(4, 192_000, &durs, 14.0, 9.5),
            Some((2, 8.0))
        );
        assert_eq!(
            dash_seek_target(4, 192_000, &durs, 14.0, 12.1),
            Some((3, 12.0))
        );
        assert_eq!(
            dash_seek_target(4, 192_000, &durs, 14.0, 99.0),
            Some((3, 12.0))
        );
        assert_eq!(dash_seek_target(4, 192_000, &durs, 14.0, -1.0), None);

        // Fixed SegmentTemplate duration/timescale + mediaPresentationDuration (no SegmentTimeline)
        let fixed_xml = r#"<?xml version="1.0" encoding="UTF-8"?>
<MPD xmlns="urn:mpeg:dash:schema:mpd:2011" mediaPresentationDuration="PT15S">
  <Period>
    <AdaptationSet mimeType="audio/mp4" contentType="audio">
      <Representation id="flac" codecs="flac" bandwidth="1411000">
        <SegmentTemplate timescale="44100" duration="176400"
            initialization="https://cdn.example/init.mp4"
            media="https://cdn.example/seg-$Number$.m4s"
            startNumber="1"/>
      </Representation>
    </AdaptationSet>
  </Period>
</MPD>"#;
        let src = parse_dash_mpd(fixed_xml).unwrap();
        match src {
            StreamSource::DashSegments {
                urls,
                timescale,
                segment_durations,
                ..
            } => {
                // 15s / 4s = 3.75 -> ceil = 4 media segments + 1 init = 5 URLs
                assert_eq!(urls.len(), 5);
                assert_eq!(timescale, 44_100);
                assert_eq!(segment_durations, vec![176_400; 4]);
                assert_eq!(
                    dash_seek_target(4, timescale, &segment_durations, 15.0, 7.5),
                    Some((1, 4.0))
                );
                assert_eq!(
                    dash_seek_target(4, timescale, &segment_durations, 15.0, 12.5),
                    Some((3, 12.0))
                );
            }
            other => panic!("expected DashSegments, got {other:?}"),
        }
    }
}
