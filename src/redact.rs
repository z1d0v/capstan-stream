// SPDX-License-Identifier: MIT
//! Error text that leaves the daemon (stream.json's `error`, a failed request's reply) is trimmed first: URL query
//! strings are dropped (TIDAL puts the account's `countryCode` there, Qobuz its request parameters) and any
//! remaining `countryCode` key/value (an upstream JSON body echoing it) is removed. The text is also capped, since an
//! upstream error body can be long. The full error is never needed by the UI: it shows the message as a hint.

/// Longest error text written to stream.json (characters, not bytes).
pub const MAX_ERROR_CHARS: usize = 300;

const SECRET_KEYS: &[&str] = &[
    "countrycode",
    "access_token",
    "refresh_token",
    "user_auth_token",
    "app_secret",
    "client_secret",
];

/// The error text as it may be written to stream.json or returned on stream.sock. Idempotent.
pub fn public_error(msg: &str) -> String {
    let s = strip_url_queries(msg);
    let s = strip_data_uris(&s);
    let s = strip_secret_fields(&s);
    cap(&s)
}

fn is_mime_token_char(b: u8) -> bool {
    b.is_ascii_alphanumeric()
        || matches!(
            b,
            b'!' | b'#' | b'$' | b'&' | b'^' | b'_' | b'.' | b'+' | b'-'
        )
}

/// True when `meta` (the slice between `data:` and `,`) matches RFC 2397 `[mediatype][;base64]`.
fn is_valid_data_uri_meta(meta: &str) -> bool {
    if meta.is_empty() {
        return true;
    }
    let mut parts = meta.split(';');
    let first = parts.next().unwrap_or("");
    if !first.is_empty() {
        let Some((ty, sub)) = first.split_once('/') else {
            return false;
        };
        if ty.is_empty()
            || sub.is_empty()
            || !ty.bytes().all(is_mime_token_char)
            || !sub.bytes().all(is_mime_token_char)
        {
            return false;
        }
    }
    for param in parts {
        if param.eq_ignore_ascii_case("base64") {
            continue;
        }
        let Some((k, v)) = param.split_once('=') else {
            return false;
        };
        if k.is_empty()
            || v.is_empty()
            || !k.bytes().all(is_mime_token_char)
            || !v.bytes().all(|b| is_mime_token_char(b) || b == b':')
        {
            return false;
        }
    }
    true
}

fn find_data_scheme(s: &str) -> Option<usize> {
    let bytes = s.as_bytes();
    if bytes.len() < 5 {
        return None;
    }
    for i in 0..=bytes.len() - 5 {
        if bytes[i..i + 5].eq_ignore_ascii_case(b"data:") {
            return Some(i);
        }
    }
    None
}

fn strip_data_uris(msg: &str) -> String {
    let mut out = String::with_capacity(msg.len());
    let mut rest = msg;
    loop {
        let Some(start) = find_data_scheme(rest) else {
            out.push_str(rest);
            return out;
        };
        out.push_str(&rest[..start]);
        let tail = &rest[start..];
        if let Some(stripped) = tail.strip_prefix("data:[redacted]") {
            out.push_str("data:[redacted]");
            rest = stripped;
            continue;
        }
        let prev_is_word = out
            .as_bytes()
            .last()
            .is_some_and(|b| b.is_ascii_alphanumeric() || *b == b'_' || *b == b'-');
        // Data URIs carry a comma between metadata and payload (data:[mime][;base64],PAYLOAD),
        // so do not treat ',' as the end of the URI.
        let end = tail
            .find(|c: char| {
                c.is_whitespace()
                    || matches!(
                        c,
                        '"' | '\'' | '<' | '>' | '(' | ')' | '[' | ']' | '{' | '}' | '\\'
                    )
            })
            .unwrap_or(tail.len());
        let candidate = &tail[5..end];
        let is_uri = !prev_is_word
            && candidate
                .find(',')
                .is_some_and(|comma| is_valid_data_uri_meta(&candidate[..comma]));
        if is_uri {
            out.push_str("data:[redacted]");
            rest = &tail[end..];
        } else {
            out.push_str(&tail[..5]);
            rest = &tail[5..];
        }
    }
}

