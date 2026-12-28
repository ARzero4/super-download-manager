//! "Server zoo": a configurable HTTP server that misbehaves on demand, used by engine tests
//! and benchmarks.
//!
//! Routes:
//! - `GET /f/{size}` serves `size` deterministic bytes (see [`byte_at`]).
//! - `GET /r/{size}` redirects (302) to `/f/{size}` with the same query.
//! - `GET /hls/{flags}/master.m3u8`: HLS streams. `flags` is a `-`-joined set of
//!   `plain`, `aes` (AES-128), `fmp4`, `drm` (SAMPLE-AES), `audio` (separate audio
//!   rendition), `slow` (100 ms per segment). `GET /hls/live/media.m3u8` is a live window.
//! - `GET /dash/{flags}/manifest.mpd`: DASH streams. `flags` is a `-`-joined set of one
//!   addressing style, `number` (SegmentTemplate + `$Number$`), `timeline`
//!   (SegmentTemplate + SegmentTimeline + `$Time$`), `list` (SegmentList) or `base`
//!   (SegmentBase + `sidx`), plus `audio` (separate audio set), `drm` (Widevine
//!   ContentProtection), `slow` (100 ms per segment).
//! - `GET /files/{path}`: files from the folder set with [`Server::serve_dir`] (with Range).
//! - `GET /robots.txt`, `/site/…`, `/hf/…`: a test web site and a fake Hugging Face API
//!   (see [`site`]).
//!
//! Query options (all optional):
//! - `throttle=N`: bytes/s **per connection** (simulates per-connection server caps).
//! - `norange=1`: ignore Range and don't advertise `Accept-Ranges`.
//! - `lie=1`: advertise `Accept-Ranges: bytes` but always send the whole file (200).
//! - `noetag=1`: send no ETag.
//! - `nolength=1`: omit Content-Length (only meaningful with norange).
//! - `maxconn=N`: answer 503 when more than N responses are in flight.
//! - `dropafter=N`: abort the connection after N bytes (applies while `State::drops_left > 0`).
//! - `stall=1`: ranged requests not starting at 0 hang after 64 KiB (while `stalls_left > 0`).
//! - `cd=NAME`: send `Content-Disposition: attachment; filename="NAME"`.
//! - `digest=good|bad`: send an RFC 9530 `Repr-Digest: sha-256=…` (correct or wrong).

#[cfg(feature = "ftp")]
pub mod ftp;

use axum::Router;
use axum::body::Body;
use axum::extract::{Path, Query, RawQuery, State as AxState};
use axum::http::{HeaderMap, HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Redirect, Response};
use axum::routing::get;
use bytes::Bytes;
use serde::Deserialize;
use std::net::SocketAddr;
use std::sync::Arc;
use std::sync::atomic::{AtomicI64, AtomicU64, AtomicUsize, Ordering};
use std::time::Duration;

mod pac;
pub mod site;

/// Deterministic content: byte `i` of a file with the given seed.
#[inline]
pub fn byte_at(seed: u64, i: u64) -> u8 {
    let x = (i ^ seed).wrapping_mul(0x9E37_79B9_7F4A_7C15);
    ((x >> 32) ^ (x >> 13)) as u8
}

pub fn fill(seed: u64, start: u64, buf: &mut [u8]) {
    for (k, b) in buf.iter_mut().enumerate() {
        *b = byte_at(seed, start + k as u64);
    }
}

/// Full expected content of a file, for verification in tests.
pub fn expected(seed: u64, size: u64) -> Vec<u8> {
    let mut v = vec![0u8; size as usize];
    fill(seed, 0, &mut v);
    v
}

#[derive(Debug)]
pub struct State {
    pub seed: AtomicU64,
    pub version: AtomicU64,
    pub active: AtomicUsize,
    pub max_active: AtomicUsize,
    pub requests: AtomicUsize,
    pub drops_left: AtomicI64,
    pub stalls_left: AtomicI64,
    pub started: std::time::Instant,
    /// Folder served under `/files/`.
    pub files: parking_lot::Mutex<Option<std::path::PathBuf>>,
    /// Paths (with query) of the test site's pages and files requested, in order.
    pub site_log: parking_lot::Mutex<Vec<String>>,
}

impl State {
    pub fn etag(&self) -> String {
        format!("\"v{}\"", self.version.load(Ordering::SeqCst))
    }
}

