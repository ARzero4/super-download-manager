//! End-to-end engine tests against the misbehaving server zoo.

use sdm_engine::{
    DownloadOptions, DownloadRequest, Error, Job, Outcome, Phase, Progress, SavedState, build_client,
    ClientConfig,
};
use sdm_testserver::{Server, expected};
use std::path::{Path, PathBuf};
use std::sync::atomic::Ordering;
use std::time::{Duration, Instant};
use tokio::sync::watch;
use tokio_util::sync::CancellationToken;

const MB: u64 = 1024 * 1024;

fn opts() -> DownloadOptions {
    DownloadOptions { stall_timeout: Duration::from_secs(2), ..Default::default() }
}

async fn fetch(
    job: Job,
    opts: DownloadOptions,
    cancel: CancellationToken,
) -> (sdm_engine::Result<Outcome>, watch::Receiver<Progress>) {
    let client = build_client(&ClientConfig::default()).unwrap();
    let (tx, rx) = watch::channel(Progress::new(""));
    let r = tokio::time::timeout(
        Duration::from_secs(60),
        sdm_engine::run(client, job, opts, tx, cancel),
    )
    .await
    .expect("download timed out");
    (r, rx)
}

fn new_job(url: String, dir: &Path) -> Job {
    Job::New(DownloadRequest::new(url, dir))
}

fn assert_content(path: &Path, seed: u64, size: u64) {
    let got = std::fs::read(path).unwrap();
    assert_eq!(got.len() as u64, size, "size mismatch");
    let want = expected(seed, size);
    if got != want {
        let first = got.iter().zip(&want).position(|(a, b)| a != b).unwrap();
        panic!("content mismatch at byte {first}");
    }
}

fn completed(r: sdm_engine::Result<Outcome>) -> PathBuf {
    match r.expect("download failed") {
        Outcome::Completed { path, .. } => path,
        o => panic!("unexpected outcome {o:?}"),
    }
}

fn no_leftovers(dir: &Path) {
    for e in std::fs::read_dir(dir).unwrap() {
        let n = e.unwrap().file_name().to_string_lossy().into_owned();
        assert!(!n.ends_with(".sdmpart") && !n.ends_with(".sdmstate"), "leftover {n}");
    }
}

#[tokio::test]
async fn small_file_single_request() {
    let s = Server::start().await;
    let dir = tempfile::tempdir().unwrap();
    let (r, _) = fetch(new_job(s.url("/f/100000"), dir.path()), opts(), CancellationToken::new()).await;
    let p = completed(r);
    assert_eq!(p.file_name().unwrap(), "100000");
    assert_content(&p, s.seed(), 100_000);
    no_leftovers(dir.path());
}

#[tokio::test]
async fn empty_file() {
    let s = Server::start().await;
    let dir = tempfile::tempdir().unwrap();
    let (r, _) = fetch(new_job(s.url("/f/0?cd=empty.bin"), dir.path()), opts(), CancellationToken::new()).await;
    let p = completed(r);
    assert_eq!(std::fs::metadata(&p).unwrap().len(), 0);
}

#[tokio::test]
async fn multi_connection_is_correct() {
    let s = Server::start().await;
    let dir = tempfile::tempdir().unwrap();
    let size = 24 * MB + 12345;
    let (r, _) = fetch(
        new_job(s.url(&format!("/f/{size}?throttle={}", 4 * MB)), dir.path()),
        opts(),
        CancellationToken::new(),
    )
    .await;
    let p = completed(r);
    assert_content(&p, s.seed(), size);
    assert!(s.max_active() >= 4, "expected parallel connections, saw {}", s.max_active());
    no_leftovers(dir.path());
}

#[tokio::test]
async fn adaptive_ramp_beats_per_connection_throttle() {
    let s = Server::start().await;
    let dir = tempfile::tempdir().unwrap();
    // 1 MB/s per connection: one connection would need 16 s.
    let size = 16 * MB;
    let t = Instant::now();
    let (r, _) = fetch(
        new_job(s.url(&format!("/f/{size}?throttle={MB}")), dir.path()),
        opts(),
        CancellationToken::new(),
    )
    .await;
    let elapsed = t.elapsed();
    let p = completed(r);
    assert_content(&p, s.seed(), size);
    assert!(s.max_active() > 4, "ramp should grow past the initial 4, saw {}", s.max_active());
    assert!(elapsed < Duration::from_secs(6), "too slow: {elapsed:?}");
}