fn url_end(c: char) -> bool {
    c.is_whitespace()
        || matches!(
            c,
            '"' | '\'' | '<' | '>' | '(' | ')' | '[' | ']' | '{' | '}' | ',' | '\\'
        )
}

/// "https://api.example/v1/x?countryCode=PT&limit=5: Dns Failed" -> "https://api.example/v1/x: Dns Failed".
fn strip_url_queries(msg: &str) -> String {
    let mut out = String::with_capacity(msg.len());
    let mut rest = msg;
    loop {
        let next = [rest.find("http://"), rest.find("https://")]
            .into_iter()
            .flatten()
            .min();
        let Some(start) = next else {
            out.push_str(rest);
            return out;
        };
        out.push_str(&rest[..start]);
        let tail = &rest[start..];
        let end = tail.find(url_end).unwrap_or(tail.len());
        let url = &tail[..end];
        match url.find(['?', '#']) {
            Some(q) => {
                out.push_str(&url[..q]);
                // ureq writes "<url>: <reason>": keep the separator that ended up inside the token.
                if url.ends_with(':') {
                    out.push(':');
                }
            }
            None => out.push_str(url),
        }
        rest = &tail[end..];
    }
}

/// Remove sensitive key/value fields (`countryCode`, `access_token`, etc., any case) with one adjacent separator.
fn strip_secret_fields(msg: &str) -> String {
    let mut s = msg.to_string();
    for &key in SECRET_KEYS {
        loop {
            let lower = s.to_ascii_lowercase();
            let Some(k) = lower.find(key) else {
                break;
            };
            let b = s.as_bytes();
            let mut start = k;
            let mut i = k + key.len();
            if start > 0 && b[start - 1] == b'"' {
                start -= 1;
            }
            if i < b.len() && b[i] == b'"' {
                i += 1;
            }
            while i < b.len() && b[i] == b' ' {
                i += 1;
            }
            if i < b.len() && (b[i] == b'=' || b[i] == b':') {
                i += 1;
                while i < b.len() && b[i] == b' ' {
                    i += 1;
                }
                let quoted = i < b.len() && b[i] == b'"';
                if quoted {
                    i += 1;
                }
                while i < b.len()
                    && (b[i].is_ascii_alphanumeric()
                        || matches!(b[i], b'_' | b'-' | b'.' | b'+' | b'/' | b'='))
                {
                    i += 1;
                }
                if quoted && i < b.len() && b[i] == b'"' {
                    i += 1;
                }
            }
            // One separator: the following one if any, else the preceding one.
            if i < b.len() && (b[i] == b',' || b[i] == b'&' || b[i] == b';') {
                i += 1;
            } else if start > 0
                && (b[start - 1] == b',' || b[start - 1] == b'&' || b[start - 1] == b';')
            {
                start -= 1;
            }
            s.replace_range(start..i, "");
        }
    }
    s
}