/// User name and password the sign-in routes accept.
pub const AUTH_USER: &str = "sdm";
pub const AUTH_PASS: &str = "s3cret";
/// Form body the POST route wants.
pub const POST_BODY: &str = "token=abc&file=1";

fn unauthorized(challenge: &str) -> Response {
    let mut r = (StatusCode::UNAUTHORIZED, "sign in").into_response();
    r.headers_mut().insert(header::WWW_AUTHENTICATE, HeaderValue::from_str(challenge).unwrap());
    r
}

/// `/f/{size}` behind Basic sign-in.
async fn auth_basic(st: AxState<Arc<State>>, size: Path<u64>, q: Query<Opts>, headers: HeaderMap) -> Response {
    use base64::Engine as _;
    let want = format!("Basic {}", base64::engine::general_purpose::STANDARD.encode(format!("{AUTH_USER}:{AUTH_PASS}")));
    if headers.get(header::AUTHORIZATION).and_then(|v| v.to_str().ok()) != Some(want.as_str()) {
        return unauthorized("Basic realm=\"Test files\"");
    }
    file(st, size, q, headers).await
}

/// `/f/{size}` behind Digest sign-in (MD5, qop=auth); the response is checked.
async fn auth_digest(st: AxState<Arc<State>>, size: Path<u64>, q: Query<Opts>, headers: HeaderMap) -> Response {
    use md5::Digest as _;
    const REALM: &str = "Test files";
    const NONCE: &str = "dcd98b7102dd2f0e8b11d0f600bfb0c093";
    let challenge = format!("Digest realm=\"{REALM}\", qop=\"auth\", nonce=\"{NONCE}\", opaque=\"5ccc069c403ebaf9f0171e9517f40e41\"");
    let Some(v) = headers.get(header::AUTHORIZATION).and_then(|v| v.to_str().ok()).and_then(|v| v.strip_prefix("Digest ")) else {
        return unauthorized(&challenge);
    };
    let get = |k: &str| {
        v.split(',').map(str::trim).find_map(|p| p.strip_prefix(&format!("{k}="))).map(|x| x.trim_matches('"').to_string()).unwrap_or_default()
    };
    let h = |s: String| hex::encode(md5::Md5::digest(s.as_bytes()));
    let ha1 = h(format!("{AUTH_USER}:{REALM}:{AUTH_PASS}"));
    let ha2 = h(format!("GET:{}", get("uri")));
    let want = h(format!("{ha1}:{NONCE}:{}:{}:auth:{ha2}", get("nc"), get("cnonce")));
    if get("username") != AUTH_USER || get("nonce") != NONCE || get("response") != want {
        return unauthorized(&challenge);
    }
    file(st, size, q, headers).await
}

/// `/f/{size}` only for a POST with [`POST_BODY`] (a download started by a form).
async fn post_file(st: AxState<Arc<State>>, size: Path<u64>, q: Query<Opts>, headers: HeaderMap, body: Bytes) -> Response {
    if body.as_ref() != POST_BODY.as_bytes() {
        return (StatusCode::FORBIDDEN, "bad form").into_response();
    }
    file(st, size, q, headers).await
}

/// A bot-check answer as Cloudflare sends it: 403, `cf-mitigated: challenge`, an HTML page.
async fn challenge() -> Response {
    let mut r = (StatusCode::FORBIDDEN, "<!DOCTYPE html><html><head><title>Just a moment...</title></head><body></body></html>").into_response();
    r.headers_mut().insert(header::CONTENT_TYPE, HeaderValue::from_static("text/html; charset=UTF-8"));
    r.headers_mut().insert("cf-mitigated", HeaderValue::from_static("challenge"));
    r
}

/// A file host's download page: HTML with a button that links to the real file.
async fn landing(Path(rest): Path<String>) -> Response {
    let body = format!("<!DOCTYPE html><html><body><a id=\"dl\" href=\"/f/{rest}\">Download</a></body></html>");
    let mut r = (StatusCode::OK, body).into_response();
    r.headers_mut().insert(header::CONTENT_TYPE, HeaderValue::from_static("text/html; charset=utf-8"));
    r
}

pub struct Server {
    pub addr: SocketAddr,
    pub state: Arc<State>,
}

impl Server {
    /// Start on an ephemeral localhost port.
    pub async fn start() -> Server {
        Self::start_on("127.0.0.1:0".parse().unwrap()).await
    }