#[tokio::test]
async fn no_range_support_single_connection() {
    let s = Server::start().await;
    let dir = tempfile::tempdir().unwrap();
    let size = 5 * MB;
    let (r, rx) = fetch(new_job(s.url(&format!("/f/{size}?norange=1")), dir.path()), opts(), CancellationToken::new()).await;
    let p = completed(r);
    assert_content(&p, s.seed(), size);
    assert_eq!(s.max_active(), 1);
    assert!(!rx.borrow().resumable);
}

#[tokio::test]
async fn unknown_length_stream() {
    let s = Server::start().await;
    let dir = tempfile::tempdir().unwrap();
    let size = 3 * MB + 7;
    let (r, _) = fetch(new_job(s.url(&format!("/f/{size}?norange=1&nolength=1")), dir.path()), opts(), CancellationToken::new()).await;
    let p = completed(r);
    assert_content(&p, s.seed(), size);
}

#[tokio::test]
async fn lying_accept_ranges_is_detected() {
    let s = Server::start().await;
    let dir = tempfile::tempdir().unwrap();
    let size = 8 * MB;
    let (r, _) = fetch(new_job(s.url(&format!("/f/{size}?lie=1&noetag=1")), dir.path()), opts(), CancellationToken::new()).await;
    let p = completed(r);
    assert_content(&p, s.seed(), size);
}

#[tokio::test]
async fn pause_and_resume() {
    let s = Server::start().await;
    let dir = tempfile::tempdir().unwrap();
    let size = 20 * MB;
    let url = s.url(&format!("/f/{size}?throttle={}", 2 * MB));
    let cancel = CancellationToken::new();
    let c2 = cancel.clone();
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(1500)).await;
        c2.cancel();
    });
    let (r, rx) = fetch(new_job(url, dir.path()), opts(), cancel).await;
    let state = match r.unwrap() {
        Outcome::Paused { state } => state,
        o => panic!("expected pause, got {o:?}"),
    };
    assert_eq!(rx.borrow().phase, Phase::Paused);
    let done = state.downloaded();
    assert!(done > 0 && done < size, "downloaded {done}");
    assert!(state.state_path().exists() && state.part_path.exists());

    // Resume from the file on disk, exactly as after an app restart.
    let loaded = SavedState::load(&state.state_path()).unwrap();
    assert_eq!(loaded.downloaded(), done);
    let (r, _) = fetch(Job::Resume(loaded), opts(), CancellationToken::new()).await;
    let p = completed(r);
    assert_content(&p, s.seed(), size);
    no_leftovers(dir.path());
}

#[tokio::test]
async fn changed_file_is_never_spliced() {
    let s = Server::start().await;
    let dir = tempfile::tempdir().unwrap();
    let size = 16 * MB;
    let cancel = CancellationToken::new();
    let c2 = cancel.clone();
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(800)).await;
        c2.cancel();
    });
    let (r, _) = fetch(new_job(s.url(&format!("/f/{size}?throttle={}", 2 * MB)), dir.path()), opts(), cancel).await;
    let Outcome::Paused { state } = r.unwrap() else { panic!("expected pause") };
    s.change_file();
    let (r, rx) = fetch(Job::Resume(state), opts(), CancellationToken::new()).await;
    assert!(matches!(r, Err(Error::FileChanged)), "got {r:?}");
    assert_eq!(rx.borrow().phase, Phase::Failed);
}

#[tokio::test]
async fn dropped_connections_are_retried() {
    let s = Server::start().await;
    s.state.drops_left.store(4, Ordering::SeqCst);
    let dir = tempfile::tempdir().unwrap();
    let size = 12 * MB;
    let (r, _) = fetch(
        new_job(s.url(&format!("/f/{size}?dropafter=300000&throttle={}", 8 * MB)), dir.path()),
        opts(),
        CancellationToken::new(),
    )
    .await;
    let p = completed(r);
    assert_content(&p, s.seed(), size);
}

