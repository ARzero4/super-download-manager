//! FTP / FTPS engine tests against libunftp (a real server) and a misbehaving mini server.

use sdm_engine::ftp::{self, FtpOptions};
use sdm_engine::{DownloadOptions, DownloadRequest, Error, Job, Limiter, Outcome, Phase, Progress, SavedState};
use sdm_testserver::expected;
use sdm_testserver::ftp::{Quirky, QuirkyOptions, Unftp, UnftpOptions};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::Duration;
use tokio::sync::watch;
use tokio_util::sync::CancellationToken;

const MB: u64 = 1024 * 1024;
const SEED: u64 = 0x5d_f7_9a;

fn opts(max_connections: usize, rate: Option<u64>) -> DownloadOptions {
    DownloadOptions {
        max_connections,
        stall_timeout: Duration::from_secs(3),
        limiters: rate.map(|r| vec![Arc::new(Limiter::new(r))]).unwrap_or_default(),
        ..Default::default()
    }
}

async fn fetch(
    job: Job,
    opts: DownloadOptions,
    fopts: FtpOptions,
    cancel: CancellationToken,
) -> (sdm_engine::Result<Outcome>, watch::Receiver<Progress>) {
    let (tx, rx) = watch::channel(Progress::new(""));
    let r = tokio::time::timeout(Duration::from_secs(60), ftp::run(job, opts, fopts, tx, cancel))
        .await
        .expect("download timed out");
    (r, rx)
}

fn new_job(url: String, dir: &Path) -> Job {
    Job::New(DownloadRequest::new(url, dir))
}

/// A served folder with `data/<name>` of `size` deterministic bytes.
fn served(name: &str, size: u64) -> tempfile::TempDir {
    let root = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(root.path().join("data")).unwrap();
    std::fs::write(root.path().join("data").join(name), expected(SEED, size)).unwrap();
    root
}

fn files(name: &str, size: u64) -> HashMap<String, Vec<u8>> {
    HashMap::from([(name.to_string(), expected(SEED, size))])
}

fn assert_content(path: &Path, size: u64) {
    let got = std::fs::read(path).unwrap();
    assert_eq!(got.len() as u64, size, "size mismatch");
    let want = expected(SEED, size);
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

fn nothing_left(dir: &Path) {
    for e in std::fs::read_dir(dir).unwrap() {
        let n = e.unwrap().file_name().to_string_lossy().into_owned();
        assert!(!n.ends_with(".sdmpart") && !n.ends_with(".sdmstate"), "leftover {n}");
    }
}

fn cancel_after(ms: u64) -> CancellationToken {
    let cancel = CancellationToken::new();
    let c2 = cancel.clone();
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(ms)).await;
        c2.cancel();
    });
    cancel
}

#[tokio::test]
async fn whole_file_byte_exact() {
    let root = served("whole.bin", 3 * MB + 17);
    let s = Unftp::start(root.path(), UnftpOptions::default()).await;
    let dir = tempfile::tempdir().unwrap();
    let (r, rx) = fetch(new_job(s.url("data/whole.bin", None, false), dir.path()), opts(1, None), FtpOptions::default(), CancellationToken::new()).await;
    let p = completed(r);
    assert_eq!(p.file_name().unwrap(), "whole.bin");
    assert_content(&p, 3 * MB + 17);
    assert_eq!(rx.borrow().phase, Phase::Completed);
    assert!(rx.borrow().resumable, "libunftp supports REST");
    nothing_left(dir.path());
}

#[tokio::test]
async fn empty_file() {
    let root = served("empty.bin", 0);
    let s = Unftp::start(root.path(), UnftpOptions::default()).await;
    let dir = tempfile::tempdir().unwrap();
    let (r, _) = fetch(new_job(s.url("data/empty.bin", None, false), dir.path()), opts(4, None), FtpOptions::default(), CancellationToken::new()).await;
    assert_content(&completed(r), 0);
}