    pub async fn start_on(addr: SocketAddr) -> Server {
        let state = Arc::new(State {
            seed: AtomicU64::new(1),
            version: AtomicU64::new(1),
            active: AtomicUsize::new(0),
            max_active: AtomicUsize::new(0),
            requests: AtomicUsize::new(0),
            drops_left: AtomicI64::new(0),
            stalls_left: AtomicI64::new(0),
            started: std::time::Instant::now(),
            files: Default::default(),
            site_log: Default::default(),
        });
        let app = Router::new()
            .route("/f/{size}", get(file))
            .route("/r/{size}", get(redirect))
            .route("/hls/{*rest}", get(hls))
            .route("/dash/{*rest}", get(dash))
            .route("/files/{*rest}", get(static_file))
            .route("/page/video.html", get(video_page))
            .route("/challenge/{*rest}", get(challenge))
            .route("/auth/basic/{size}", get(auth_basic))
            .route("/auth/digest/{size}", get(auth_digest))
            .route("/post/{size}", axum::routing::post(post_file))
            .route("/landing/{*rest}", get(landing))
            .route("/proxy.pac", get(pac::script))
            .route("/robots.txt", get(site::robots))
            .route("/site/", get(site::site_root))
            .route("/site/{*rest}", get(site::site))
            .route("/hf/{*rest}", get(site::hf))
            .with_state(state.clone());
        let listener = tokio::net::TcpListener::bind(addr).await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });
        Server { addr, state }
    }

    pub fn url(&self, path_and_query: &str) -> String {
        format!("http://{}{}", self.addr, path_and_query)
    }

    pub fn seed(&self) -> u64 {
        self.state.seed.load(Ordering::SeqCst)
    }

    /// Simulate the file being replaced on the server (new content and ETag).
    pub fn change_file(&self) {
        self.state.seed.fetch_add(1, Ordering::SeqCst);
        self.state.version.fetch_add(1, Ordering::SeqCst);
    }

    /// File requests served so far (also counts requests that arrived through a proxy).
    pub fn requests(&self) -> usize {
        self.state.requests.load(Ordering::SeqCst)
    }

    pub fn max_active(&self) -> usize {
        self.state.max_active.load(Ordering::SeqCst)
    }

    /// Serve the files of `dir` under `/files/`.
    pub fn serve_dir(&self, dir: impl Into<std::path::PathBuf>) {
        *self.state.files.lock() = Some(dir.into());
    }

    pub fn reset_stats(&self) {
        self.state.max_active.store(0, Ordering::SeqCst);
        self.state.requests.store(0, Ordering::SeqCst);
    }
}

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
struct Opts {
    throttle: Option<u64>,
    norange: Option<u8>,
    lie: Option<u8>,
    noetag: Option<u8>,
    nolength: Option<u8>,
    maxconn: Option<usize>,
    dropafter: Option<u64>,
    stall: Option<u8>,
    cd: Option<String>,
    digest: Option<String>,
}

/// SHA-256 of the generated file, base64 (cached per (seed, size)).
fn content_sha256_b64(seed: u64, size: u64) -> String {
    use base64::Engine as _;
    use sha2::Digest;
    static CACHE: std::sync::Mutex<Vec<((u64, u64), String)>> = std::sync::Mutex::new(Vec::new());
    if let Some((_, v)) = CACHE.lock().unwrap().iter().find(|(k, _)| *k == (seed, size)) {
        return v.clone();
    }
    let mut h = sha2::Sha256::new();
    let mut buf = vec![0u8; 1 << 20];
    let mut pos = 0;
    while pos < size {
        let n = ((size - pos) as usize).min(buf.len());
        fill(seed, pos, &mut buf[..n]);
        h.update(&buf[..n]);
        pos += n as u64;
    }
    let v = base64::engine::general_purpose::STANDARD.encode(h.finalize());
    CACHE.lock().unwrap().push(((seed, size), v.clone()));
    v
}

async fn redirect(Path(size): Path<u64>, RawQuery(q): RawQuery) -> Redirect {
    let q = q.map(|q| format!("?{q}")).unwrap_or_default();
    Redirect::to(&format!("/f/{size}{q}"))
}