#[tokio::test]
async fn stalled_connection_is_evicted() {
    let s = Server::start().await;
    s.state.stalls_left.store(1, Ordering::SeqCst);
    let dir = tempfile::tempdir().unwrap();
    let size = 12 * MB;
    let t = Instant::now();
    let (r, _) = fetch(
        new_job(s.url(&format!("/f/{size}?stall=1&throttle={}", 4 * MB)), dir.path()),
        opts(),
        CancellationToken::new(),
    )
    .await;
    let p = completed(r);
    assert_content(&p, s.seed(), size);
    assert!(t.elapsed() < Duration::from_secs(15), "{:?}", t.elapsed());
}

#[tokio::test]
async fn connection_cap_is_respected() {
    let s = Server::start().await;
    let dir = tempfile::tempdir().unwrap();
    let size = 10 * MB;
    let (r, _) = fetch(
        new_job(s.url(&format!("/f/{size}?maxconn=2&throttle={}", 4 * MB)), dir.path()),
        opts(),
        CancellationToken::new(),
    )
    .await;
    let p = completed(r);
    assert_content(&p, s.seed(), size);
}

#[tokio::test]
async fn redirect_and_content_disposition() {
    let s = Server::start().await;
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("report.pdf"), b"existing").unwrap();
    let (r, _) = fetch(new_job(s.url("/r/300000?cd=report.pdf"), dir.path()), opts(), CancellationToken::new()).await;
    let p = completed(r);
    assert_eq!(p.file_name().unwrap(), "report (1).pdf");
    assert_content(&p, s.seed(), 300_000);
}

#[tokio::test]
async fn speed_limit_is_enforced() {
    let s = Server::start().await;
    let dir = tempfile::tempdir().unwrap();
    let size = 3 * MB;
    let mut o = opts();
    o.limiters.push(std::sync::Arc::new(sdm_engine::Limiter::new(MB)));
    let t = Instant::now();
    let (r, _) = fetch(new_job(s.url(&format!("/f/{size}")), dir.path()), o, CancellationToken::new()).await;
    let elapsed = t.elapsed().as_secs_f64();
    completed(r);
    assert!(elapsed > 2.3 && elapsed < 4.5, "elapsed {elapsed}");
}

#[tokio::test]
async fn http_errors_fail_cleanly() {
    let s = Server::start().await;
    let dir = tempfile::tempdir().unwrap();
    let (r, rx) = fetch(new_job(s.url("/nope"), dir.path()), opts(), CancellationToken::new()).await;
    assert!(matches!(r, Err(Error::LinkExpired(404))), "got {r:?}");
    assert_eq!(rx.borrow().phase, Phase::Failed);
    no_leftovers(dir.path());
}

#[test]
fn run_future_is_send() {
    fn assert_send<T: Send>(_: &T) {}
    let client = build_client(&ClientConfig::default()).unwrap();
    let (tx, _rx) = watch::channel(Progress::new(""));
    let f = sdm_engine::run(
        client,
        Job::New(DownloadRequest::new("http://127.0.0.1:9/", ".")),
        opts(),
        tx,
        CancellationToken::new(),
    );
    assert_send(&f);
}

#[tokio::test]
async fn server_digest_verified() {
    let s = Server::start().await;
    let dir = tempfile::tempdir().unwrap();
    let size = 6 * MB + 3;
    let (r, rx) = fetch(new_job(s.url(&format!("/f/{size}?digest=good&cd=ok.bin")), dir.path()), opts(), CancellationToken::new()).await;
    assert_content(&completed(r), s.seed(), size);
    assert_eq!(rx.borrow().phase, Phase::Completed);
}

#[tokio::test]
async fn wrong_server_digest_fails_and_cleans_up() {
    let s = Server::start().await;
    let dir = tempfile::tempdir().unwrap();
    let (r, _) = fetch(new_job(s.url(&format!("/f/{}?digest=bad&cd=bad.bin", 2 * MB)), dir.path()), opts(), CancellationToken::new()).await;
    assert!(matches!(r, Err(Error::ChecksumMismatch(_))), "got {r:?}");
    no_leftovers(dir.path());
    assert!(!dir.path().join("bad.bin").exists());
}