fn cap(s: &str) -> String {
    if s.chars().count() <= MAX_ERROR_CHARS {
        return s.to_string();
    }
    let mut out: String = s.chars().take(MAX_ERROR_CHARS - 1).collect();
    out.push('…');
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ureq_transport_error_loses_the_query() {
        let e = "TIDAL v1 track lookup failed: https://api.tidal.com/v1/tracks/55391790?countryCode=PT: Dns Failed: \
                 failed to lookup address information";
        assert_eq!(
            public_error(e),
            "TIDAL v1 track lookup failed: https://api.tidal.com/v1/tracks/55391790: Dns Failed: failed to lookup \
             address information"
        );
    }

    #[test]
    fn every_query_parameter_goes_and_paths_stay() {
        let e = "a https://openapi.tidal.com/v2/searchResults/x?countryCode=US&include=tracks&limit=20 b \
                 http://www.qobuz.com/api.json/0.2/track/getFileUrl?track_id=1&format_id=27&request_ts=1&request_sig=ab#f c";
        let p = public_error(e);
        assert_eq!(
            p,
            "a https://openapi.tidal.com/v2/searchResults/x b http://www.qobuz.com/api.json/0.2/track/getFileUrl c"
        );
    }

    #[test]
    fn upstream_json_body_echoing_country_code() {
        let e = r#"playbackinfopostpaywall (HI_RES_LOSSLESS) failed: HTTP 404: {"status":404,"subStatus":2001,"countryCode":"PT","userMessage":"Asset is not ready for playback"}"#;
        let p = public_error(e);
        assert!(!p.to_ascii_lowercase().contains("countrycode"), "{p}");
        assert!(!p.contains("\"PT\""), "{p}");
        assert_eq!(
            p,
            r#"playbackinfopostpaywall (HI_RES_LOSSLESS) failed: HTTP 404: {"status":404,"subStatus":2001,"userMessage":"Asset is not ready for playback"}"#
        );
        // Last key in an object: the preceding comma goes.
        assert_eq!(public_error(r#"{"a":1,"countryCode": "PT"}"#), r#"{"a":1}"#);
    }

    #[test]
    fn bare_and_odd_case_pairs() {
        assert_eq!(public_error("bad request countryCode=PT"), "bad request ");
        assert_eq!(public_error("x COUNTRYCODE: us y"), "x  y");
        assert_eq!(public_error("q=1&countryCode=PT&r=2"), "q=1&r=2");
        assert_eq!(public_error("countrycode"), "");
    }

    #[test]
    fn plain_messages_unchanged_and_idempotent() {
        for m in [
            "queue is empty",
            "audio device busy: hw:0",
            "stopped: local playback started",
            "",
            "é ü ✓",
        ] {
            assert_eq!(public_error(m), m);
        }
        let e = "https://api.tidal.com/v1/x?countryCode=PT: Dns Failed {\"countryCode\":\"PT\"}";
        let once = public_error(e);
        assert_eq!(public_error(&once), once);
    }

    #[test]
    fn long_bodies_are_capped_on_a_char_boundary() {
        let e = format!("HTTP 500: {}", "ü".repeat(1000));
        let p = public_error(&e);
        assert_eq!(p.chars().count(), MAX_ERROR_CHARS);
        assert!(p.ends_with('…'));
    }

    #[test]
    fn scrubs_tokens_and_data_uris() {
        let e = "auth err access_token=SECRET_TOK refresh_token=REF_TOK user_auth_token=Q_TOK data:application/dash+xml;base64,AAAA==";
        let p = public_error(e);
        for secret in ["SECRET_TOK", "REF_TOK", "Q_TOK", "AAAA=="] {
            assert!(!p.contains(secret), "leaked {secret}: {p}");
        }
        assert!(
            p.contains("data:[redacted]"),
            "expected redacted marker: {p}"
        );
        assert_eq!(public_error(&p), p, "idempotent after redaction");

        // All RFC 2397 forms should be redacted
        for uri in [
            "data:audio/flac;base64,Zg==",
            "data:text/plain;charset=utf-8;base64,SGVsbG8=",
            "data:text/plain,hello%20world",
            "data:;base64,AAAA==",
            "data:,inlinepayload",
            "DATA:application/vnd.tidal.bts;base64,eyJ1cmxzIjpbXX0=",
        ] {
            let msg = format!("manifest failed: {uri} (end)");
            assert_eq!(
                public_error(&msg),
                "manifest failed: data:[redacted] (end)",
                "uri={uri}"
            );
        }
    }

    #[test]
    fn preserves_plain_english_data_colon_strings() {
        for msg in [
            "invalid data: bad frame",
            "invalid data: bad frame, retry later",
            "decode error: corrupt data: unexpected EOF",
            "metadata:audio/flac;base64,not_a_standalone_data_uri",
            "failed parsing data:foo,bar",
        ] {
            assert_eq!(
                public_error(msg),
                msg,
                "must not corrupt plain message: {msg}"
            );
        }
    }
}