struct ActiveGuard(Arc<State>);
impl ActiveGuard {
    fn new(st: &Arc<State>) -> Self {
        let n = st.active.fetch_add(1, Ordering::SeqCst) + 1;
        st.max_active.fetch_max(n, Ordering::SeqCst);
        ActiveGuard(st.clone())
    }
}
impl Drop for ActiveGuard {
    fn drop(&mut self) {
        self.0.active.fetch_sub(1, Ordering::SeqCst);
    }
}

/// Parse a single `bytes=` range into an inclusive `(first, last)`.
fn parse_range(v: &str, size: u64) -> Option<Result<(u64, u64), ()>> {
    let spec = v.trim().strip_prefix("bytes=")?;
    if spec.contains(',') {
        return None; // multi-range unsupported: serve the whole file
    }
    let (a, b) = spec.split_once('-')?;
    let r = if a.is_empty() {
        let n: u64 = b.parse().ok()?;
        if n == 0 || size == 0 {
            return Some(Err(()));
        }
        (size.saturating_sub(n), size - 1)
    } else {
        let first: u64 = a.parse().ok()?;
        let last = if b.is_empty() { size.saturating_sub(1) } else { b.parse::<u64>().ok()?.min(size.saturating_sub(1)) };
        if first >= size || last < first {
            return Some(Err(()));
        }
        (first, last)
    };
    Some(Ok(r))
}

async fn file(
    AxState(st): AxState<Arc<State>>,
    Path(size): Path<u64>,
    Query(q): Query<Opts>,
    headers: HeaderMap,
) -> Response {
    st.requests.fetch_add(1, Ordering::SeqCst);
    let etag = st.etag();
    let seed = st.seed.load(Ordering::SeqCst);
    let norange = q.norange.is_some();
    let lie = q.lie.is_some();

    if let Some(max) = q.maxconn
        && st.active.load(Ordering::SeqCst) >= max {
            return (StatusCode::SERVICE_UNAVAILABLE, "too many connections").into_response();
        }

    let mut range = None;
    if !norange && !lie {
        if let Some(v) = headers.get(header::RANGE).and_then(|v| v.to_str().ok()) {
            range = parse_range(v, size);
        }
        // If-Range: only honor the range if the validator still matches.
        if let Some(ir) = headers.get(header::IF_RANGE).and_then(|v| v.to_str().ok())
            && (q.noetag.is_some() || ir != etag) {
                range = None;
            }
    }
    let (status, start, end) = match range {
        Some(Ok((a, b))) => (StatusCode::PARTIAL_CONTENT, a, b + 1),
        Some(Err(())) => {
            let mut r = StatusCode::RANGE_NOT_SATISFIABLE.into_response();
            r.headers_mut().insert(
                header::CONTENT_RANGE,
                HeaderValue::from_str(&format!("bytes */{size}")).unwrap(),
            );
            return r;
        }
        None => (StatusCode::OK, 0, size),
    };

    let guard = ActiveGuard::new(&st);
    let drop_at = q
        .dropafter
        .filter(|_| st.drops_left.fetch_sub(1, Ordering::SeqCst) > 0);
    let stall = q.stall.is_some()
        && start > 0
        && status == StatusCode::PARTIAL_CONTENT
        && st.stalls_left.fetch_sub(1, Ordering::SeqCst) > 0;
    let throttle = q.throttle;

    struct S {
        pos: u64,
        end: u64,
        sent: u64,
        _guard: ActiveGuard,
    }
    let init = S { pos: start, end, sent: 0, _guard: guard };
    let stream = futures_util::stream::unfold(init, move |mut s| async move {
        if s.pos >= s.end {
            return None;
        }
        if stall && s.sent >= 64 * 1024 {
            futures_util::future::pending::<()>().await;
        }
        if let Some(d) = drop_at
            && s.sent >= d {
                let e = std::io::Error::new(std::io::ErrorKind::ConnectionReset, "simulated drop");
                // Yield the error; hyper aborts the connection. Mark finished afterwards.
                s.pos = s.end;
                return Some((Err(e), s));
            }
        let n = (64 * 1024).min(s.end - s.pos) as usize;
        let mut buf = vec![0u8; n];
        fill(seed, s.pos, &mut buf);
        if let Some(rate) = throttle {
            tokio::time::sleep(Duration::from_secs_f64(n as f64 / rate as f64)).await;
        }
        s.pos += n as u64;
        s.sent += n as u64;
        Some((Ok(Bytes::from(buf)), s))
    });

    let mut resp = Response::new(Body::from_stream(stream));
    *resp.status_mut() = status;
    let h = resp.headers_mut();
    h.insert(header::CONTENT_TYPE, HeaderValue::from_static("application/octet-stream"));
    if !(norange && q.nolength.is_some()) {
        h.insert(header::CONTENT_LENGTH, HeaderValue::from(end - start));
    }
    if !norange {
        h.insert(header::ACCEPT_RANGES, HeaderValue::from_static("bytes"));
    }
    if q.noetag.is_none() {
        h.insert(header::ETAG, HeaderValue::from_str(&etag).unwrap());
    }
    if status == StatusCode::PARTIAL_CONTENT {
        h.insert(
            header::CONTENT_RANGE,
            HeaderValue::from_str(&format!("bytes {}-{}/{}", start, end - 1, size)).unwrap(),
        );
    }
    match q.digest.as_deref() {
        Some("good") => {
            let v = format!("sha-256=:{}:", content_sha256_b64(seed, size));
            h.insert("repr-digest", HeaderValue::from_str(&v).unwrap());
        }
        Some("bad") => {
            h.insert("repr-digest", HeaderValue::from_static("sha-256=:47DEQpj8HBSa+/TImW+5JCeuQeRkm5NMpJWZG3hSuFU=:"));
        }
        _ => {}
    }
    if let Some(name) = &q.cd
        && let Ok(v) = HeaderValue::from_str(&format!("attachment; filename=\"{name}\"")) {
            h.insert(header::CONTENT_DISPOSITION, v);
        }
    resp
}