#[tokio::test]
async fn user_checksum_checked() {
    let s = Server::start().await;
    let dir = tempfile::tempdir().unwrap();
    let size = 1_000_000u64;
    let hex = {
        use sha2::Digest;
        hex::encode(sha2::Sha256::digest(expected(s.seed(), size)))
    };
    let mut req = DownloadRequest::new(s.url(&format!("/f/{size}?cd=u1.bin")), dir.path());
    req.checksum = Some(format!("sha256:{hex}"));
    let (r, _) = fetch(Job::New(req), opts(), CancellationToken::new()).await;
    completed(r);
    let mut req = DownloadRequest::new(s.url(&format!("/f/{size}?cd=u2.bin")), dir.path());
    req.checksum = Some("md5:00000000000000000000000000000000".into());
    let (r, _) = fetch(Job::New(req), opts(), CancellationToken::new()).await;
    assert!(matches!(r, Err(Error::ChecksumMismatch(_))), "got {r:?}");
}

#[tokio::test]
async fn host_permits_cap_connections_across_downloads() {
    let s = Server::start().await;
    let dir = tempfile::tempdir().unwrap();
    let sem = std::sync::Arc::new(tokio::sync::Semaphore::new(3));
    let mk = |name: &str| {
        let mut o = opts();
        o.host_permits = Some(sem.clone());
        (Job::New(DownloadRequest::new(s.url(&format!("/f/{}?cd={name}&throttle={}", 8 * MB, 2 * MB)), dir.path())), o)
    };
    let (j1, o1) = mk("a.bin");
    let (j2, o2) = mk("b.bin");
    let (r1, r2) = tokio::join!(fetch(j1, o1, CancellationToken::new()), fetch(j2, o2, CancellationToken::new()));
    assert_content(&completed(r1.0), s.seed(), 8 * MB);
    assert_content(&completed(r2.0), s.seed(), 8 * MB);
    assert!(s.max_active() <= 3, "server saw {} concurrent connections", s.max_active());
    assert_eq!(sem.available_permits(), 3, "permits leaked");
}

#[tokio::test]
async fn probe_reports_name_size_and_resumability() {
    let s = Server::start().await;
    let client = build_client(&ClientConfig::default()).unwrap();
    let p = sdm_engine::probe(&client, &s.url("/r/123456?cd=report.pdf"), &[]).await.unwrap();
    assert_eq!(p.file_name, "report.pdf");
    assert_eq!(p.total, Some(123456));
    assert!(p.resumable);
    assert!(p.final_url.contains("/f/123456"));
    let p = sdm_engine::probe(&client, &s.url("/f/5000?norange=1"), &[]).await.unwrap();
    assert_eq!(p.total, Some(5000));
    assert!(!p.resumable);
    assert!(matches!(sdm_engine::probe(&client, &s.url("/missing"), &[]).await, Err(Error::LinkExpired(404))));
}

fn tiny_disk(_: &Path) -> Option<u64> {
    Some(10 * MB)
}

#[tokio::test]
async fn refuses_to_start_without_disk_space() {
    let s = Server::start().await;
    let dir = tempfile::tempdir().unwrap();
    let o = DownloadOptions { free_space: tiny_disk, disk_margin: MB, ..opts() };
    let (r, _) = fetch(new_job(s.url("/f/20000000"), dir.path()), o, CancellationToken::new()).await;
    let e = r.expect_err("must refuse");
    assert!(e.is_disk_full(), "{e}");
    assert!(matches!(e, Error::DiskFull { free, .. } if free == 10 * MB));
    // Nothing was created.
    assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 0);
}

#[tokio::test]
async fn starts_when_space_suffices_and_resume_rechecks() {
    let s = Server::start().await;
    let dir = tempfile::tempdir().unwrap();
    // Fits: 5 MB file + 1 MB margin < 10 MB.
    let o = DownloadOptions { free_space: tiny_disk, disk_margin: MB, ..opts() };
    let (r, _) = fetch(new_job(s.url("/f/5000000"), dir.path()), o, CancellationToken::new()).await;
    assert_content(&completed(r), s.seed(), 5_000_000);

    // Resume needs only the remaining bytes: pause a 30 MB throttled download early,
    // then a check against 10 MB free fails (≈30 MB left), proving resume re-checks.
    let cancel = CancellationToken::new();
    let c2 = cancel.clone();
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(600)).await;
        c2.cancel();
    });
    let (r, _) = fetch(new_job(s.url("/f/30000000?throttle=2000000"), dir.path()), opts(), cancel).await;
    let state = match r.expect("pause") {
        Outcome::Paused { state } => state,
        o => panic!("unexpected {o:?}"),
    };
    let o = DownloadOptions { free_space: tiny_disk, disk_margin: MB, ..opts() };
    let (r, _) = fetch(Job::Resume(state), o, CancellationToken::new()).await;
    assert!(r.expect_err("resume must refuse").is_disk_full());
}