#[tokio::test]
async fn segmented_with_several_connections() {
    let size = 8 * MB + 333;
    let root = served("seg.bin", size);
    let s = Unftp::start(root.path(), UnftpOptions::default()).await;
    let dir = tempfile::tempdir().unwrap();
    // A speed cap keeps it running long enough for the extra connections to join.
    let (r, rx) = fetch(new_job(s.url("data/seg.bin", None, false), dir.path()), opts(4, Some(16 * MB)), FtpOptions::default(), CancellationToken::new()).await;
    assert_content(&completed(r), size);
    let segs = rx.borrow().segments.len();
    assert!(segs >= 2, "only {segs} segment(s)");
    assert!(s.connections.load(Ordering::SeqCst) >= 2, "one connection only");
    nothing_left(dir.path());
}

#[tokio::test]
async fn pause_and_resume_continues() {
    let size = 12 * MB;
    let root = served("resume.bin", size);
    let s = Unftp::start(root.path(), UnftpOptions::default()).await;
    let dir = tempfile::tempdir().unwrap();
    let url = s.url("data/resume.bin", None, false);
    let (r, rx) = fetch(new_job(url, dir.path()), opts(3, Some(4 * MB)), FtpOptions::default(), cancel_after(1200)).await;
    let Outcome::Paused { state } = r.unwrap() else { panic!("expected a pause") };
    assert_eq!(rx.borrow().phase, Phase::Paused);
    let done = state.downloaded();
    assert!(done > 0 && done < size, "downloaded {done}");

    // Resume from the files on disk, as after a restart; progress never goes below `done`.
    let loaded = SavedState::load(&state.state_path()).unwrap();
    assert_eq!(loaded.downloaded(), done);
    let (tx, mut rx) = watch::channel(Progress::new(""));
    let low = tokio::spawn(async move {
        let mut low = u64::MAX;
        while rx.changed().await.is_ok() {
            let p = rx.borrow_and_update().clone();
            if p.phase == Phase::Downloading {
                low = low.min(p.downloaded);
            }
        }
        low
    });
    let r = ftp::run(Job::Resume(loaded), opts(3, None), FtpOptions::default(), tx, CancellationToken::new()).await;
    assert_content(&completed(r), size);
    let low = low.await.unwrap();
    assert!(low >= done, "restarted: progress fell to {low} (had {done})");
    nothing_left(dir.path());
}

#[tokio::test]
async fn killed_mid_download_resumes_from_disk() {
    let size = 10 * MB;
    let root = served("kill.bin", size);
    let s = Unftp::start(root.path(), UnftpOptions::default()).await;
    let dir = tempfile::tempdir().unwrap();
    let o = DownloadOptions { save_interval: Duration::from_millis(300), ..opts(3, Some(4 * MB)) };
    let (tx, rx) = watch::channel(Progress::new(""));
    let job = new_job(s.url("data/kill.bin", None, false), dir.path());
    let task = tokio::spawn(ftp::run(job, o, FtpOptions::default(), tx, CancellationToken::new()));
    tokio::time::sleep(Duration::from_millis(1500)).await;
    // A crash: no pause, no final save; only what was saved along the way.
    task.abort();
    let _ = task.await;
    let state_path = rx.borrow().state_path.clone().expect("no state file yet");
    let saved = SavedState::load(&state_path).unwrap();
    assert!(saved.downloaded() > 0 && saved.downloaded() < size, "saved {}", saved.downloaded());
    let (r, _) = fetch(Job::Resume(saved), opts(3, None), FtpOptions::default(), CancellationToken::new()).await;
    assert_content(&completed(r), size);
    nothing_left(dir.path());
}

