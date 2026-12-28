//! A single download: probe, adaptive multi-connection transfer, crash-safe resume.

use crate::error::{Error, Result};
use crate::fileio;
use crate::filename;
use crate::http::{header_map, header_str, header_text, if_range_value, parse_content_range, response_error};
use crate::limiter::Limiter;
use crate::segment::{Assignment, Segment, SegmentView, Table};
use crate::state::{PART_SUFFIX, STATE_VERSION, SavedState};
use futures_util::StreamExt;
use parking_lot::Mutex;
use reqwest::StatusCode;
use reqwest::header::{self, HeaderMap};
use serde::{Deserialize, Serialize};
use std::fs::File;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};
use tokio::sync::watch;
use tokio::task::JoinSet;
use tokio_util::sync::CancellationToken;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DownloadRequest {
    pub url: String,
    #[serde(default)]
    pub headers: Vec<(String, String)>,
    pub dest_dir: PathBuf,
    #[serde(default)]
    pub file_name: Option<String>,
    /// Expected checksum, e.g. `sha256:…`; verified before the file is finalized.
    #[serde(default)]
    pub checksum: Option<String>,
}

impl DownloadRequest {
    pub fn new(url: impl Into<String>, dest_dir: impl Into<PathBuf>) -> Self {
        Self { url: url.into(), headers: Vec::new(), dest_dir: dest_dir.into(), file_name: None, checksum: None }
    }
}

pub enum Job {
    New(DownloadRequest),
    Resume(SavedState),
}

#[derive(Debug, Clone)]
pub struct DownloadOptions {
    /// Upper bound on parallel connections. The engine ramps up adaptively and only adds
    /// connections while aggregate throughput keeps rising.
    pub max_connections: usize,
    pub initial_connections: usize,
    /// The ramp never goes below this many connections (owner's request, 2026-12-06: at
    /// least 10), unless the server or the user allows fewer (`max_connections`, a site's
    /// or the server's own cap) or the file is too small to split that far.
    pub min_connections: usize,
    pub min_split_size: u64,
    pub flush_size: usize,
    pub save_interval: Duration,
    pub stall_timeout: Duration,
    pub max_retries: u32,
    /// Applied in order (e.g. per-download then global).
    pub limiters: Vec<Arc<Limiter>>,
    /// Connection permits shared by all downloads from the same server (politeness cap).
    /// Each connection holds one permit for its lifetime.
    pub host_permits: Option<Arc<tokio::sync::Semaphore>>,
    /// Free bytes on the volume of a path (overridable for tests).
    pub free_space: fn(&Path) -> Option<u64>,
    /// Extra free space to keep on top of the bytes still to download.
    pub disk_margin: u64,
    /// User name and password for sites that ask (HTTP 401). Never saved to the state file.
    pub credentials: Option<crate::auth::Credentials>,
    /// A download started by a form: method and body sent with every request. Never saved
    /// to the state file (forms often carry tokens).
    pub request_body: Option<RequestBody>,
    /// "Watch while downloading": fill the file in order (and its tail early).
    pub sequential: bool,
}

/// Method and body of a download the browser started with a form (POST).
#[derive(Clone, PartialEq, Eq)]
pub struct RequestBody {
    pub method: String,
    pub body: Vec<u8>,
}

impl std::fmt::Debug for RequestBody {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RequestBody").field("method", &self.method).field("body", &format_args!("{} bytes", self.body.len())).finish()
    }
}

/// How every request of a download is built: method, body, headers and sign-in.
struct Requester {
    client: reqwest::Client,
    method: reqwest::Method,
    body: Option<bytes::Bytes>,
    headers: HeaderMap,
    auth: crate::auth::Auth,
    /// Origin of the link the download was started with. Cookies and sign-in headers the
    /// caller gave belong to it and are never sent anywhere else (e.g. to the CDN a
    /// redirect led to, which may also reject a signed URL that comes with them).
    origin: Option<String>,
}

/// Caller-supplied headers that carry credentials.
const PRIVATE_HEADERS: [header::HeaderName; 3] = [header::COOKIE, header::AUTHORIZATION, header::PROXY_AUTHORIZATION];

impl Requester {
    fn new(client: &reqwest::Client, url: &str, headers: HeaderMap, opts: &DownloadOptions) -> Self {
        let (method, body) = match &opts.request_body {
            Some(r) => (reqwest::Method::from_bytes(r.method.as_bytes()).unwrap_or(reqwest::Method::POST), Some(bytes::Bytes::from(r.body.clone()))),
            None => (reqwest::Method::GET, None),
        };
        let origin = url::Url::parse(url).ok().map(|u| crate::auth::origin(&u));
        Self { client: client.clone(), method, body, headers, auth: crate::auth::Auth::new(opts.credentials.clone()), origin }
    }

    fn build(&self, url: &str) -> reqwest::RequestBuilder {
        let parsed = url::Url::parse(url).ok();
        let mut headers = self.headers.clone();
        let same_origin = match (&self.origin, &parsed) {
            (Some(o), Some(u)) => *o == crate::auth::origin(u),
            _ => true,
        };
        if !same_origin {
            for h in &PRIVATE_HEADERS {
                headers.remove(h);
            }
        }
        let mut rb = self.client.request(self.method.clone(), url).headers(headers);
        if let Some(b) = &self.body {
            rb = rb.body(b.clone());
        }
        if let Some(u) = &parsed
            && let Some(h) = self.auth.header(self.method.as_str(), u)
        {
            rb = rb.header(header::AUTHORIZATION, h);
        }
        rb
    }

    /// Send, answering a sign-in challenge (and a stale-nonce renewal) when credentials
    /// are known. Without credentials a 401 comes back for the caller to report.
    async fn send(&self, url: &str, extra: &[(header::HeaderName, String)]) -> Result<reqwest::Response> {
        let make = |url: &str| {
            let mut rb = self.build(url);
            for (k, v) in extra {
                rb = rb.header(k, v);
            }
            rb
        };
        let mut resp = make(url).send().await?;
        for _ in 0..2 {
            if resp.status() != StatusCode::UNAUTHORIZED || !self.auth.has_credentials() {
                break;
            }
            // The site that answered 401 (after any redirect) is the one asking: sign in
            // there directly. The response's URL then becomes the download's address.
            let asked = resp.url().clone();
            self.auth.on_401(&asked, resp.headers())?;
            resp = make(asked.as_str()).send().await?;
        }
        Ok(resp)
    }
}