// ---------------------------------------------------------------- HLS

pub const HLS_SEGMENTS: u64 = 12;
pub const HLS_KEY: [u8; 16] = *b"0123456789abcdef";

/// Plaintext of segment `i` of rendition `variant`.
pub fn hls_segment(variant: &str, i: u64) -> Vec<u8> {
    let seed = variant.bytes().fold(7u64, |a, b| a.wrapping_mul(31).wrapping_add(b as u64));
    let len = 40_000 + (i * 997 % 5000) as usize;
    let mut v = vec![0u8; len];
    fill(seed, i * 100_000, &mut v);
    v
}

pub fn hls_init() -> Vec<u8> {
    b"INIT".repeat(250)
}

/// Expected output of a whole VOD rendition.
pub fn hls_expected(variant: &str, fmp4: bool) -> Vec<u8> {
    let mut v = if fmp4 { hls_init() } else { Vec::new() };
    for i in 0..HLS_SEGMENTS {
        v.extend(hls_segment(variant, i));
    }
    v
}

fn encrypt(data: &[u8], seq: u64) -> Vec<u8> {
    use aes::cipher::{BlockEncryptMut, KeyIvInit, block_padding::Pkcs7};
    let mut buf = data.to_vec();
    let len = buf.len();
    buf.resize(len + 16, 0);
    let iv = (seq as u128).to_be_bytes();
    let n = cbc::Encryptor::<aes::Aes128>::new(&HLS_KEY.into(), &iv.into())
        .encrypt_padded_mut::<Pkcs7>(&mut buf, len)
        .unwrap()
        .len();
    buf.truncate(n);
    buf
}

fn text(body: String) -> Response {
    let mut r = Response::new(Body::from(body));
    r.headers_mut().insert(header::CONTENT_TYPE, HeaderValue::from_static("application/vnd.apple.mpegurl"));
    r
}

fn media_playlist(flags: &str, first: u64, count: u64, ended: bool) -> String {
    let mut t = format!("#EXTM3U\n#EXT-X-VERSION:7\n#EXT-X-TARGETDURATION:1\n#EXT-X-MEDIA-SEQUENCE:{first}\n");
    if flags.contains("fmp4") {
        t += "#EXT-X-MAP:URI=\"init.mp4\"\n";
    }
    if flags.contains("drm") {
        t += "#EXT-X-KEY:METHOD=SAMPLE-AES,URI=\"skd://drm\",KEYFORMAT=\"com.apple.streamingkeydelivery\"\n";
    } else if flags.contains("aes") {
        t += "#EXT-X-KEY:METHOD=AES-128,URI=\"/hls/key.bin\"\n";
    }
    for i in first..first + count {
        t += &format!("#EXTINF:1.0,\nseg{i}.{}\n", if flags.contains("fmp4") { "m4s" } else { "ts" });
    }
    if ended {
        t += "#EXT-X-ENDLIST\n";
    }
    t
}