#[tokio::test]
async fn resume_asks_only_for_the_rest() {
    let size = 6 * MB;
    let q = Quirky::start(files("r.bin", size), QuirkyOptions::default()).await;
    let dir = tempfile::tempdir().unwrap();
    let (r, _) = fetch(new_job(q.url("r.bin"), dir.path()), opts(1, Some(2 * MB)), FtpOptions::default(), cancel_after(1000)).await;
    let Outcome::Paused { state } = r.unwrap() else { panic!("expected a pause") };
    let done = state.downloaded();
    assert!(done > 0, "nothing downloaded before the pause");
    let retrs = q.stats.retrs.load(Ordering::SeqCst);

    let (r, _) = fetch(Job::Resume(SavedState::load(&state.state_path()).unwrap()), opts(1, None), FtpOptions::default(), CancellationToken::new()).await;
    assert_content(&completed(r), size);
    let offsets = q.stats.offsets.lock().clone();
    assert_eq!(offsets[retrs], done, "resumed at {} instead of {done}", offsets[retrs]);
}

#[tokio::test]
async fn without_rest_one_connection_still_completes() {
    let size = 3 * MB;
    let q = Quirky::start(files("norest.bin", size), QuirkyOptions { no_rest: true, ..Default::default() }).await;
    let dir = tempfile::tempdir().unwrap();
    let (r, rx) = fetch(new_job(q.url("norest.bin"), dir.path()), opts(4, Some(8 * MB)), FtpOptions::default(), CancellationToken::new()).await;
    assert_content(&completed(r), size);
    assert!(!rx.borrow().resumable);
    assert_eq!(q.stats.peak.load(Ordering::SeqCst), 1, "used more than one connection");
    assert!(q.stats.offsets.lock().iter().all(|&o| o == 0));
}

#[tokio::test]
async fn without_rest_a_pause_starts_over_and_completes() {
    let size = 4 * MB;
    let q = Quirky::start(files("norest.bin", size), QuirkyOptions { no_rest: true, ..Default::default() }).await;
    let dir = tempfile::tempdir().unwrap();
    let (r, _) = fetch(new_job(q.url("norest.bin"), dir.path()), opts(4, Some(2 * MB)), FtpOptions::default(), cancel_after(700)).await;
    let Outcome::Paused { state } = r.unwrap() else { panic!("expected a pause") };
    assert!(!state.splittable);
    let (r, _) = fetch(Job::Resume(SavedState::load(&state.state_path()).unwrap()), opts(4, None), FtpOptions::default(), CancellationToken::new()).await;
    assert_content(&completed(r), size);
    nothing_left(dir.path());
}

#[tokio::test]
async fn without_size_the_end_of_data_ends_the_file() {
    let size = MB + 5;
    let q = Quirky::start(files("nosize.bin", size), QuirkyOptions { no_size: true, ..Default::default() }).await;
    let dir = tempfile::tempdir().unwrap();
    let (r, _) = fetch(new_job(q.url("nosize.bin"), dir.path()), opts(4, None), FtpOptions::default(), CancellationToken::new()).await;
    assert_content(&completed(r), size);
}

#[tokio::test]
async fn too_many_connections_means_fewer() {
    let size = 8 * MB;
    let q = Quirky::start(files("busy.bin", size), QuirkyOptions { max_conns: Some(2), ..Default::default() }).await;
    let dir = tempfile::tempdir().unwrap();
    let (r, rx) = fetch(new_job(q.url("busy.bin"), dir.path()), opts(4, Some(8 * MB)), FtpOptions::default(), CancellationToken::new()).await;
    assert_content(&completed(r), size);
    assert!(q.stats.refused.load(Ordering::SeqCst) >= 1, "the server never refused");
    assert_eq!(q.stats.peak.load(Ordering::SeqCst), 2);
    assert_eq!(rx.borrow().server_limit, Some(2));
}

#[tokio::test]
async fn wrong_password_is_a_clear_error() {
    let root = served("secret.bin", 1000);
    let s = Unftp::start(root.path(), UnftpOptions { login: Some(("ann".into(), "right".into())), tls: false }).await;
    let dir = tempfile::tempdir().unwrap();
    let (r, rx) = fetch(new_job(s.url("data/secret.bin", Some(("ann", "wrong")), false), dir.path()), opts(4, None), FtpOptions::default(), CancellationToken::new()).await;
    let e = r.unwrap_err();
    assert!(matches!(e, Error::Ftp { code: 530, .. }), "{e:?}");
    assert!(e.to_string().starts_with("FTP login failed"), "{e}");
    assert!(!e.needs_new_link() && !e.is_transient());
    assert_eq!(rx.borrow().phase, Phase::Failed);
    assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 0, "created files");

    // The right password works.
    let (r, _) = fetch(new_job(s.url("data/secret.bin", Some(("ann", "right")), false), dir.path()), opts(4, None), FtpOptions::default(), CancellationToken::new()).await;
    assert_content(&completed(r), 1000);
}

