//! A small web site for the Site Grabber tests and a fake Hugging Face API.
//!
//! - `GET /robots.txt` disallows `/site/private/`.
//! - `GET /site/…`: pages three levels deep (`index.html` → `a.html` → `deep/b.html` (with
//!   `<base href>`) → `deep/sub/c.html`), folder listings (`files/`, `files/sub/`), a
//!   page under `private/`, a page linked through another host name (`localhost`
//!   instead of `127.0.0.1`), `wide/{n}.html` (slow pages with ten more each) and files
//!   (any other path; 2 MiB for `two.iso`, else 1000 bytes; `get?id=7` is a file without
//!   an extension). Every request is logged in [`crate::State::site_log`].
//! - `/hf/api/models/{owner}/{name}/revision/{rev}` and `…/tree/{rev}?recursive=true`
//!   (two pages, `Link: rel="next"`): models `test/gguf`, `test/plain` (revision `v1`),
//!   `test/gated` (gated) and `test/private` (401 unless `Authorization: Bearer hf_test`).
//!   `/hf/{owner}/{name}/resolve/{rev}/{path}` serves the files ([`hf_file`]).

use crate::State;
use axum::extract::{Path, RawQuery, State as AxState};
use axum::http::{HeaderMap, HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Response};
use std::sync::Arc;

/// The token the fake Hugging Face API accepts.
pub const HF_TOKEN: &str = "hf_test";

fn html(body: String) -> Response {
    let mut r = (StatusCode::OK, body).into_response();
    r.headers_mut().insert(header::CONTENT_TYPE, HeaderValue::from_static("text/html; charset=utf-8"));
    r
}

fn bytes(n: usize, seed: u64, name: Option<&str>) -> Response {
    let mut v = vec![0u8; n];
    crate::fill(seed, 0, &mut v);
    let mut r = (StatusCode::OK, v).into_response();
    r.headers_mut().insert(header::CONTENT_TYPE, HeaderValue::from_static("application/octet-stream"));
    if let Some(n) = name {
        r.headers_mut().insert(header::CONTENT_DISPOSITION, HeaderValue::from_str(&format!("attachment; filename=\"{n}\"")).unwrap());
    }
    r
}

pub async fn robots() -> &'static str {
    "# test site\nUser-agent: *\nDisallow: /site/private/\n"
}

pub async fn site_root(st: AxState<Arc<State>>, headers: HeaderMap, q: RawQuery) -> Response {
    site(st, headers, Path(String::new()), q).await
}

pub async fn site(AxState(st): AxState<Arc<State>>, headers: HeaderMap, Path(rest): Path<String>, RawQuery(q): RawQuery) -> Response {
    st.site_log.lock().push(match &q {
        Some(q) => format!("/site/{rest}?{q}"),
        None => format!("/site/{rest}"),
    });
    let port = headers.get(header::HOST).and_then(|h| h.to_str().ok()).and_then(|h| h.rsplit_once(':')).map(|(_, p)| p.to_string()).unwrap_or_default();
    let other = format!("http://localhost:{port}");
    let page = match rest.as_str() {
        "" | "index.html" => format!(
            r##"<!DOCTYPE html><html><head><title>Test site</title></head><body>
<a href="a.html">Level 1</a> <a href="files/">Files</a> <a href="root.zip">Root zip</a> <a href="get?id=7">Get</a>
<a href="private/hidden.html">Private page</a> <a href="private/secret.zip">Private file</a>
<a href="{other}/site/offsite.html">Other site</a> <a href="{other}/site/offsite.zip">Other site's file</a>
<a href="mailto:me@example.com">Mail</a> <a href="#top">Top</a> <img src="logo.png" alt="">
<!-- <a href="commented.zip">old</a> -->
</body></html>"##
        ),
        "a.html" => r#"<html><body><a href="deep/b.html">Deeper</a> <a href='a1.pdf'>PDF</a> <map><area href=a2.mp3></map>
<video src="a3.mp4"></video> <a HREF="A4.ZIP?dl=1#part">Zip</a> <a href="index.html">Home</a></body></html>"#
            .into(),
        "deep/b.html" => r#"<html><head><base href="/site/deep/sub/"></head><body><a href="c.html">C</a> <a href="b1.7z">B1</a></body></html>"#.into(),
        "deep/sub/c.html" => r#"<html><body><a href="../c1.tar.gz">C1</a> <a href="../../a.html">Back</a></body></html>"#.into(),
        "files/" => r#"<html><head><title>Index of /site/files</title></head><body><h1>Index of /site/files</h1><pre>
<a href="?C=N;O=D">Name</a> <a href="?C=M;O=A">Last modified</a>
<a href="/site/">Parent Directory</a>
<a href="one.zip">one.zip</a>
<a href="two.iso">two.iso</a>
<a href="sub/">sub/</a></pre></body></html>"#
            .into(),
        "files/sub/" => r#"<html><head><title>Index of /site/files/sub</title></head><body><a href="/site/files/">Parent Directory</a> <a href="three.rar">three.rar</a></body></html>"#.into(),
        "private/hidden.html" => r#"<html><body><a href="hidden.zip">Hidden</a></body></html>"#.into(),
        "offsite.html" => r#"<html><body><a href="far.zip">Far</a> <a href="farther.html">Farther</a></body></html>"#.into(),
        "farther.html" => r#"<html><body><a href="farthest.zip">Farthest</a></body></html>"#.into(),
        "get" => return bytes(1000, 3, Some("got.bin")),
        w if w.starts_with("wide/") && w.ends_with(".html") => {
            let n: u64 = w["wide/".len()..w.len() - 5].parse().unwrap_or(0);
            tokio::time::sleep(std::time::Duration::from_millis(100)).await;
            let links: String = (1..=10).map(|k| format!("<a href=\"{}.html\">p</a>", n * 10 + k)).collect();
            format!("<html><body>{links}<a href=\"w{n}.bin\">file</a></body></html>")
        }
        f if f.ends_with('/') || f.ends_with(".html") => return (StatusCode::NOT_FOUND, "no such page").into_response(),
        f => return bytes(if f.ends_with("two.iso") { 2 << 20 } else { 1000 }, 3, None),
    };
    html(page)
}