async fn hls(AxState(st): AxState<Arc<State>>, Path(rest): Path<String>) -> Response {
    if rest == "key.bin" {
        return Response::new(Body::from(HLS_KEY.to_vec()));
    }
    let parts: Vec<&str> = rest.split('/').collect();
    if parts.first() == Some(&"live") {
        let now = st.started.elapsed().as_secs();
        return match parts.get(1).copied() {
            Some("media.m3u8") => text(media_playlist("live", now.saturating_sub(2), 3.min(now + 1), false)),
            Some(seg) if seg.starts_with("seg") => {
                let i: u64 = seg[3..].split('.').next().and_then(|n| n.parse().ok()).unwrap_or(0);
                Response::new(Body::from(hls_segment("live", i)))
            }
            _ => StatusCode::NOT_FOUND.into_response(),
        };
    }
    let flags = parts.first().copied().unwrap_or("plain");
    match &parts[1..] {
        ["master.m3u8"] => {
            let audio = flags.contains("audio");
            let mut t = String::from("#EXTM3U\n");
            if audio {
                t += "#EXT-X-MEDIA:TYPE=AUDIO,GROUP-ID=\"aud\",NAME=\"English\",DEFAULT=YES,URI=\"aud/media.m3u8\"\n";
            }
            let a = if audio { ",AUDIO=\"aud\"" } else { "" };
            t += &format!("#EXT-X-STREAM-INF:BANDWIDTH=800000,RESOLUTION=640x360{a}\nlo/media.m3u8\n");
            t += &format!("#EXT-X-STREAM-INF:BANDWIDTH=3000000,RESOLUTION=1280x720{a}\nhi/media.m3u8\n");
            text(t)
        }
        [_, "media.m3u8"] => text(media_playlist(flags, 0, HLS_SEGMENTS, true)),
        [_, "init.mp4"] => Response::new(Body::from(hls_init())),
        [v, seg] if seg.starts_with("seg") => {
            let i: u64 = match seg[3..].split('.').next().and_then(|n| n.parse().ok()) {
                Some(i) => i,
                None => return StatusCode::NOT_FOUND.into_response(),
            };
            if flags.contains("slow") {
                tokio::time::sleep(Duration::from_millis(100)).await;
            }
            let data = hls_segment(v, i);
            let data = if flags.contains("aes") { encrypt(&data, i) } else { data };
            Response::new(Body::from(data))
        }
        _ => StatusCode::NOT_FOUND.into_response(),
    }
}