#[test]
fn os_disk_full_errors_are_recognized() {
    let e = Error::Io(std::io::Error::from(std::io::ErrorKind::StorageFull));
    assert!(e.is_disk_full());
    #[cfg(windows)]
    assert!(Error::Io(std::io::Error::from_raw_os_error(112)).is_disk_full());
    assert!(!Error::Io(std::io::Error::from(std::io::ErrorKind::NotFound)).is_disk_full());
    assert_eq!(
        Error::DiskFull { need: 3 * 1024 * MB, free: 512 * MB }.to_string(),
        "not enough disk space: 3.0 GB needed, 512.0 MB free"
    );
}

fn signed_in(user: &str, pass: &str) -> DownloadOptions {
    DownloadOptions {
        credentials: Some(sdm_engine::Credentials { user: user.into(), password: pass.into() }),
        min_split_size: 256 * 1024,
        ..opts()
    }
}

/// Basic and Digest sign-in, on every segment of a multi-connection download.
#[tokio::test]
async fn sign_in_basic_and_digest() {
    let s = Server::start().await;
    for route in ["/auth/basic", "/auth/digest"] {
        let dir = tempfile::tempdir().unwrap();
        let url = s.url(&format!("{route}/{}", 4 * MB));
        s.reset_stats();
        let (r, _) = fetch(new_job(url, dir.path()), signed_in(sdm_testserver::AUTH_USER, sdm_testserver::AUTH_PASS), CancellationToken::new()).await;
        assert_content(&completed(r), s.seed(), 4 * MB);
        assert!(s.max_active() > 1, "{route}: several connections, each signed in");
        no_leftovers(dir.path());
    }
}

/// No credentials or wrong ones: say so (not "link expired"), and the probe signs in too.
#[tokio::test]
async fn sign_in_needed_or_refused() {
    let s = Server::start().await;
    let dir = tempfile::tempdir().unwrap();
    let url = s.url("/auth/digest/1000");
    let (r, _) = fetch(new_job(url.clone(), dir.path()), opts(), CancellationToken::new()).await;
    assert!(matches!(r, Err(Error::AuthRequired { wrong: false, realm: Some(ref x) }) if x == "Test files"), "{r:?}");
    assert!(!r.as_ref().unwrap_err().needs_new_link());
    let (r, _) = fetch(new_job(url.clone(), dir.path()), signed_in("sdm", "nope"), CancellationToken::new()).await;
    assert!(matches!(r, Err(Error::AuthRequired { wrong: true, .. })), "{r:?}");
    let client = build_client(&ClientConfig::default()).unwrap();
    let creds = sdm_engine::Credentials { user: sdm_testserver::AUTH_USER.into(), password: sdm_testserver::AUTH_PASS.into() };
    assert_eq!(sdm_engine::probe_with(&client, &url, &[], Some(creds)).await.unwrap().total, Some(1000));
    assert!(matches!(sdm_engine::probe(&client, &url, &[]).await, Err(Error::AuthRequired { .. })));
}

/// A download started by a form: the form is sent with every request (and ranges work).
#[tokio::test]
async fn post_download_sends_the_form() {
    let s = Server::start().await;
    let dir = tempfile::tempdir().unwrap();
    let url = s.url(&format!("/post/{}", 3 * MB));
    let o = DownloadOptions {
        request_body: Some(sdm_engine::RequestBody { method: "POST".into(), body: sdm_testserver::POST_BODY.as_bytes().to_vec() }),
        min_split_size: 256 * 1024,
        ..opts()
    };
    let (r, _) = fetch(new_job(url.clone(), dir.path()), o, CancellationToken::new()).await;
    assert_content(&completed(r), s.seed(), 3 * MB);
    // Without the form the server refuses.
    let (r, _) = fetch(new_job(url, dir.path()), opts(), CancellationToken::new()).await;
    assert!(r.is_err());
}

// ------------------------------------------------------------------ edge cases

/// A small extra server for cases the zoo doesn't cover: cross-origin redirects, cookie
/// logging and a 206 of unknown total size. Content is the zoo's (seed 1).
mod edge {
    use axum::Router;
    use axum::body::Body;
    use axum::extract::{Path, State};
    use axum::http::{HeaderMap, header};
    use axum::response::Response;
    use axum::routing::get;
    use std::net::SocketAddr;
    use std::sync::{Arc, Mutex};