/// Connections every splittable download uses at least (see `min_connections`).
pub const MIN_CONNECTIONS: usize = 10;

impl Default for DownloadOptions {
    fn default() -> Self {
        Self {
            max_connections: 16,
            initial_connections: MIN_CONNECTIONS,
            min_connections: MIN_CONNECTIONS,
            min_split_size: 1024 * 1024,
            flush_size: 512 * 1024,
            save_interval: Duration::from_secs(2),
            stall_timeout: Duration::from_secs(12),
            max_retries: 8,
            limiters: Vec::new(),
            host_permits: None,
            free_space: fileio::free_space,
            disk_margin: 64 * 1024 * 1024,
            credentials: None,
            request_body: None,
            sequential: false,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Phase {
    Probing,
    Downloading,
    Finalizing,
    Verifying,
    Completed,
    Paused,
    Failed,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Progress {
    pub phase: Phase,
    pub url: String,
    pub file_name: Option<String>,
    pub file_path: Option<PathBuf>,
    pub state_path: Option<PathBuf>,
    pub total: Option<u64>,
    pub downloaded: u64,
    /// Bytes per second (smoothed).
    pub speed: f64,
    pub eta_secs: Option<f64>,
    pub connections: usize,
    pub resumable: bool,
    pub error: Option<String>,
    pub segments: Vec<SegmentView>,
    /// Set when the server refused extra connections (HTTP 429/503): the most it accepted.
    pub server_limit: Option<usize>,
    /// Bytes complete from the start of the file, with no gap (what a player can read).
    pub contiguous: u64,
    /// Where the complete part at the end of the file starts (players read an index there).
    pub tail_from: Option<u64>,
    /// Connection errors so far that a connection recovered from (retried or dropped);
    /// with `last_retry_error`, for the download's log.
    pub retries: u64,
    pub last_retry_error: Option<String>,
}

impl Progress {
    pub fn new(url: &str) -> Self {
        Self {
            phase: Phase::Probing,
            url: url.to_string(),
            file_name: None,
            file_path: None,
            state_path: None,
            total: None,
            downloaded: 0,
            speed: 0.0,
            eta_secs: None,
            connections: 0,
            resumable: false,
            error: None,
            segments: Vec::new(),
            server_limit: None,
            contiguous: 0,
            tail_from: None,
            retries: 0,
            last_retry_error: None,
        }
    }
}

#[derive(Debug)]
#[allow(clippy::large_enum_variant)] // one value per finished download
pub enum Outcome {
    Completed { path: PathBuf, size: u64 },
    Paused { state: SavedState },
}

struct Ctx {
    req: Requester,
    url: String,
    final_url: Mutex<String>,
    if_range: Option<String>,
    total: Option<u64>,
    rangeable: bool,
    file: Arc<File>,
    table: Mutex<Table>,
    opts: DownloadOptions,
    /// Cancelled on user pause/cancel or on a fatal error.
    stop: CancellationToken,
    fatal: Mutex<Option<Error>>,
    alive: AtomicUsize,
    /// Connections that should exit at their next opportunity (ramp shrinking).
    retire: AtomicUsize,
    /// Lowered when the server refuses extra connections.
    conn_cap: AtomicUsize,
    /// Connections the server accepted when it refused more (0 = it never did).
    server_limit: AtomicUsize,
    /// Recovered connection errors and the latest one (see `Progress::retries`).
    retries: std::sync::atomic::AtomicU64,
    last_retry_error: Mutex<Option<String>>,
}

impl Ctx {
    fn note_retry(&self, e: &Error) {
        self.retries.fetch_add(1, Ordering::Relaxed);
        *self.last_retry_error.lock() = Some(e.to_string());
    }
}

impl Ctx {
    fn set_fatal(&self, e: Error) {
        let mut f = self.fatal.lock();
        if f.is_none() {
            tracing::warn!(error = %e, "download failed");
            *f = Some(e);
        }
        self.stop.cancel();
    }

    /// Issue a ranged GET for `[from, to)` and validate the response.
    async fn request_range(&self, from: u64, to: u64) -> Result<reqwest::Response> {
        if !self.rangeable {
            let url = self.final_url.lock().clone();
            let resp = self.req.send(&url, &[]).await?;
            if !resp.status().is_success() {
                return Err(response_error(resp.status(), resp.headers()));
            }
            return Ok(resp);
        }
        let range = if to == u64::MAX {
            format!("bytes={from}-")
        } else {
            format!("bytes={from}-{}", to - 1)
        };
        let mut url = self.final_url.lock().clone();
        for attempt in 0..2 {
            let mut extra = vec![(header::RANGE, range.clone())];
            if let Some(v) = &self.if_range {
                extra.push((header::IF_RANGE, v.clone()));
            }
            let resp = self.req.send(&url, &extra).await?;
            let st = resp.status();
            if st == StatusCode::PARTIAL_CONTENT {
                let cr = header_str(resp.headers(), header::CONTENT_RANGE)
                    .and_then(|v| parse_content_range(&v))
                    .ok_or_else(|| Error::Protocol("206 without a valid Content-Range".into()))?;
                if cr.first != from {
                    return Err(Error::Protocol(format!(
                        "asked for offset {from}, server sent {}",
                        cr.first
                    )));
                }
                if let (Some(t), Some(ct)) = (self.total, cr.total)
                    && t != ct {
                        return Err(Error::FileChanged);
                    }
                if attempt > 0 {
                    *self.final_url.lock() = resp.url().to_string();
                }
                return Ok(resp);
            }
            if st == StatusCode::OK {
                // The server sent the whole file instead of our range: either our If-Range
                // validator no longer matches (file changed) or it ignores ranges entirely.
                let etag = header_str(resp.headers(), header::ETAG);
                let len = resp.content_length();
                let same = match (&self.if_range, &etag) {
                    (Some(ours), Some(theirs)) => ours == theirs,
                    (Some(_), None) => false,
                    (None, _) => len == self.total,
                };
                return Err(if same {
                    Error::Protocol("server ignored the range request".into())
                } else {
                    Error::FileChanged
                });
            }
            if st == StatusCode::RANGE_NOT_SATISFIABLE {
                return Err(Error::FileChanged);
            }
            // A signed CDN URL from an earlier redirect may have expired: re-resolve once.
            if matches!(st.as_u16(), 401 | 403 | 404 | 410) && attempt == 0 && url != self.url {
                url = self.url.clone();
                continue;
            }
            return Err(response_error(st, resp.headers()));
        }
        unreachable!()
    }
}

/// Run a download to completion, pause (via `cancel`) or failure.
///
/// Progress snapshots are published on `progress`. On pause or failure the resume state is
/// saved and its path published in `Progress::state_path`.
pub async fn run(
    client: reqwest::Client,
    job: Job,
    opts: DownloadOptions,
    progress: watch::Sender<Progress>,
    cancel: CancellationToken,
) -> Result<Outcome> {
    let url = match &job {
        Job::New(r) => r.url.clone(),
        Job::Resume(s) => s.url.clone(),
    };
    let mut p = Progress::new(&url);
    progress.send_replace(p.clone());
    let given = match &job {
        Job::New(r) => r.checksum.as_deref(),
        Job::Resume(s) => s.checksum.as_deref(),
    };
    if let Err(e) = crate::checksum::parse_given(given) {
        // Refuse up front rather than download the file and skip the check.
        p.phase = Phase::Failed;
        p.error = Some(e.to_string());
        progress.send_replace(p);
        return Err(e);
    }

    // Politeness: the first connection waits for a free per-server permit.
    let mut first_permit = None;
    if let Some(sem) = &opts.host_permits {
        tokio::select! {
            p = sem.clone().acquire_owned() => first_permit = p.ok(),
            _ = cancel.cancelled() => {
                p.phase = Phase::Paused;
                progress.send_replace(p);
                return Err(Error::Cancelled);
            }
        }
    }
    let started = prepare(&client, job, &opts, &cancel).await;
    let (ctx, mut saved, first) = match started {
        Ok(v) => v,
        Err(e) => {
            p.phase = Phase::Failed;
            p.error = Some(e.to_string());
            progress.send_replace(p);
            return Err(e);
        }
    };
    p.file_name = saved.file_path.file_name().map(|n| n.to_string_lossy().into_owned());
    p.file_path = Some(saved.file_path.clone());
    p.state_path = Some(saved.state_path());
    p.total = ctx.total;
    p.resumable = ctx.rangeable;
    p.phase = Phase::Downloading;
    progress.send_replace(p.clone());

    let result = coordinate(&ctx, &mut saved, first, first_permit, &progress, &mut p).await;

    match result {
        Ok(()) => {}
        Err(e) => {
            p.phase = Phase::Failed;
            p.error = Some(e.to_string());
            progress.send_replace(p);
            return Err(e);
        }
    }

    let fatal = ctx.fatal.lock().take();
    if let Some(e) = fatal {
        save_state(&ctx, &mut saved).await.ok();
        p.phase = Phase::Failed;
        p.error = Some(e.to_string());
        progress.send_replace(p);
        return Err(e);
    }

    let complete = ctx.table.lock().is_complete();
    if !complete {
        // Paused by the user (or every worker gave up without a fatal error).
        save_state(&ctx, &mut saved).await?;
        if cancel.is_cancelled() {
            p.phase = Phase::Paused;
            p.speed = 0.0;
            p.connections = 0;
            progress.send_replace(p);
            return Ok(Outcome::Paused { state: saved });
        }
        let e = Error::Protocol("all connections failed".into());
        p.phase = Phase::Failed;
        p.error = Some(e.to_string());
        progress.send_replace(p);
        return Err(e);
    }

    let expected = crate::checksum::parse_given(saved.checksum.as_deref())?
        .or_else(|| saved.digest.as_deref().and_then(crate::checksum::parse_header));
    if let Some(exp) = expected {
        p.phase = Phase::Verifying;
        progress.send_replace(p.clone());
        let file = ctx.file.clone();
        let part = saved.part_path.clone();
        let r = tokio::task::spawn_blocking(move || {
            file.sync_all().map_err(|e| e.to_string())?;
            crate::checksum::verify(&part, &exp)
        })
        .await
        .map_err(|e| Error::Io(std::io::Error::other(e)))?;
        if let Err(msg) = r {
            // Corrupt data is useless for resuming: start over next time.
            let _ = std::fs::remove_file(&saved.part_path);
            saved.remove();
            let e = Error::ChecksumMismatch(msg);
            p.phase = Phase::Failed;
            p.error = Some(e.to_string());
            p.state_path = None;
            progress.send_replace(p);
            return Err(e);
        }
    }

    p.phase = Phase::Finalizing;
    progress.send_replace(p.clone());
    let size = ctx.table.lock().total_written();
    let file = ctx.file.clone();
    let part = saved.part_path.clone();
    let mut dest = saved.file_path.clone();
    let final_path = tokio::task::spawn_blocking(move || -> std::io::Result<PathBuf> {
        file.sync_all()?;
        if file.metadata()?.len() != size {
            file.set_len(size)?;
        }
        drop(file);
        if dest.exists() {
            let dir = dest.parent().map(PathBuf::from).unwrap_or_default();
            let name = dest.file_name().unwrap().to_string_lossy().into_owned();
            dest = filename::unique_path(&dir, &name, PART_SUFFIX);
        }
        std::fs::rename(&part, &dest)?;
        Ok(dest)
    })
    .await
    .map_err(|e| Error::Io(std::io::Error::other(e)))??;
    saved.remove();

    p.phase = Phase::Completed;
    p.downloaded = size;
    p.total = Some(size);
    p.speed = 0.0;
    p.eta_secs = Some(0.0);
    p.connections = 0;
    p.file_name = final_path.file_name().map(|n| n.to_string_lossy().into_owned());
    p.file_path = Some(final_path.clone());
    p.state_path = None;
    p.segments = ctx.table.lock().views();
    progress.send_replace(p);
    Ok(Outcome::Completed { path: final_path, size })
}

/// Refuse to start when the volume can't hold the rest of the file plus a margin.
/// Unknown free space (e.g. some network shares) is not an error.
fn check_space(opts: &DownloadOptions, path: &Path, remaining: u64) -> Result<()> {
    let need = remaining.saturating_add(opts.disk_margin);
    match (opts.free_space)(path) {
        Some(free) if free < need => Err(Error::DiskFull { need, free }),
        _ => Ok(()),
    }
}

type Prepared = (Arc<Ctx>, SavedState, Option<(usize, reqwest::Response)>);

async fn prepare(
    client: &reqwest::Client,
    job: Job,
    opts: &DownloadOptions,
    cancel: &CancellationToken,
) -> Result<Prepared> {
    match job {
        Job::New(req) => probe_new(client, req, opts, cancel).await,
        Job::Resume(saved) => {
            if let Some(t) = saved.total {
                check_space(opts, &saved.part_path, t.saturating_sub(saved.downloaded()))?;
            }
            let part = saved.part_path.clone();
            let total = saved.total;
            let file = tokio::task::spawn_blocking(move || {
                let f = fileio::open_part_file(&part, None, false)?;
                if let Some(t) = total
                    && f.metadata()?.len() != t {
                        f.set_len(t)?;
                    }
                Ok::<_, std::io::Error>(f)
            })
            .await
            .map_err(|e| Error::Io(std::io::Error::other(e)))?
            .map_err(|e| Error::State(format!("partial file unavailable: {e}")))?;
            let segs = saved
                .segments
                .iter()
                .map(|&(s, w, e)| Segment::new(s, e, w))
                .collect();
            let ctx = Arc::new(Ctx {
                req: Requester::new(client, &saved.url, header_map(&saved.headers), opts),
                url: saved.url.clone(),
                final_url: Mutex::new(saved.final_url.clone()),
                if_range: if_range_value(saved.etag.as_deref(), saved.last_modified.as_deref()),
                total: saved.total,
                rangeable: saved.splittable,
                file: Arc::new(file),
                table: Mutex::new({
                    let mut t = Table::new(segs, saved.splittable, opts.min_split_size);
                    if opts.sequential {
                        t.make_sequential();
                    }
                    t
                }),
                opts: opts.clone(),
                stop: cancel.child_token(),
                fatal: Mutex::new(None),
                alive: AtomicUsize::new(0),
                retire: AtomicUsize::new(0),
                conn_cap: AtomicUsize::new(opts.max_connections.max(1)),
                server_limit: AtomicUsize::new(0),
                retries: Default::default(),
                last_retry_error: Mutex::new(None),
            });
            Ok((ctx, saved, None))
        }
    }
}

async fn probe_new(
    client: &reqwest::Client,
    req: DownloadRequest,
    opts: &DownloadOptions,
    cancel: &CancellationToken,
) -> Result<Prepared> {
    let rq = Requester::new(client, &req.url, header_map(&req.headers), opts);
    let range = [(header::RANGE, "bytes=0-".to_string())];
    let send = |with_range: bool| rq.send(&req.url, if with_range { &range[..] } else { &[] });
    let mut resp = tokio::select! {
        r = send(true) => r?,
        _ = cancel.cancelled() => return Err(Error::Cancelled),
    };
    if resp.status() == StatusCode::RANGE_NOT_SATISFIABLE {
        // Typically an empty file.
        resp = send(false).await?;
    }
    if resp.status() == StatusCode::PARTIAL_CONTENT
        && header_str(resp.headers(), header::CONTENT_RANGE)
            .and_then(|v| parse_content_range(&v))
            .is_some_and(|cr| cr.total.is_none())
    {
        // `bytes 0-N/*`: only a slice of a file of unknown size, whose end would look like
        // the end of the file. Ask for the whole file instead.
        drop(resp);
        resp = send(false).await?;
    }
    let st = resp.status();
    let h = resp.headers().clone();
    let encoded = header_str(&h, header::CONTENT_ENCODING)
        .is_some_and(|v| !v.eq_ignore_ascii_case("identity"));
    let (total, rangeable) = if st == StatusCode::PARTIAL_CONTENT {
        let cr = header_str(&h, header::CONTENT_RANGE)
            .and_then(|v| parse_content_range(&v))
            .ok_or_else(|| Error::Protocol("206 without a valid Content-Range".into()))?;
        if cr.first != 0 {
            return Err(Error::Protocol("server returned a range not starting at 0".into()));
        }
        if cr.total.is_none() {
            return Err(Error::Protocol("server sends only part of a file of unknown size".into()));
        }
        (cr.total, !encoded)
    } else if st == StatusCode::OK {
        // We asked for `bytes=0-` and got 200, so the server ignored the Range header.
        // `Accept-Ranges: bytes` is often a lie; verify with a 1-byte range before trusting it.
        let accepts = header_str(&h, header::ACCEPT_RANGES)
            .is_some_and(|v| v.to_ascii_lowercase().contains("bytes"));
        let len = if encoded { None } else { resp.content_length() };
        let verified = match len {
            Some(l) if accepts && l >= 2 * opts.min_split_size => {
                verify_ranges(&rq, resp.url().as_str(), l).await
            }
            _ => false,
        };
        (len, verified)
    } else {
        return Err(response_error(st, &h));
    };

    let etag = header_str(&h, header::ETAG);
    // A 206 carries Content-Digest for the slice only; Repr-Digest covers the whole file.
    let digest = h
        .get("repr-digest")
        .or_else(|| if st == StatusCode::OK { h.get("digest") } else { None })
        .and_then(|v| v.to_str().ok())
        .map(str::to_string);
    let last_modified = header_str(&h, header::LAST_MODIFIED);
    let content_type = header_str(&h, header::CONTENT_TYPE);
    let cd = header_text(&h, header::CONTENT_DISPOSITION);
    let final_url = resp.url().clone();
    if is_page_not_file(content_type.as_deref(), cd.as_deref(), total, req.file_name.as_deref(), &req.url) {
        return Err(Error::WebPage);
    }
    let name = filename::resolve(req.file_name.as_deref(), cd.as_deref(), &final_url, content_type.as_deref());

    if let Some(t) = total {
        check_space(opts, &req.dest_dir, t)?;
    }
    let dest_dir = req.dest_dir.clone();
    let (file_path, part_path, file) = tokio::task::spawn_blocking(move || {
        std::fs::create_dir_all(&dest_dir)?;
        // Retry in case another download claims the same name concurrently.
        loop {
            let fp = filename::unique_path(&dest_dir, &name, PART_SUFFIX);
            let pp = filename::with_suffix(&fp, PART_SUFFIX);
            match fileio::open_part_file(&pp, total, true) {
                Ok(f) => return Ok((fp, pp, f)),
                Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
                Err(e) => return Err(e),
            }
        }
    })
    .await
    .map_err(|e| Error::Io(std::io::Error::other(e)))??;

    let end = total.unwrap_or(u64::MAX);
    let mut table = Table::new(vec![Segment::new(0, end, 0)], rangeable, opts.min_split_size);
    if opts.sequential {
        table.make_sequential();
    }
    if total == Some(0) {
        table.segs.clear();
    }
    let saved = SavedState {
        version: STATE_VERSION,
        url: req.url.clone(),
        final_url: final_url.to_string(),
        headers: req.headers.clone(),
        file_path,
        part_path,
        total,
        etag: etag.clone(),
        last_modified: last_modified.clone(),
        content_type,
        splittable: rangeable,
        checksum: req.checksum.clone(),
        digest,
        segments: table.persistable(),
    };
    let first = if table.segs.is_empty() { None } else { Some((0, resp)) };
    let ctx = Arc::new(Ctx {
        req: rq,
        url: req.url,
        final_url: Mutex::new(final_url.to_string()),
        if_range: if_range_value(etag.as_deref(), last_modified.as_deref()),
        total,
        rangeable,
        file: Arc::new(file),
        table: Mutex::new(table),
        opts: opts.clone(),
        stop: cancel.child_token(),
        fatal: Mutex::new(None),
        alive: AtomicUsize::new(0),
        retire: AtomicUsize::new(0),
        conn_cap: AtomicUsize::new(if rangeable { opts.max_connections.max(1) } else { 1 }),
        server_limit: AtomicUsize::new(0),
        retries: Default::default(),
        last_retry_error: Mutex::new(None),
    });
    Ok((ctx, saved, first))
}

/// Larger than any download page; a response this big is the file even if mislabeled.
const PAGE_MAX: u64 = 4 << 20;

/// Extensions a web page may legitimately be saved under.
const PAGE_EXTS: &[&str] = &["htm", "html", "xhtml", "shtml", "php", "asp", "aspx", "jsp", "cgi", "mht", "mhtml"];

/// A small HTML response, without `Content-Disposition`, where the expected name (the
/// requested one, else the link's) says a file: a download page, not the file.
pub(crate) fn is_page_not_file(
    content_type: Option<&str>,
    content_disposition: Option<&str>,
    total: Option<u64>,
    requested_name: Option<&str>,
    url: &str,
) -> bool {
    let html = content_type
        .and_then(|c| c.split(';').next())
        .map(|c| c.trim().to_ascii_lowercase())
        .is_some_and(|c| c == "text/html" || c == "application/xhtml+xml");
    if !html || content_disposition.is_some() || total.is_some_and(|t| t > PAGE_MAX) {
        return false;
    }
    let from_url = url::Url::parse(url).ok().and_then(|u| filename::from_url(&u));
    let Some(name) = requested_name.map(str::to_string).or(from_url) else { return false };
    match name.rsplit_once('.') {
        Some((stem, ext)) if !stem.is_empty() && !ext.is_empty() => {
            let ext = ext.to_ascii_lowercase();
            ext.chars().all(|c| c.is_ascii_alphanumeric()) && !PAGE_EXTS.contains(&ext.as_str())
        }
        _ => false,
    }
}

#[cfg(test)]
mod page_tests {
    use super::is_page_not_file as page;

    #[test]
    fn a_small_html_answer_for_a_rar_is_a_page() {
        let u = "https://host/abc";
        assert!(page(Some("text/html; charset=UTF-8"), None, Some(5000), Some("Set.part01.rar"), u));
        assert!(page(Some("text/html"), None, None, None, "https://host/files/setup.exe"));
    }

    #[test]
    fn real_pages_and_real_files_are_left_alone() {
        let u = "https://host/abc";
        // Asked for a page.
        assert!(!page(Some("text/html"), None, Some(5000), Some("index.html"), u));
        assert!(!page(Some("text/html"), None, None, None, "https://host/view.php"));
        // No name to go by.
        assert!(!page(Some("text/html"), None, Some(5000), None, "https://host/abc"));
        // The server names an attachment, or it's too big to be a page, or it isn't HTML.
        assert!(!page(Some("text/html"), Some("attachment; filename=x.rar"), Some(5000), Some("x.rar"), u));
        assert!(!page(Some("text/html"), None, Some(50 << 20), Some("x.rar"), u));
        assert!(!page(Some("application/octet-stream"), None, Some(5000), Some("x.rar"), u));
    }
}

/// Check that the server really honors ranges by asking for the last byte.
async fn verify_ranges(rq: &Requester, url: &str, len: u64) -> bool {
    let r = rq.send(url, &[(header::RANGE, format!("bytes={}-{}", len - 1, len - 1))]).await;
    match r {
        Ok(resp) if resp.status() == StatusCode::PARTIAL_CONTENT => header_str(resp.headers(), header::CONTENT_RANGE)
            .and_then(|v| parse_content_range(&v))
            .is_some_and(|cr| cr.first == len - 1 && cr.total == Some(len)),
        _ => false,
    }
}

/// Adaptive connection count.
///
/// Each count is measured over a clean window (skipping the warm-up after a change).
/// Grow while throughput improves by >10%; when it doesn't, fall back to the best count
/// seen (extra connections often *hurt*: per-IP caps, contention, server penalties) and
/// hold, re-testing upward now and then in case conditions changed.
struct Ramp {
    target: usize,
    last_change: Instant,
    window_start: Option<Instant>,
    window_bytes: u64,
    best_tp: f64,
    best_target: usize,
    hold_until: Option<Instant>,
    /// False during the initial fast ramp-up; true once a plateau has been found.
    settled: bool,
    /// Never fewer than this (clamped to the cap each time).
    floor: usize,
}

impl Ramp {
    /// Ignore the first second after a change (TCP/TLS warm-up)…
    const WARMUP: Duration = Duration::from_secs(1);
    /// …then measure for this long.
    const WINDOW: Duration = Duration::from_secs(3);
    const HOLD: Duration = Duration::from_secs(30);
    /// Initial ramp-up uses short windows so medium-sized files still benefit.
    const FAST_WARMUP: Duration = Duration::from_millis(500);
    const FAST_WINDOW: Duration = Duration::from_millis(1000);

    #[cfg(test)]
    fn new(target: usize, now: Instant) -> Self {
        Self::with_floor(target, 1, now)
    }

    fn with_floor(target: usize, floor: usize, now: Instant) -> Self {
        let target = target.max(floor);
        Self {
            floor: floor.max(1),
            target,
            last_change: now,
            window_start: None,
            window_bytes: 0,
            best_tp: 0.0,
            best_target: target,
            hold_until: None,
            settled: false,
        }
    }

    fn change(&mut self, target: usize, now: Instant) {
        self.target = target.max(self.floor).max(1);
        self.last_change = now;
        self.window_start = None;
        self.window_bytes = 0;
    }

    /// Feed bytes received since the previous call; returns the (possibly new) target.
    fn update(&mut self, now: Instant, bytes: u64, cap: usize) -> usize {
        let cap = cap.max(1);
        // The floor gives way to a lower cap (the server's, a site's or the user's).
        self.floor = self.floor.min(cap);
        if self.target > cap {
            self.target = cap;
            self.best_target = self.best_target.min(cap);
        }
        let (warmup, window) =
            if self.settled { (Self::WARMUP, Self::WINDOW) } else { (Self::FAST_WARMUP, Self::FAST_WINDOW) };
        if now.duration_since(self.last_change) < warmup {
            return self.target;
        }
        let start = *self.window_start.get_or_insert(now);
        self.window_bytes += bytes;
        let span = now.duration_since(start);
        if span < window {
            return self.target;
        }
        let tp = self.window_bytes as f64 / span.as_secs_f64();
        self.window_start = Some(now);
        self.window_bytes = 0;

        if let Some(until) = self.hold_until {
            if now < until {
                // Steady state: track the level so a later re-test has a fair baseline.
                if self.target == self.best_target {
                    self.best_tp = self.best_tp * 0.5 + tp * 0.5;
                }
                return self.target;
            }
            self.hold_until = None;
            if self.target < cap {
                let t = (self.target + 2).min(cap);
                self.change(t, now);
            } else {
                self.hold_until = Some(now + Self::HOLD);
            }
            return self.target;
        }

        if tp > self.best_tp * 1.10 {
            self.best_tp = tp;
            self.best_target = self.target;
            if self.target < cap {
                let t = (self.target + (self.target / 2).max(2)).min(cap);
                self.change(t, now);
            } else {
                self.settled = true;
                self.hold_until = Some(now + Self::HOLD);
            }
        } else {
            // No real gain from the last increase: go back to the best count seen.
            self.settled = true;
            if self.target != self.best_target {
                let t = self.best_target;
                self.change(t, now);
            }
            self.hold_until = Some(now + Self::HOLD);
        }
        self.target
    }
}

#[cfg(test)]
mod ramp_tests {
    use super::*;

    /// Simulate a server/line where throughput saturates at `knee` connections and
    /// degrades beyond it (what a Cloudflare-fronted proxy did in the field).
    /// Returns (settled best count, max count tried, share of time within `ok`).
    fn run(knee: usize, per_conn: f64, secs: u64, ok: std::ops::RangeInclusive<usize>) -> (usize, usize, f64) {
        let tp = |n: usize| -> f64 {
            if n <= knee { n as f64 * per_conn } else { knee as f64 * per_conn * (1.0 - (n - knee) as f64 * 0.05).max(0.3) }
        };
        let t0 = Instant::now();
        let mut r = Ramp::new(4, t0);
        let (mut max_seen, mut in_range, mut steps) = (0, 0u64, 0u64);
        for step in 1..=(secs * 4) {
            let now = t0 + Duration::from_millis(step * 250);
            let bytes = (tp(r.target) * 0.25) as u64;
            r.update(now, bytes, 16);
            max_seen = max_seen.max(r.target);
            if step > 80 {
                steps += 1;
                if ok.contains(&r.target) {
                    in_range += 1;
                }
            }
        }
        (r.best_target, max_seen, in_range as f64 / steps as f64)
    }

    #[test]
    fn settles_near_the_knee_instead_of_maxing_out() {
        let (best, _, share) = run(8, 300_000.0, 180, 6..=10);
        assert!((6..=10).contains(&best), "settled at {best}");
        assert!(share > 0.8, "only {share:.2} of the time near the knee");
    }

    #[test]
    fn single_connection_server_stays_small() {
        let (best, max_seen, share) = run(1, 1_000_000.0, 180, 1..=4);
        assert!(best <= 4, "settled at {best}");
        assert!(max_seen <= 6, "overshot to {max_seen}");
        assert!(share > 0.8, "{share:.2}");
    }

    #[test]
    fn never_fewer_than_the_floor_unless_capped() {
        // A server where more connections don't help: the ramp still keeps 10.
        let t0 = Instant::now();
        let mut r = Ramp::with_floor(MIN_CONNECTIONS, MIN_CONNECTIONS, t0);
        for step in 1..=720u64 {
            let now = t0 + Duration::from_millis(step * 250);
            r.update(now, 250_000, 16);
            assert!(r.target >= 10, "fell to {} at step {step}", r.target);
        }
        // The server (or a site profile) allows only 3: the floor gives way.
        r.update(t0 + Duration::from_secs(200), 250_000, 3);
        assert_eq!(r.target, 3);
        // Then it lifts its cap: grows again from the cap, never below it.
        for step in 1..=40u64 {
            r.update(t0 + Duration::from_secs(200) + Duration::from_millis(step * 250), 250_000, 16);
            assert!(r.target >= 3);
        }
    }

    #[test]
    fn per_connection_throttle_scales_to_the_cap() {
        let (best, _, share) = run(64, 100_000.0, 180, 16..=16);
        assert_eq!(best, 16);
        assert!(share > 0.9, "{share:.2}");
    }
}

async fn coordinate(
    ctx: &Arc<Ctx>,
    saved: &mut SavedState,
    first: Option<(usize, reqwest::Response)>,
    mut first_permit: Option<tokio::sync::OwnedSemaphorePermit>,
    progress: &watch::Sender<Progress>,
    p: &mut Progress,
) -> Result<()> {
    let mut workers = JoinSet::new();
    let mut next_id: u32 = 0;
    type Permit = Option<tokio::sync::OwnedSemaphorePermit>;
    let spawn = |workers: &mut JoinSet<()>, id: u32, first: Option<(Assignment, reqwest::Response)>, permit: Permit| {
        let c = ctx.clone();
        c.alive.fetch_add(1, Ordering::SeqCst);
        workers.spawn(async move {
            let _permit = permit; // released when this connection's worker exits
            worker(c.clone(), id, first).await;
            c.alive.fetch_sub(1, Ordering::SeqCst);
        });
    };
    // A permit for a new connection: reuse the pre-acquired one, else try (never block).
    let take_permit = |first_permit: &mut Permit| -> Option<Permit> {
        match &ctx.opts.host_permits {
            None => Some(None),
            Some(sem) => first_permit.take().or_else(|| sem.clone().try_acquire_owned().ok()).map(Some),
        }
    };

    if let Some((idx, resp)) = first {
        let asg = ctx.table.lock().claim(idx, next_id, &ctx.stop);
        let permit = take_permit(&mut first_permit).flatten();
        spawn(&mut workers, next_id, Some((asg, resp)), permit);
        next_id += 1;
    }

    let cap0 = ctx.conn_cap.load(Ordering::Relaxed);
    let floor = ctx.opts.min_connections.clamp(1, cap0);
    let mut ramp = Ramp::with_floor(ctx.opts.initial_connections.clamp(1, cap0), floor, Instant::now());
    let start_downloaded = ctx.table.lock().total_received();
    let mut speed = 0.0f64;
    let mut last_tick = Instant::now();
    let mut last_save = Instant::now();
    let mut interval = tokio::time::interval(Duration::from_millis(250));
    interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);

    loop {
        tokio::select! {
            Some(_) = workers.join_next(), if !workers.is_empty() => {}
            _ = interval.tick() => {}
        }
        let now = Instant::now();
        let stopping = ctx.stop.is_cancelled();

        // Spawn workers up to the ramp target while there is work to hand out.
        if !stopping {
            let cap = ctx.conn_cap.load(Ordering::Relaxed).max(1);
            let alive = ctx.alive.load(Ordering::SeqCst);
            let want = ramp.target.min(cap);
            let has_work = ctx.table.lock().has_work_for_new_worker();
            if alive < want && has_work {
                // At most two new connections per tick to avoid a thundering herd.
                for _ in 0..(want - alive).min(2) {
                    // Server-wide cap reached: wait for another download to free a slot.
                    let Some(permit) = take_permit(&mut first_permit) else { break };
                    spawn(&mut workers, next_id, None, permit);
                    next_id += 1;
                }
            }
        }

        if workers.is_empty() {
            let done = ctx.table.lock().is_complete();
            if done || stopping || ctx.fatal.lock().is_some() {
                break;
            }
            if !ctx.table.lock().has_work_for_new_worker() {
                break;
            }
            continue;
        }

        let dt = now.duration_since(last_tick).as_secs_f64();
        if dt >= 0.2 {
            last_tick = now;
            let (delta, active, views, received, evicted) = {
                let mut t = ctx.table.lock();
                let delta = t.tick(dt, now);
                let evicted = t.evict_slow(now, ctx.opts.stall_timeout.as_secs_f64());
                let (contiguous, tail_from, views) = t.summary();
                p.contiguous = contiguous;
                p.tail_from = Some(tail_from);
                (delta, t.active_count(), views, t.total_received(), evicted)
            };
            if evicted > 0 {
                tracing::debug!(evicted, "evicted slow connections");
            }
            let inst = delta as f64 / dt;
            speed = if speed == 0.0 { inst } else { speed * 0.75 + inst * 0.25 };
            let target = ramp.update(now, delta, ctx.conn_cap.load(Ordering::Relaxed).max(1));
            // Shed connections beyond the target: the slowest ones finish their current
            // chunk and exit (their remaining ranges go back to the pool).
            let alive = ctx.alive.load(Ordering::SeqCst);
            if alive > target && ctx.retire.load(Ordering::SeqCst) == 0 {
                let excess = alive - target;
                ctx.retire.store(excess, Ordering::SeqCst);
                let n = ctx.table.lock().evict_slowest(excess);
                tracing::debug!(alive, target, evicted = n, "retiring surplus connections");
            }

            p.downloaded = received;
            p.speed = speed;
            p.connections = active;
            p.segments = views;
            p.server_limit = Some(ctx.server_limit.load(Ordering::Relaxed)).filter(|&n| n > 0);
            p.retries = ctx.retries.load(Ordering::Relaxed);
            p.last_retry_error = ctx.last_retry_error.lock().clone();
            p.eta_secs = ctx
                .total
                .filter(|_| speed > 1.0)
                .map(|t| t.saturating_sub(received) as f64 / speed);
            progress.send_replace(p.clone());

            if now.duration_since(last_save) >= ctx.opts.save_interval
                && received > start_downloaded
            {
                last_save = now;
                if let Err(e) = save_state(ctx, saved).await {
                    tracing::warn!(error = %e, "failed to save resume state");
                }
            }
        }
    }
    Ok(())
}

/// Snapshot -> fsync data -> atomically replace the state file.
async fn save_state(ctx: &Arc<Ctx>, saved: &mut SavedState) -> Result<()> {
    saved.segments = ctx.table.lock().persistable();
    saved.final_url = ctx.final_url.lock().clone();
    let snapshot = saved.clone();
    let file = ctx.file.clone();
    tokio::task::spawn_blocking(move || -> Result<()> {
        file.sync_data()?;
        snapshot.save()
    })
    .await
    .map_err(|e| Error::Io(std::io::Error::other(e)))?
}

async fn worker(ctx: Arc<Ctx>, id: u32, mut first: Option<(Assignment, reqwest::Response)>) {
    let mut failures = 0u32;
    loop {
        if ctx.stop.is_cancelled() {
            return;
        }
        let (asg, resp) = match first.take() {
            Some((a, r)) => (a, Some(r)),
            None => match ctx.table.lock().assign(id, &ctx.stop) {
                Some(a) => (a, None),
                None => {
                    tracing::debug!(worker = id, "no work left; worker exiting");
                    return;
                }
            },
        };
        let idx = asg.index;
        tracing::trace!(worker = id, seg = idx, from = asg.from, to = asg.to, "assigned");
        let r = transfer(&ctx, &asg, resp).await;
        if let Err(e) = &r {
            tracing::debug!(worker = id, seg = idx, error = %e, "segment transfer ended with error");
        }
        let advanced = {
            let mut t = ctx.table.lock();
            let advanced = t.segs[idx].written > asg.from;
            t.release(idx, id);
            advanced
        };
        if advanced {
            // Errors only count (and back off) while they come one after another.
            failures = 0;
        }
        if !ctx.stop.is_cancelled()
            && matches!(r, Ok(()) | Err(Error::Cancelled))
            && ctx.retire.fetch_update(Ordering::SeqCst, Ordering::SeqCst, |n| n.checked_sub(1)).is_ok()
        {
            tracing::debug!(worker = id, "retired (connection count reduced)");
            return;
        }
        match r {
            Ok(()) => failures = 0,
            Err(Error::Cancelled) => {
                if ctx.stop.is_cancelled() {
                    return;
                }
                // Evicted as slow/stalled: loop and continue on a fresh connection.
            }
            Err(e) if e.is_transient() && failures < ctx.opts.max_retries => {
                failures += 1;
                ctx.note_retry(&e);
                // A server that limits connections answers extra ones with 429/503.
                if matches!(e, Error::HttpStatus(429 | 503)) {
                    let alive = ctx.alive.load(Ordering::SeqCst);
                    if alive > 1 {
                        let cap = ctx.conn_cap.load(Ordering::Relaxed);
                        ctx.conn_cap.store(cap.min(alive - 1).max(1), Ordering::Relaxed);
                        ctx.server_limit.store(cap.min(alive - 1).max(1), Ordering::Relaxed);
                        tracing::debug!(cap = alive - 1, "server limits connections");
                        return;
                    }
                }
                let backoff = Duration::from_millis(250 * 2u64.pow((failures - 1).min(7)));
                tracing::debug!(worker = id, error = %e, ?backoff, "retrying");
                tokio::select! {
                    _ = tokio::time::sleep(backoff) => {}
                    _ = ctx.stop.cancelled() => return,
                }
            }
            Err(e) => {
                // Out of retries: only fatal if nobody else is still making progress.
                let alive = ctx.alive.load(Ordering::SeqCst);
                if e.is_transient() && alive > 1 {
                    ctx.note_retry(&e);
                    let cap = ctx.conn_cap.load(Ordering::Relaxed);
                    ctx.conn_cap.store(cap.saturating_sub(1).max(1), Ordering::Relaxed);
                    return;
                }
                if matches!(&e, Error::Protocol(m) if m.contains("ignored the range")) && alive > 1 {
                    // Some mirrors behind the same host don't support ranges; keep the others.
                    return;
                }
                ctx.set_fatal(e);
                return;
            }
        }
    }
}

/// Stream one assignment into the file.
async fn transfer(ctx: &Arc<Ctx>, asg: &Assignment, resp: Option<reqwest::Response>) -> Result<()> {
    let mut off = asg.from;
    if !ctx.rangeable && off != 0 {
        // No range support: any retry restarts from the beginning.
        let mut t = ctx.table.lock();
        let s = &mut t.segs[asg.index];
        s.written = s.start;
        s.received = s.start;
        off = s.start;
    }
    let resp = match resp {
        Some(r) => r,
        None => {
            tokio::select! {
                biased;
                _ = asg.evict.cancelled() => return Err(Error::Cancelled),
                r = ctx.request_range(off, asg.to) => r?,
            }
        }
    };
    let mut stream = resp.bytes_stream();
    let mut buf: Vec<u8> = Vec::with_capacity(ctx.opts.flush_size);

    let res: Result<()> = async {
        loop {
            let item = tokio::select! {
                biased;
                _ = asg.evict.cancelled() => return Err(Error::Cancelled),
                item = stream.next() => item,
            };
            let chunk = match item {
                None => {
                    let mut t = ctx.table.lock();
                    let s = &mut t.segs[asg.index];
                    if s.end == u64::MAX {
                        s.end = s.received; // unknown length: EOF marks the end
                        return Ok(());
                    }
                    if s.received >= s.end {
                        return Ok(());
                    }
                    return Err(Error::Protocol("connection closed before the range was complete".into()));
                }
                Some(Err(e)) => return Err(e.into()),
                Some(Ok(c)) => c,
            };
            crate::segment::throttle(&ctx.table, asg.index, &ctx.opts.limiters, chunk.len()).await;
            let (take, done) = {
                let mut t = ctx.table.lock();
                let s = &mut t.segs[asg.index];
                let take = (s.end - s.received).min(chunk.len() as u64) as usize;
                s.received += take as u64;
                (take, s.received >= s.end)
            };
            buf.extend_from_slice(&chunk[..take]);
            if buf.len() >= ctx.opts.flush_size || done {
                flush(ctx, asg.index, &mut buf, &mut off).await?;
            }
            if done {
                return Ok(());
            }
        }
    }
    .await;

    // Whatever we buffered is valid data; keep it even when stopping.
    let fl = flush(ctx, asg.index, &mut buf, &mut off).await;
    match (res, fl) {
        (Ok(()), Err(e)) => Err(e),
        (r, _) => r,
    }
}

async fn flush(ctx: &Arc<Ctx>, idx: usize, buf: &mut Vec<u8>, off: &mut u64) -> Result<()> {
    if buf.is_empty() {
        return Ok(());
    }
    let data = std::mem::take(buf);
    let n = data.len() as u64;
    let file = ctx.file.clone();
    let at = *off;
    let (r, data) = tokio::task::spawn_blocking(move || (fileio::write_all_at(&file, &data, at), data))
        .await
        .map_err(|e| Error::Io(std::io::Error::other(e)))?;
    // Reuse the buffer (and its allocation) for the next flush.
    *buf = data;
    buf.clear();
    r?;
    *off += n;
    ctx.table.lock().segs[idx].written += n;
    Ok(())
}