/// A page with a large video element and a player-style playlist fetch (for overlay tests).
async fn video_page() -> Response {
    let html = r#"<!doctype html><html><head><meta charset="utf-8"><title>Test Video Page</title>
<style>body{font:16px system-ui;margin:24px;background:#f4f4f4} video{background:#000;display:block}</style></head>
<body><h1>Sample video</h1>
<video id="v" width="800" height="450" controls src="/f/5000000?cd=sample-clip.mp4"></video>
<p>Below the video.</p>
<script>fetch('/hls/plain/master.m3u8').then(r=>r.text()).then(()=>fetch('/hls/plain/hi/media.m3u8'));</script>
</body></html>"#;
    let mut r = Response::new(Body::from(html));
    r.headers_mut().insert(header::CONTENT_TYPE, HeaderValue::from_static("text/html; charset=utf-8"));
    r
}

// ---------------------------------------------------------------- DASH

pub const DASH_SEGMENTS: u64 = 8;
/// Segment durations (ms) of the `timeline` style: `S t=0 d=2000 r=4`, `S d=1500 r=1`,
/// `S d=1000 r=-1` (until the 14 s period ends).
const DASH_TIMELINE_MS: [u64; 8] = [2000, 2000, 2000, 2000, 2000, 1500, 1500, 1000];
/// `(id, width, height, bandwidth)` of the video representations.
pub const DASH_VIDEO: [(&str, u32, u32, u64); 3] = [("v360", 640, 360, 800_000), ("v720", 1280, 720, 3_000_000), ("v1080", 1920, 1080, 5_000_000)];

fn rep_seed(rep: &str) -> u64 {
    rep.bytes().fold(11u64, |a, b| a.wrapping_mul(131).wrapping_add(b as u64))
}

/// Init segment of representation `rep` (opaque bytes, like fMP4 to a downloader).
pub fn dash_init(rep: &str) -> Vec<u8> {
    let mut v = vec![0u8; 700 + rep.len()];
    fill(rep_seed(rep) ^ 0xff, 0, &mut v);
    v
}

/// Media segment `i` (0-based) of representation `rep`.
pub fn dash_segment(rep: &str, i: u64) -> Vec<u8> {
    let len = 20_000 + (i * 1237 % 4000) as usize;
    let mut v = vec![0u8; len];
    fill(rep_seed(rep), i * 50_000, &mut v);
    v
}

/// What a downloader should end up with for one track: init + all segments.
pub fn dash_expected(rep: &str) -> Vec<u8> {
    let mut v = dash_init(rep);
    for i in 0..DASH_SEGMENTS {
        v.extend(dash_segment(rep, i));
    }
    v
}

/// The `base` style's single file: init, a `sidx` box, then the segments. Returns the
/// file and the `sidx` byte range (inclusive).
fn dash_single(rep: &str) -> (Vec<u8>, (u64, u64)) {
    let segs: Vec<Vec<u8>> = (0..DASH_SEGMENTS).map(|i| dash_segment(rep, i)).collect();
    let mut sidx = Vec::new();
    sidx.extend(0u32.to_be_bytes()); // version 0, flags
    sidx.extend(1u32.to_be_bytes()); // reference_ID
    sidx.extend(1000u32.to_be_bytes()); // timescale
    sidx.extend(0u32.to_be_bytes()); // earliest presentation time
    sidx.extend(0u32.to_be_bytes()); // first offset
    sidx.extend(0u16.to_be_bytes());
    sidx.extend((segs.len() as u16).to_be_bytes());
    for s in &segs {
        sidx.extend((s.len() as u32).to_be_bytes());
        sidx.extend(1750u32.to_be_bytes());
        sidx.extend(0x9000_0000u32.to_be_bytes());
    }
    let mut out = dash_init(rep);
    let start = out.len() as u64;
    out.extend((sidx.len() as u32 + 8).to_be_bytes());
    out.extend(b"sidx");
    out.extend(sidx);
    let end = out.len() as u64 - 1;
    for s in segs {
        out.extend(s);
    }
    (out, (start, end))
}

fn dash_rep(flags: &str, id: &str, attrs: &str) -> String {
    let body = if flags.contains("list") {
        let urls: String = (0..DASH_SEGMENTS).map(|i| format!("<SegmentURL media=\"{id}/list-{i}.m4s\"/>")).collect();
        format!("<SegmentList timescale=\"1000\" duration=\"1750\"><Initialization sourceURL=\"{id}/init.mp4\"/>{urls}</SegmentList>")
    } else if flags.contains("base") {
        let (_, (a, b)) = dash_single(id);
        format!("<BaseURL>{id}/single.mp4</BaseURL><SegmentBase indexRange=\"{a}-{b}\"><Initialization range=\"0-{}\"/></SegmentBase>", a - 1)
    } else {
        String::new()
    };
    format!("<Representation id=\"{id}\" {attrs}>{body}</Representation>\n")
}

fn dash_mpd(flags: &str) -> String {
    let template = if flags.contains("timeline") {
        "<SegmentTemplate timescale=\"1000\" initialization=\"$RepresentationID$/init.mp4\" media=\"$RepresentationID$/t-$Time$.m4s\"><SegmentTimeline><S t=\"0\" d=\"2000\" r=\"4\"/><S d=\"1500\" r=\"1\"/><S d=\"1000\" r=\"-1\"/></SegmentTimeline></SegmentTemplate>"
    } else if flags.contains("number") {
        "<SegmentTemplate timescale=\"1000\" duration=\"1750\" startNumber=\"1\" initialization=\"$RepresentationID$/init.mp4?bw=$Bandwidth$\" media=\"$RepresentationID$/seg-$Number%05d$.m4s?bw=$Bandwidth$\"/>"
    } else {
        ""
    };
    let drm = if flags.contains("drm") {
        "<ContentProtection schemeIdUri=\"urn:mpeg:dash:mp4protection:2011\" value=\"cenc\"/><ContentProtection schemeIdUri=\"urn:uuid:edef8ba9-79d6-4ace-a3c8-27dcd51d21ed\"/>"
    } else {
        ""
    };
    let mut t = String::from("<?xml version=\"1.0\" encoding=\"utf-8\"?>\n<MPD xmlns=\"urn:mpeg:dash:schema:mpd:2011\" type=\"static\" mediaPresentationDuration=\"PT14S\" minBufferTime=\"PT2S\" profiles=\"urn:mpeg:dash:profile:isoff-on-demand:2011\">\n<Period id=\"p0\">\n<BaseURL>content/</BaseURL>\n");
    t += &format!("<AdaptationSet contentType=\"video\" mimeType=\"video/mp4\" segmentAlignment=\"true\">{drm}{template}\n");
    for (id, w, h, bw) in DASH_VIDEO {
        t += &dash_rep(flags, id, &format!("bandwidth=\"{bw}\" width=\"{w}\" height=\"{h}\" codecs=\"avc1.64001f\""));
    }
    t += "</AdaptationSet>\n";
    if flags.contains("audio") {
        t += &format!("<AdaptationSet contentType=\"audio\" mimeType=\"audio/mp4\" lang=\"en\">{template}\n");
        t += &dash_rep(flags, "aud", "bandwidth=\"128000\" codecs=\"mp4a.40.2\" audioSamplingRate=\"48000\"");
        t += "</AdaptationSet>\n";
    }
    t += "</Period>\n</MPD>\n";
    t
}

/// Serve `data` honouring a single `Range` header.
fn ranged(data: Vec<u8>, headers: &HeaderMap) -> Response {
    let size = data.len() as u64;
    match headers.get(header::RANGE).and_then(|v| v.to_str().ok()).and_then(|v| parse_range(v, size)) {
        Some(Ok((a, b))) => {
            let mut r = Response::new(Body::from(data[a as usize..=b as usize].to_vec()));
            *r.status_mut() = StatusCode::PARTIAL_CONTENT;
            r.headers_mut().insert(header::CONTENT_RANGE, HeaderValue::from_str(&format!("bytes {a}-{b}/{size}")).unwrap());
            r
        }
        Some(Err(())) => StatusCode::RANGE_NOT_SATISFIABLE.into_response(),
        None => Response::new(Body::from(data)),
    }
}

async fn dash(Path(rest): Path<String>, headers: HeaderMap) -> Response {
    let parts: Vec<&str> = rest.split('/').collect();
    let flags = parts.first().copied().unwrap_or("number");
    match &parts[1..] {
        ["manifest.mpd"] => {
            let mut r = Response::new(Body::from(dash_mpd(flags)));
            r.headers_mut().insert(header::CONTENT_TYPE, HeaderValue::from_static("application/dash+xml"));
            r
        }
        ["content", rep, "init.mp4"] => Response::new(Body::from(dash_init(rep))),
        ["content", rep, "single.mp4"] => ranged(dash_single(rep).0, &headers),
        ["content", rep, seg] => {
            let n = |prefix: &str| seg.strip_prefix(prefix).and_then(|s| s.split('.').next()).and_then(|s| s.parse::<u64>().ok());
            let index = if let Some(k) = n("seg-") {
                k.checked_sub(1)
            } else if let Some(k) = n("list-") {
                Some(k)
            } else if let Some(t) = n("t-") {
                let mut acc = 0;
                DASH_TIMELINE_MS.iter().position(|d| {
                    let hit = acc == t;
                    acc += d;
                    hit
                }).map(|p| p as u64)
            } else {
                None
            };
            match index.filter(|i| *i < DASH_SEGMENTS) {
                Some(i) => {
                    if flags.contains("slow") {
                        tokio::time::sleep(Duration::from_millis(100)).await;
                    }
                    Response::new(Body::from(dash_segment(rep, i)))
                }
                None => StatusCode::NOT_FOUND.into_response(),
            }
        }
        _ => StatusCode::NOT_FOUND.into_response(),
    }
}

async fn static_file(AxState(st): AxState<Arc<State>>, Path(rest): Path<String>, headers: HeaderMap) -> Response {
    let Some(dir) = st.files.lock().clone() else { return StatusCode::NOT_FOUND.into_response() };
    if rest.split('/').any(|p| p == ".." || p.is_empty()) {
        return StatusCode::NOT_FOUND.into_response();
    }
    match std::fs::read(dir.join(&rest)) {
        Ok(data) => ranged(data, &headers),
        Err(_) => StatusCode::NOT_FOUND.into_response(),
    }
}