#[tokio::test]
async fn missing_file_is_not_found() {
    let root = served("here.bin", 10);
    let s = Unftp::start(root.path(), UnftpOptions::default()).await;
    let dir = tempfile::tempdir().unwrap();
    let (r, _) = fetch(new_job(s.url("data/gone.bin", None, false), dir.path()), opts(4, None), FtpOptions::default(), CancellationToken::new()).await;
    let e = r.unwrap_err();
    assert!(matches!(e, Error::Ftp { code: 550, .. }), "{e:?}");
    assert!(e.to_string().contains("not found"), "{e}");
    assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 0, "created files");
}

fn trusting(cert_der: &[u8]) -> Arc<rustls::ClientConfig> {
    let mut roots = rustls::RootCertStore::empty();
    roots.add(rustls::pki_types::CertificateDer::from(cert_der.to_vec())).unwrap();
    let provider = Arc::new(rustls::crypto::aws_lc_rs::default_provider());
    Arc::new(
        rustls::ClientConfig::builder_with_provider(provider)
            .with_safe_default_protocol_versions()
            .unwrap()
            .with_root_certificates(roots)
            .with_no_client_auth(),
    )
}

#[tokio::test]
async fn ftps_explicit_tls() {
    let size = 5 * MB + 1;
    let root = served("tls.bin", size);
    let s = Unftp::start(root.path(), UnftpOptions { login: Some(("tls".into(), "pw".into())), tls: true }).await;
    let fopts = FtpOptions { tls: Some(trusting(s.cert_der.as_deref().unwrap())), ..Default::default() };
    let dir = tempfile::tempdir().unwrap();
    let url = s.url("data/tls.bin", Some(("tls", "pw")), true);
    let (r, rx) = fetch(new_job(url.clone(), dir.path()), opts(3, Some(16 * MB)), fopts.clone(), CancellationToken::new()).await;
    assert_content(&completed(r), size);
    assert!(rx.borrow().segments.len() >= 2, "FTPS download was not segmented");

    // A certificate the system doesn't trust is refused, not silently accepted.
    let dir = tempfile::tempdir().unwrap();
    let (r, _) = fetch(new_job(url, dir.path()), opts(3, None), FtpOptions::default(), CancellationToken::new()).await;
    let e = r.unwrap_err();
    assert!(e.to_string().contains("secure connection failed"), "{e}");
    assert!(!e.is_transient());
}

#[tokio::test]
async fn probe_reports_name_size_and_resumability() {
    let root = served("probe.iso", 2 * MB);
    let s = Unftp::start(root.path(), UnftpOptions::default()).await;
    let p = ftp::probe(&s.url("data/probe.iso", None, false), &FtpOptions::default()).await.unwrap();
    assert_eq!((p.file_name.as_str(), p.total, p.resumable), ("probe.iso", Some(2 * MB), true));

    let q = Quirky::start(files("x.bin", 100), QuirkyOptions { no_rest: true, ..Default::default() }).await;
    let p = ftp::probe(&q.url("x.bin"), &FtpOptions::default()).await.unwrap();
    assert_eq!((p.total, p.resumable), (Some(100), false));
}

#[test]
fn run_future_is_send() {
    fn assert_send<T: Send>(_: &T) {}
    let (tx, _rx) = watch::channel(Progress::new(""));
    let f = ftp::run(
        Job::New(DownloadRequest::new("ftp://127.0.0.1:9/x", ".")),
        opts(1, None),
        FtpOptions::default(),
        tx,
        CancellationToken::new(),
    );
    assert_send(&f);
}
