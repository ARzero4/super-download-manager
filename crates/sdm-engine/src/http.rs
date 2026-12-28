//! HTTP client construction and response validation helpers.

use crate::error::{Error, Result};
use reqwest::header::{self, HeaderMap, HeaderName, HeaderValue};
use std::time::Duration;

pub const DEFAULT_USER_AGENT: &str = concat!("SuperDownloadManager/", env!("CARGO_PKG_VERSION"));

#[derive(Debug, Clone)]
pub struct ClientConfig {
    pub user_agent: String,
    /// Use HTTP/2 where the server offers it. Off by default: with HTTP/2 all segments share
    /// one TCP connection, which loses to several HTTP/1.1 connections on lossy paths.
    pub allow_http2: bool,
    pub proxy: Option<String>,
    /// Ignore system / environment proxies (a site profile set to "direct").
    pub direct: bool,
    /// Bind outgoing connections to this local address (one network adapter, e.g. a VPN).
    pub local_address: Option<std::net::IpAddr>,
    pub connect_timeout: Duration,
    pub read_timeout: Duration,
    pub max_redirects: usize,
    pub accept_invalid_certs: bool,
}

impl Default for ClientConfig {
    fn default() -> Self {
        Self {
            user_agent: DEFAULT_USER_AGENT.to_string(),
            allow_http2: false,
            proxy: None,
            direct: false,
            local_address: None,
            connect_timeout: Duration::from_secs(15),
            read_timeout: Duration::from_secs(30),
            max_redirects: 10,
            accept_invalid_certs: false,
        }
    }
}

pub fn build_client(cfg: &ClientConfig) -> Result<reqwest::Client> {
    let mut b = reqwest::Client::builder()
        .user_agent(cfg.user_agent.clone())
        .connect_timeout(cfg.connect_timeout)
        .read_timeout(cfg.read_timeout)
        .redirect(reqwest::redirect::Policy::limited(cfg.max_redirects))
        .pool_max_idle_per_host(64)
        .pool_idle_timeout(Duration::from_secs(60))
        .tcp_nodelay(true)
        .tcp_keepalive(Duration::from_secs(30))
        .tls_danger_accept_invalid_certs(cfg.accept_invalid_certs);
    if !cfg.allow_http2 {
        b = b.http1_only();
    }
    if let Some(ip) = cfg.local_address {
        b = b.local_address(ip);
    }
    if let Some(p) = &cfg.proxy {
        b = b.proxy(reqwest::Proxy::all(p)?);
    } else if cfg.direct {
        b = b.no_proxy();
    }
    Ok(b.build()?)
}

/// Convert user-supplied header pairs into a HeaderMap, skipping invalid entries and
/// headers the engine manages itself.
pub fn header_map(pairs: &[(String, String)]) -> HeaderMap {
    let mut m = HeaderMap::new();
    for (k, v) in pairs {
        let lk = k.to_ascii_lowercase();
        if matches!(lk.as_str(), "range" | "if-range" | "accept-encoding" | "content-length" | "host") {
            continue;
        }
        if let (Ok(n), Ok(v)) = (HeaderName::from_bytes(k.as_bytes()), HeaderValue::from_str(v)) {
            m.append(n, v);
        }
    }
    // Byte offsets must refer to the raw representation.
    m.insert(header::ACCEPT_ENCODING, HeaderValue::from_static("identity"));
    m
}

/// Parsed `Content-Range: bytes a-b/total`.
#[derive(Debug, PartialEq, Eq)]
pub struct ContentRange {
    pub first: u64,
    pub last: u64,
    pub total: Option<u64>,
}

pub fn parse_content_range(v: &str) -> Option<ContentRange> {
    let v = v.trim();
    let rest = v.strip_prefix("bytes")?.trim_start();
    let (range, total) = rest.split_once('/')?;
    let (a, b) = range.trim().split_once('-')?;
    let total = match total.trim() {
        "*" => None,
        t => Some(t.parse().ok()?),
    };
    let first: u64 = a.trim().parse().ok()?;
    let last: u64 = b.trim().parse().ok()?;
    if last < first {
        return None;
    }
    Some(ContentRange { first, last, total })
}

/// The validator to send in `If-Range` (strong ETag preferred; weak ETags are not allowed).
pub fn if_range_value(etag: Option<&str>, last_modified: Option<&str>) -> Option<String> {
    match etag {
        Some(e) if !e.starts_with("W/") => Some(e.to_string()),
        _ => last_modified.map(str::to_string),
    }
}