    pub const SEED: u64 = 1;

    #[derive(Default)]
    pub struct Log {
        /// The Cookie header of every file request (None = none sent).
        pub cookies: Mutex<Vec<Option<String>>>,
    }

    pub struct Edge {
        pub addr: SocketAddr,
        pub log: Arc<Log>,
    }

    impl Edge {
        pub async fn start() -> Edge {
            let log = Arc::new(Log::default());
            let app = Router::new()
                .route("/file/{size}", get(file))
                .route("/unknown/{size}", get(unknown))
                .route("/go/{port}/{*rest}", get(go))
                .with_state(log.clone());
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let addr = listener.local_addr().unwrap();
            tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
            Edge { addr, log }
        }

        pub fn url(&self, p: &str) -> String {
            format!("http://{}{p}", self.addr)
        }
    }

    fn body(start: u64, end: u64) -> Body {
        let mut v = vec![0u8; (end - start) as usize];
        sdm_testserver::fill(SEED, start, &mut v);
        Body::from(v)
    }

    fn range(h: &HeaderMap, size: u64) -> Option<(u64, u64)> {
        let r = h.get(header::RANGE)?.to_str().ok()?.strip_prefix("bytes=")?;
        let (a, b) = r.split_once('-')?;
        let a: u64 = a.parse().ok()?;
        let b = if b.is_empty() { size - 1 } else { b.parse::<u64>().ok()?.min(size - 1) };
        (a <= b).then_some((a, b))
    }

    async fn file(State(log): State<Arc<Log>>, Path(size): Path<u64>, h: HeaderMap) -> Response {
        log.cookies.lock().unwrap().push(h.get(header::COOKIE).and_then(|v| v.to_str().ok()).map(str::to_string));
        let b = Response::builder().header(header::ACCEPT_RANGES, "bytes").header(header::ETAG, "\"e1\"");
        match range(&h, size) {
            Some((a, z)) => b
                .status(206)
                .header(header::CONTENT_RANGE, format!("bytes {a}-{z}/{size}"))
                .header(header::CONTENT_LENGTH, z - a + 1)
                .body(body(a, z + 1))
                .unwrap(),
            None => b.status(200).header(header::CONTENT_LENGTH, size).body(body(0, size)).unwrap(),
        }
    }

    /// Ranges come back as the first MB only, of a total it won't tell (`bytes 0-N/*`).
    async fn unknown(Path(size): Path<u64>, h: HeaderMap) -> Response {
        if h.contains_key(header::RANGE) {
            let n = size.min(1024 * 1024);
            Response::builder()
                .status(206)
                .header(header::CONTENT_RANGE, format!("bytes 0-{}/*", n - 1))
                .body(body(0, n))
                .unwrap()
        } else {
            Response::builder().status(200).header(header::CONTENT_LENGTH, size).body(body(0, size)).unwrap()
        }
    }

    /// Redirect to the same path on another port (another origin).
    async fn go(Path((port, rest)): Path<(u16, String)>) -> Response {
        Response::builder()
            .status(302)
            .header(header::LOCATION, format!("http://127.0.0.1:{port}/{rest}"))
            .body(Body::empty())
            .unwrap()
    }
}

fn with_cookie(url: String, dir: &Path) -> Job {
    let mut r = DownloadRequest::new(url, dir);
    r.headers = vec![("Cookie".into(), "sid=secret".into()), ("Authorization".into(), "Bearer t".into())];
    Job::New(r)
}

/// Cookies and sign-in headers for the link's site never reach the site it redirects to,
/// on the probe or on any segment; on the link's own site every request carries them.
#[tokio::test]
async fn private_headers_stay_with_their_origin() {
    let a = edge::Edge::start().await;
    let b = edge::Edge::start().await;
    let size = 4 * MB;
    let o = || DownloadOptions { min_split_size: 256 * 1024, ..opts() };
    let dir = tempfile::tempdir().unwrap();
    let url = a.url(&format!("/go/{}/file/{size}", b.addr.port()));
    let (r, _) = fetch(with_cookie(url, dir.path()), o(), CancellationToken::new()).await;
    assert_content(&completed(r), edge::SEED, size);
    let seen = b.log.cookies.lock().unwrap().clone();
    assert!(seen.len() > 1, "several connections");
    assert!(seen.iter().all(Option::is_none), "cookie leaked to another origin: {seen:?}");

    let (r, _) = fetch(with_cookie(b.url(&format!("/file/{size}")), dir.path()), o(), CancellationToken::new()).await;
    completed(r);
    let seen = b.log.cookies.lock().unwrap().split_off(seen.len());
    assert!(!seen.is_empty() && seen.iter().all(|c| c.as_deref() == Some("sid=secret")), "{seen:?}");
}

