//! `ftp://` links through the manager: queue, pause / restart / resume, errors.

use sdm_core::{Manager, Store};
use sdm_proto::{AddRequest, Settings, Status};
use sdm_testserver::expected;
use sdm_testserver::ftp::{Quirky, QuirkyOptions};
use std::collections::HashMap;
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::Duration;

const MB: u64 = 1024 * 1024;
const SEED: u64 = 77;

fn manager(db: &Path, dir: &Path, speed: u64) -> Arc<Manager> {
    let m = Manager::new(Store::open(db).unwrap()).unwrap();
    let s = Settings {
        download_dir: dir.to_string_lossy().into_owned(),
        use_category_folders: false,
        global_speed_limit: speed,
        ..Settings::default()
    };
    m.set_settings(s).unwrap();
    m.start();
    m
}

fn add(m: &Manager, url: String) -> i64 {
    m.add(AddRequest { url, start: true, ..Default::default() }).unwrap().id
}

async fn wait_status(m: &Manager, id: i64, want: Status, secs: u64) {
    let t = std::time::Instant::now();
    loop {
        let s = m.get(id).unwrap().status;
        if s == want {
            return;
        }
        assert!(t.elapsed() < Duration::from_secs(secs), "timeout waiting for {want:?}, still {s:?}");
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn ftp_link_pauses_restarts_and_resumes() {
    let size = 8 * MB;
    let q = Quirky::start(HashMap::from([("pub/big.bin".to_string(), expected(SEED, size))]), QuirkyOptions::default()).await;
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("db.sqlite");
    let id;
    {
        let m = manager(&db, dir.path(), 3 * MB);
        id = add(&m, q.url("pub/big.bin"));
        assert_eq!(m.get(id).unwrap().file_name.as_deref(), Some("big.bin"));
        wait_status(&m, id, Status::Downloading, 10).await;
        tokio::time::sleep(Duration::from_millis(1200)).await;
        m.pause(id).unwrap();
        wait_status(&m, id, Status::Paused, 10).await;
        let info = m.get(id).unwrap();
        assert!(info.downloaded > 0 && info.downloaded < size, "{}", info.downloaded);
        assert!(info.resumable);
        m.shutdown().await;
    }
    // FTP gets at most 4 connections per server by default.
    assert!(q.stats.peak.load(Ordering::SeqCst) <= 4);
    let before = q.stats.retrs.load(Ordering::SeqCst);

    // "Restart": a new manager over the same database continues the same file.
    let m = manager(&db, dir.path(), 0);
    m.resume(id).unwrap();
    wait_status(&m, id, Status::Completed, 40).await;
    let path = m.get(id).unwrap().file_path.unwrap();
    assert_eq!(std::fs::read(path).unwrap(), expected(SEED, size));
    let offsets = q.stats.offsets.lock().clone();
    assert!(offsets[before..].iter().all(|&o| o > 0), "resume restarted from 0: {offsets:?}");
}

#[tokio::test(flavor = "multi_thread")]
async fn ftp_login_failure_is_reported() {
    let q = Quirky::start(
        HashMap::from([("f.bin".to_string(), expected(SEED, 1000))]),
        QuirkyOptions { password: Some("right".into()), ..Default::default() },
    )
    .await;
    let dir = tempfile::tempdir().unwrap();
    let m = manager(&dir.path().join("db.sqlite"), dir.path(), 0);
    let url = q.url("f.bin").replace("ftp://", "ftp://me:wrong@");
    let id = add(&m, url);
    wait_status(&m, id, Status::Failed, 20).await;
    let info = m.get(id).unwrap();
    let err = info.error.unwrap_or_default();
    assert!(err.starts_with("FTP login failed"), "{err}");
    assert!(!info.needs_link);

    let ok = add(&m, q.url("f.bin").replace("ftp://", "ftp://me:right@"));
    wait_status(&m, ok, Status::Completed, 20).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn ftp_probe_through_the_manager() {
    let q = Quirky::start(HashMap::from([("a/b.iso".to_string(), expected(SEED, 4321))]), QuirkyOptions::default()).await;
    let dir = tempfile::tempdir().unwrap();
    let m = manager(&dir.path().join("db.sqlite"), dir.path(), 0);
    let p = m.probe_url(&q.url("a/b.iso"), &[]).await.unwrap();
    assert_eq!((p.file_name.as_str(), p.total, p.resumable), ("b.iso", Some(4321), true));
    assert!(m.add(AddRequest { url: "gopher://x/y".into(), ..Default::default() }).is_err());
}
