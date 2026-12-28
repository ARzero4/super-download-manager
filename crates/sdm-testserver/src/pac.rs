//! `GET /proxy.pac`: a proxy auto-config script for proxy tests.

use axum::extract::Query;
use axum::http::{HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Response};
use serde::Deserialize;

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
pub(crate) struct PacOpts {
    /// `host:port` of the HTTP proxy.
    proxy: String,
    /// Host (and its sub-domains) to send through the proxy.
    host: Option<String>,
}

fn safe(s: &str) -> bool {
    !s.is_empty() && s.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | ':' | '[' | ']'))
}

pub(crate) async fn script(Query(o): Query<PacOpts>) -> Response {
    let host = o.host.unwrap_or_else(|| "proxied.test".into());
    if !safe(&o.proxy) || !safe(&host) {
        return (StatusCode::BAD_REQUEST, "proxy=host:port required").into_response();
    }
    let body = format!(
        "function FindProxyForURL(url, host) {{\n  if (host == \"{host}\" || dnsDomainIs(host, \".{host}\"))\n    return \"PROXY {proxy}\";\n  return \"DIRECT\";\n}}\n",
        proxy = o.proxy
    );
    let mut r = (StatusCode::OK, body).into_response();
    r.headers_mut().insert(header::CONTENT_TYPE, HeaderValue::from_static("application/x-ns-proxy-autoconfig"));
    r
}