/// A link that redirects to another site which asks for sign-in: the credentials go to
/// the site that asked (not a false "wrong password").
#[tokio::test]
async fn sign_in_after_a_redirect_to_another_site() {
    let s = Server::start().await;
    let a = edge::Edge::start().await;
    let size = 2 * MB;
    for route in ["auth/basic", "auth/digest"] {
        let dir = tempfile::tempdir().unwrap();
        let url = a.url(&format!("/go/{}/{route}/{size}", s.addr.port()));
        let (r, _) = fetch(new_job(url.clone(), dir.path()), signed_in(sdm_testserver::AUTH_USER, sdm_testserver::AUTH_PASS), CancellationToken::new()).await;
        assert_content(&completed(r), s.seed(), size);
        let client = build_client(&ClientConfig::default()).unwrap();
        let creds = sdm_engine::Credentials { user: sdm_testserver::AUTH_USER.into(), password: sdm_testserver::AUTH_PASS.into() };
        assert_eq!(sdm_engine::probe_with(&client, &url, &[], Some(creds)).await.unwrap().total, Some(size), "{route}");
    }
}

/// `206 bytes 0-1048575/*` for a bigger file: not mistaken for the whole file.
#[tokio::test]
async fn a_partial_answer_of_unknown_size_is_not_the_whole_file() {
    let a = edge::Edge::start().await;
    let dir = tempfile::tempdir().unwrap();
    let size = 3 * MB;
    let (r, _) = fetch(new_job(a.url(&format!("/unknown/{size}")), dir.path()), opts(), CancellationToken::new()).await;
    assert_content(&completed(r), edge::SEED, size);
}

/// Waiting for the speed limiter is not a stall: the connection isn't evicted and
/// restarted while it is held back.
#[tokio::test]
async fn limiter_waits_are_not_stalls() {
    let s = Server::start().await;
    let dir = tempfile::tempdir().unwrap();
    let size = 384 * 1024;
    let mut o = DownloadOptions { stall_timeout: Duration::from_millis(300), max_connections: 1, ..opts() };
    o.limiters.push(std::sync::Arc::new(sdm_engine::Limiter::new(128 * 1024)));
    let (r, _) = fetch(new_job(s.url(&format!("/f/{size}")), dir.path()), o, CancellationToken::new()).await;
    assert_content(&completed(r), s.seed(), size);
    assert_eq!(s.requests(), 1, "the one connection was never evicted");
}

/// Errors that each come after progress don't use up the retries.
#[tokio::test]
async fn retries_reset_after_progress() {
    let s = Server::start().await;
    s.state.drops_left.store(8, Ordering::SeqCst);
    let dir = tempfile::tempdir().unwrap();
    let size = 2 * MB;
    // Fewer retries than drops (a stale pooled connection may cost one more each time).
    let o = DownloadOptions { max_retries: 3, max_connections: 1, ..opts() };
    let (r, _) = fetch(new_job(s.url(&format!("/f/{size}?dropafter=200000&throttle={}", 4 * MB)), dir.path()), o, CancellationToken::new()).await;
    assert_content(&completed(r), s.seed(), size);
    assert!(s.requests() >= 9, "{}", s.requests());
}

/// A checksum that can't be read fails up front instead of being skipped.
#[tokio::test]
async fn unreadable_checksum_is_refused() {
    let s = Server::start().await;
    let dir = tempfile::tempdir().unwrap();
    let mut req = DownloadRequest::new(s.url("/f/1000"), dir.path());
    req.checksum = Some("sha256:not-a-hash".into());
    let (r, rx) = fetch(Job::New(req), opts(), CancellationToken::new()).await;
    assert!(matches!(r, Err(Error::ChecksumMismatch(_))), "{r:?}");
    assert_eq!(rx.borrow().phase, Phase::Failed);
    assert_eq!(s.requests(), 0);
}
