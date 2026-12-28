//! Pre-flight probe: learn name, size and resumability without downloading the body.

use crate::error::Result;
use crate::filename;
use crate::http::{header_map, header_str, header_text, parse_content_range, response_error};
use reqwest::StatusCode;
use reqwest::header;
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct ProbeInfo {
    pub final_url: String,
    pub file_name: String,
    pub total: Option<u64>,
    pub resumable: bool,
    pub content_type: Option<String>,
}

/// Ask for the first byte only. A 206 proves range support and carries the total size;
/// a 200 means the server ignores ranges (we drop the body immediately).
pub async fn probe(client: &reqwest::Client, url: &str, headers: &[(String, String)]) -> Result<ProbeInfo> {
    probe_with(client, url, headers, None).await
}

/// [`probe`], signing in with `credentials` if the site asks.
pub async fn probe_with(client: &reqwest::Client, url: &str, headers: &[(String, String)], credentials: Option<crate::auth::Credentials>) -> Result<ProbeInfo> {
    let auth = crate::auth::Auth::new(credentials);
    let parsed = url::Url::parse(url).map_err(|e| crate::error::Error::Protocol(e.to_string()))?;
    let send = |target: &url::Url| {
        let mut hm = header_map(headers);
        if crate::auth::origin(target) != crate::auth::origin(&parsed) {
            // The caller's cookies and sign-in belong to the link's own site.
            for h in [header::COOKIE, header::AUTHORIZATION, header::PROXY_AUTHORIZATION] {
                hm.remove(h);
            }
        }
        let mut rb = client.get(target.as_str()).headers(hm).header(header::RANGE, "bytes=0-0");
        if let Some(h) = auth.header("GET", target) {
            rb = rb.header(header::AUTHORIZATION, h);
        }
        rb.send()
    };
    let mut resp = send(&parsed).await?;
    if resp.status() == StatusCode::UNAUTHORIZED && auth.has_credentials() {
        // Sign in where the 401 came from (after any redirect), not at the original link.
        let asked = resp.url().clone();
        auth.on_401(&asked, resp.headers())?;
        resp = send(&asked).await?;
    }
    let st = resp.status();
    let h = resp.headers().clone();
    let (total, resumable) = if st == StatusCode::PARTIAL_CONTENT {
        let cr = header_str(&h, header::CONTENT_RANGE).and_then(|v| parse_content_range(&v));
        (cr.as_ref().and_then(|c| c.total), cr.is_some_and(|c| c.total.is_some()))
    } else if st == StatusCode::OK {
        (resp.content_length(), false)
    } else if st == StatusCode::RANGE_NOT_SATISFIABLE {
        (Some(0), false)
    } else {
        return Err(response_error(st, &h));
    };
    let content_type = header_str(&h, header::CONTENT_TYPE);
    let cd = header_text(&h, header::CONTENT_DISPOSITION);
    let final_url = resp.url().clone();
    drop(resp);
    let file_name = filename::resolve(None, cd.as_deref(), &final_url, content_type.as_deref());
    Ok(ProbeInfo { final_url: final_url.to_string(), file_name, total, resumable, content_type })
}