/// A file of the fake model: (path, size, LFS checksum is right).
const GGUF_FILES: &[(&str, usize, bool)] = &[
    ("model-Q2_K.gguf", 2000, false),
    ("Q8_0/model-Q8_0-00001-of-00002.gguf", 4000, true),
    ("Q8_0/model-Q8_0-00002-of-00002.gguf", 4100, true),
    ("mmproj-model-f16.gguf", 500, true),
];

/// Contents of a fake model file: deterministic bytes seeded by its size.
pub fn hf_file(size: usize) -> Vec<u8> {
    crate::expected(size as u64, size as u64)
}

fn sha256_hex(b: &[u8]) -> String {
    use sha2::Digest;
    hex::encode(sha2::Sha256::digest(b))
}

fn lfs(path: &str, size: usize, good: bool) -> serde_json::Value {
    let oid = if good { sha256_hex(&hf_file(size)) } else { "0".repeat(64) };
    serde_json::json!({"type": "file", "oid": "1234abcd", "size": size, "path": path, "lfs": {"oid": oid, "size": size, "pointerSize": 134}})
}

fn small(path: &str, size: usize) -> serde_json::Value {
    serde_json::json!({"type": "file", "oid": "5678ef00", "size": size, "path": path})
}

fn json(v: serde_json::Value) -> Response {
    let mut r = (StatusCode::OK, v.to_string()).into_response();
    r.headers_mut().insert(header::CONTENT_TYPE, HeaderValue::from_static("application/json"));
    r
}

pub async fn hf(Path(rest): Path<String>, RawQuery(q): RawQuery, headers: HeaderMap) -> Response {
    let authed = headers.get(header::AUTHORIZATION).and_then(|v| v.to_str().ok()) == Some(&format!("Bearer {HF_TOKEN}"));
    let host = headers.get(header::HOST).and_then(|h| h.to_str().ok()).unwrap_or("127.0.0.1").to_string();
    let seg: Vec<&str> = rest.split('/').collect();
    let denied = || (StatusCode::UNAUTHORIZED, r#"{"error":"Repository Not Found for url"}"#).into_response();
    match seg.as_slice() {
        ["api", "models", owner, name, "revision", _rev] => match (*owner, *name) {
            ("test", "gguf" | "plain") => json(serde_json::json!({"id": format!("{owner}/{name}"), "gated": false, "private": false})),
            ("test", "gated") => json(serde_json::json!({"id": "test/gated", "gated": "manual", "private": false})),
            ("test", "private") if authed => json(serde_json::json!({"id": "test/private", "gated": false, "private": true})),
            _ => denied(),
        },
        ["api", "models", "test", "gguf", "tree", "main"] => {
            let q = q.unwrap_or_default();
            if q.contains("cursor=p2") {
                return json(GGUF_FILES.iter().map(|(p, s, good)| lfs(p, *s, *good)).collect());
            }
            let first = serde_json::json!([
                small(".gitattributes", 1519),
                small("README.md", 300),
                {"type": "directory", "oid": "9", "size": 0, "path": "Q8_0"},
                lfs("model-Q4_K_M.gguf", 3000, true),
            ]);
            let mut r = json(first);
            let next = format!("<http://{host}/hf/api/models/test/gguf/tree/main?recursive=true&cursor=p2>; rel=\"next\"");
            r.headers_mut().insert(header::LINK, HeaderValue::from_str(&next).unwrap());
            r
        }
        ["api", "models", "test", "plain", "tree", "v1"] => json(serde_json::json!([
            small(".gitattributes", 1519),
            small("config.json", 600),
            lfs("model.safetensors", 3000, true),
            lfs("pytorch_model.bin", 3000, true),
            small("tokenizer/tokenizer.json", 700),
        ])),
        ["api", "models", "test", "private", "tree", "main"] if authed => json(serde_json::json!([lfs("weights.gguf", 3000, true)])),
        ["api", ..] => denied(),
        [_owner, _name, "resolve", _rev, path @ ..] => {
            let path = path.join("/");
            let size = match path.as_str() {
                "model-Q4_K_M.gguf" | "model.safetensors" | "pytorch_model.bin" | "weights.gguf" => 3000,
                p => match GGUF_FILES.iter().find(|(f, ..)| *f == p) {
                    Some((_, s, _)) => *s,
                    None => return (StatusCode::NOT_FOUND, "Entry not found").into_response(),
                },
            };
            let mut r = (StatusCode::OK, hf_file(size)).into_response();
            r.headers_mut().insert(header::CONTENT_TYPE, HeaderValue::from_static("application/octet-stream"));
            r
        }
        _ => (StatusCode::NOT_FOUND, "not found").into_response(),
    }
}