pub fn header_str(h: &HeaderMap, name: header::HeaderName) -> Option<String> {
    h.get(name).and_then(|v| v.to_str().ok()).map(str::to_string)
}

/// A header's text even when the server sent raw non-ASCII bytes (common in
/// `Content-Disposition` file names): UTF-8 if it is valid UTF-8, else Latin-1.
pub fn header_text(h: &HeaderMap, name: header::HeaderName) -> Option<String> {
    let b = h.get(name)?.as_bytes();
    Some(match std::str::from_utf8(b) {
        Ok(s) => s.to_string(),
        Err(_) => b.iter().map(|&c| c as char).collect(),
    })
}

/// Map an unsuccessful status to an engine error.
pub fn status_error(status: reqwest::StatusCode) -> Error {
    let s = status.as_u16();
    match s {
        401 | 403 | 404 | 410 => Error::LinkExpired(s),
        _ => Error::HttpStatus(s),
    }
}

/// Like [`status_error`], but recognises a bot-check page from the response headers.
pub fn response_error(status: reqwest::StatusCode, h: &HeaderMap) -> Error {
    let challenged = h
        .get("cf-mitigated")
        .and_then(|v| v.to_str().ok())
        .is_some_and(|v| v.trim().eq_ignore_ascii_case("challenge"));
    if challenged {
        Error::BrowserCheck(status.as_u16())
    } else if status == reqwest::StatusCode::UNAUTHORIZED && h.contains_key(reqwest::header::WWW_AUTHENTICATE) {
        // A sign-in request, not an expired link.
        let any = url::Url::parse("http://unknown/").expect("static url");
        match crate::auth::Auth::new(None).on_401(&any, h) {
            Err(e) => e,
            Ok(()) => status_error(status),
        }
    } else {
        status_error(status)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn content_range() {
        assert_eq!(
            parse_content_range("bytes 0-99/1000"),
            Some(ContentRange { first: 0, last: 99, total: Some(1000) })
        );
        assert_eq!(
            parse_content_range("bytes 5-9/*"),
            Some(ContentRange { first: 5, last: 9, total: None })
        );
        assert_eq!(parse_content_range("bytes */1000"), None);
        assert_eq!(parse_content_range("bytes 9-5/10"), None);
    }

    #[test]
    fn if_range_prefers_strong_etag() {
        assert_eq!(if_range_value(Some("\"abc\""), Some("x")).as_deref(), Some("\"abc\""));
        assert_eq!(if_range_value(Some("W/\"abc\""), Some("date")).as_deref(), Some("date"));
        assert_eq!(if_range_value(None, None), None);
    }

    #[test]
    fn a_cloudflare_challenge_is_not_an_expired_link() {
        let mut h = HeaderMap::new();
        assert!(matches!(response_error(reqwest::StatusCode::FORBIDDEN, &h), Error::LinkExpired(403)));
        h.insert("cf-mitigated", "challenge".parse().unwrap());
        assert!(matches!(response_error(reqwest::StatusCode::FORBIDDEN, &h), Error::BrowserCheck(403)));
        assert!(!Error::BrowserCheck(403).is_transient());
    }

    #[test]
    fn raw_content_disposition_bytes_are_decoded() {
        let mut h = HeaderMap::new();
        h.insert(header::CONTENT_DISPOSITION, HeaderValue::from_bytes(b"attachment; filename=\"caf\xc3\xa9.zip\"").unwrap());
        assert!(header_str(&h, header::CONTENT_DISPOSITION).is_none(), "to_str() refuses these bytes");
        assert_eq!(header_text(&h, header::CONTENT_DISPOSITION).as_deref(), Some("attachment; filename=\"café.zip\""));
        h.insert(header::CONTENT_DISPOSITION, HeaderValue::from_bytes(b"attachment; filename=\"caf\xe9.zip\"").unwrap());
        assert_eq!(header_text(&h, header::CONTENT_DISPOSITION).as_deref(), Some("attachment; filename=\"café.zip\""), "Latin-1");
    }

    #[test]
    fn managed_headers_are_dropped() {
        let m = header_map(&[
            ("Range".into(), "bytes=0-".into()),
            ("Referer".into(), "https://a/".into()),
            ("Cookie".into(), "a=b".into()),
        ]);
        assert!(m.get("range").is_none());
        assert_eq!(m.get("referer").unwrap(), "https://a/");
        assert_eq!(m.get("accept-encoding").unwrap(), "identity");
    }
}
