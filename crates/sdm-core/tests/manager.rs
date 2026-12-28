use sdm_core::{Manager, Store};
use sdm_proto::{AddRequest, Event, Settings, Status};
use sdm_testserver::{Server, expected};
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

const MB: u64 = 1024 * 1024;

fn manager(db: &Path, dir: &Path, max_active: u32) -> Arc<Manager> {
    let m = Manager::new(Store::open(db).unwrap()).unwrap();
    let s = Settings {
        download_dir: dir.to_string_lossy().into_owned(),
        use_category_folders: false,
        max_active_downloads: max_active,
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
async fn add_and_complete_with_events() {
    let s = Server::start().await;
    let dir = tempfile::tempdir().unwrap();
    let m = manager(&dir.path().join("db.sqlite"), dir.path(), 4);
    let mut ev = m.subscribe();
    let id = add(&m, s.url(&format!("/f/{}?cd=file.bin", 3 * MB)));
    let finished = tokio::time::timeout(Duration::from_secs(30), async {
        loop {
            if let Ok(Event::Finished { download }) = ev.recv().await {
                return download;
            }
        }
    })
    .await
    .unwrap();
    assert_eq!(finished.id, id);
    assert_eq!(finished.status, Status::Completed);
    let path = finished.file_path.unwrap();
    assert!(path.ends_with("file.bin"));
    assert_eq!(std::fs::read(&path).unwrap(), expected(s.seed(), 3 * MB));
}

#[tokio::test(flavor = "multi_thread")]
async fn queue_respects_max_active() {
    let s = Server::start().await;
    let dir = tempfile::tempdir().unwrap();
    let m = manager(&dir.path().join("db.sqlite"), dir.path(), 1);
    let ids: Vec<i64> = (0..3)
        .map(|i| add(&m, s.url(&format!("/f/{}?cd=q{i}.bin&throttle={}", 2 * MB, 4 * MB))))
        .collect();
    let mut max_seen = 0;
    let t = std::time::Instant::now();
    while ids.iter().any(|&id| m.get(id).unwrap().status != Status::Completed) {
        let active = ids.iter().filter(|&&id| m.get(id).unwrap().status == Status::Downloading).count();
        max_seen = max_seen.max(active);
        assert!(t.elapsed() < Duration::from_secs(40));
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert_eq!(max_seen, 1);
}

#[tokio::test(flavor = "multi_thread")]
async fn pause_restart_resume() {
    let s = Server::start().await;
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("db.sqlite");
    let size = 16 * MB;
    let id;
    {
        let m = manager(&db, dir.path(), 4);
        id = add(&m, s.url(&format!("/f/{size}?cd=big.bin&throttle={}", 2 * MB)));
        wait_status(&m, id, Status::Downloading, 10).await;
        tokio::time::sleep(Duration::from_millis(1200)).await;
        m.pause(id).unwrap();
        wait_status(&m, id, Status::Paused, 10).await;
        let d = m.get(id).unwrap().downloaded;
        assert!(d > 0 && d < size, "{d}");
        m.shutdown().await;
    }
    // "Restart": a new manager over the same database.
    let m = manager(&db, dir.path(), 4);
    let info = m.get(id).unwrap();
    assert_eq!(info.status, Status::Paused);
    assert!(info.downloaded > 0);
    m.resume(id).unwrap();
    wait_status(&m, id, Status::Completed, 40).await;
    let path = m.get(id).unwrap().file_path.unwrap();
    assert_eq!(std::fs::read(path).unwrap(), expected(s.seed(), size));
}

/// Closing SDM (quit, update, reboot) mid-download: it carries on when SDM opens again,
/// unless "start paused" is on. A download the user paused stays paused either way.
#[tokio::test(flavor = "multi_thread")]
async fn running_downloads_carry_on_after_a_restart() {
    let s = Server::start().await;
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("db.sqlite");
    let size = 16 * MB;
    let (running, paused);
    {
        let m = manager(&db, dir.path(), 4);
        running = add(&m, s.url(&format!("/f/{size}?cd=run.bin&throttle={}", 2 * MB)));
        paused = add(&m, s.url(&format!("/f/{size}?cd=held.bin&throttle={}", 2 * MB)));
        wait_status(&m, running, Status::Downloading, 10).await;
        wait_status(&m, paused, Status::Downloading, 10).await;
        tokio::time::sleep(Duration::from_millis(800)).await;
        m.pause(paused).unwrap();
        wait_status(&m, paused, Status::Paused, 10).await;
        m.shutdown().await;
    }
    {
        let m = manager(&db, dir.path(), 4);
        assert_eq!(m.get(paused).unwrap().status, Status::Paused, "the user's pause is kept");
        wait_status(&m, running, Status::Completed, 40).await;
        let path = m.get(running).unwrap().file_path.unwrap();
        assert_eq!(std::fs::read(path).unwrap(), expected(s.seed(), size));
        let mut st = m.settings();
        st.start_paused = true;
        m.set_settings(st).unwrap();
        m.resume(paused).unwrap();
        wait_status(&m, paused, Status::Downloading, 10).await;
        m.shutdown().await;
    }
    let m = manager(&db, dir.path(), 4);
    assert_eq!(m.get(paused).unwrap().status, Status::Paused, "start paused: nothing starts by itself");
}

#[tokio::test(flavor = "multi_thread")]
async fn remove_running_deletes_partial_files() {
    let s = Server::start().await;
    let dir = tempfile::tempdir().unwrap();
    let m = manager(&dir.path().join("db.sqlite"), dir.path(), 4);
    let id = add(&m, s.url(&format!("/f/{}?cd=gone.bin&throttle={}", 16 * MB, MB)));
    wait_status(&m, id, Status::Downloading, 10).await;
    tokio::time::sleep(Duration::from_millis(800)).await;
    m.remove(id, true).unwrap();
    assert!(m.get(id).is_err());
    tokio::time::sleep(Duration::from_millis(1500)).await;
    let left: Vec<_> = std::fs::read_dir(dir.path())
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .filter(|n| n.starts_with("gone"))
        .collect();
    assert!(left.is_empty(), "leftovers: {left:?}");
}

#[tokio::test(flavor = "multi_thread")]
async fn settings_persist_and_invalid_urls_rejected() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("db.sqlite");
    {
        let m = manager(&db, dir.path(), 7);
        assert!(m.add(AddRequest { url: "gopher://x/y".into(), ..Default::default() }).is_err());
        assert!(m.add(AddRequest { url: "not a url".into(), ..Default::default() }).is_err());
    }
    let m = Manager::new(Store::open(&db).unwrap()).unwrap();
    assert_eq!(m.settings().max_active_downloads, 7);
}

#[tokio::test(flavor = "multi_thread")]
async fn hls_stream_via_manager() {
    let s = Server::start().await;
    let dir = tempfile::tempdir().unwrap();
    let m = manager(&dir.path().join("db.sqlite"), dir.path(), 4);
    let d = m.add(AddRequest { url: s.url("/hls/aes/master.m3u8"), file_name: Some("Talk".into()), start: true, ..Default::default() }).unwrap();
    assert_eq!(d.kind, "hls");
    assert_eq!(d.category, "Video");
    wait_status(&m, d.id, Status::Completed, 30).await;
    let info = m.get(d.id).unwrap();
    let path = info.file_path.unwrap();
    // ffmpeg may or may not be installed on the test machine; content check only without it.
    if sdm_media::tools::find_ffmpeg().is_none() {
        assert!(path.ends_with("Talk.ts"), "{path}");
        assert_eq!(std::fs::read(&path).unwrap(), sdm_testserver::hls_expected("hi", false));
    }
}

/// A `.mpd` link becomes a native DASH download that lists its qualities and honours
/// the pick.
#[tokio::test(flavor = "multi_thread")]
async fn dash_stream_via_manager() {
    let s = Server::start().await;
    let dir = tempfile::tempdir().unwrap();
    let m = manager(&dir.path().join("db.sqlite"), dir.path(), 4);
    let d = m
        .add(AddRequest { url: s.url("/dash/timeline/manifest.mpd"), file_name: Some("Show".into()), start: false, confirm: Some(true), ..Default::default() })
        .unwrap();
    assert_eq!((d.kind.as_str(), d.category.as_str()), ("dash", "Video"));
    let c = m.media_choices(d.id).await.unwrap();
    assert_eq!(c.choices.iter().map(|c| c.key.as_str()).collect::<Vec<_>>(), ["h1080", "h720", "h360"]);
    m.confirm_full(d.id, None, None, true, None, Some("h720".into())).unwrap();
    wait_status(&m, d.id, Status::Completed, 30).await;
    let path = m.get(d.id).unwrap().file_path.unwrap();
    assert!(path.ends_with("Show.mp4"), "{path}");
    // One video track (no audio set): the segments as served, whatever tools are installed.
    assert!(std::fs::read(&path).unwrap() == sdm_testserver::dash_expected("v720"));
}

#[tokio::test(flavor = "multi_thread")]
async fn checksum_mismatch_fails() {
    let s = Server::start().await;
    let dir = tempfile::tempdir().unwrap();
    let m = manager(&dir.path().join("db.sqlite"), dir.path(), 4);
    assert!(m.add(AddRequest { url: s.url("/f/10"), checksum: Some("bogus".into()), ..Default::default() }).is_err());
    let d = m
        .add(AddRequest { url: s.url("/f/100000?cd=c.bin"), checksum: Some(format!("sha1:{}", "0".repeat(40))), start: true, ..Default::default() })
        .unwrap();
    wait_status(&m, d.id, Status::Failed, 20).await;
    assert!(m.get(d.id).unwrap().error.unwrap().contains("SHA-1 mismatch"));
}

#[tokio::test(flavor = "multi_thread")]
async fn per_server_cap_across_downloads() {
    let s = Server::start().await;
    let dir = tempfile::tempdir().unwrap();
    let m = manager(&dir.path().join("db.sqlite"), dir.path(), 4);
    let mut st = m.settings();
    st.max_connections_per_server = 3;
    m.set_settings(st).unwrap();
    let ids: Vec<i64> = (0..3)
        .map(|i| add(&m, s.url(&format!("/f/{}?cd=p{i}.bin&throttle={}", 6 * MB, 2 * MB))))
        .collect();
    for id in ids {
        wait_status(&m, id, Status::Completed, 60).await;
    }
    assert!(s.max_active() <= 3, "server saw {}", s.max_active());
}

#[tokio::test(flavor = "multi_thread")]
async fn refresh_expired_link_continues_same_file() {
    let s = Server::start().await;
    let dir = tempfile::tempdir().unwrap();
    let m = manager(&dir.path().join("db.sqlite"), dir.path(), 4);
    let size = 12 * MB;
    let id = add(&m, s.url(&format!("/f/{size}?cd=movie.bin&throttle={}", 2 * MB)));
    wait_status(&m, id, Status::Downloading, 10).await;
    tokio::time::sleep(Duration::from_millis(1000)).await;
    m.pause(id).unwrap();
    wait_status(&m, id, Status::Paused, 10).await;
    let before = m.get(id).unwrap().downloaded;
    assert!(before > 0);
    // Same file, new address (as a fresh signed URL would be).
    m.refresh_url(id, s.url(&format!("/r/{size}?cd=movie.bin")), None).unwrap();
    wait_status(&m, id, Status::Completed, 30).await;
    let info = m.get(id).unwrap();
    assert!(info.file_path.as_deref().unwrap().ends_with("movie.bin"));
    assert_eq!(std::fs::read(info.file_path.unwrap()).unwrap(), expected(s.seed(), size));
}

#[tokio::test(flavor = "multi_thread")]
async fn captured_download_waits_for_confirmation() {
    let s = Server::start().await;
    let dir = tempfile::tempdir().unwrap();
    let m = manager(&dir.path().join("db.sqlite"), dir.path(), 4);
    let mut ev = m.subscribe();
    let url = s.url("/r/300000?cd=original.bin");
    let d = m.add(AddRequest { url: url.clone(), start: true, source: Some("browser".into()), ..Default::default() }).unwrap();
    assert_eq!(d.status, Status::Paused, "must wait for the user");
    assert_eq!(m.pending_confirmations().len(), 1);
    let got_confirm = tokio::time::timeout(Duration::from_secs(2), async {
        loop {
            if let Ok(Event::Confirm { download }) = ev.recv().await {
                return download.id;
            }
        }
    })
    .await
    .unwrap();
    assert_eq!(got_confirm, d.id);
    let p = sdm_engine::probe(&m.http_client(), &url, &[]).await.unwrap();
    m.set_probe(d.id, &p);
    let info = m.get(d.id).unwrap();
    assert_eq!(info.total, Some(300000));
    assert_eq!(info.file_name.as_deref(), Some("original.bin"));
    m.confirm(d.id, Some("renamed.bin".into()), None, true).unwrap();
    assert!(m.pending_confirmations().is_empty());
    wait_status(&m, d.id, Status::Completed, 20).await;
    assert!(m.get(d.id).unwrap().file_path.unwrap().ends_with("renamed.bin"));
    // Explicit confirm:false skips the dialog even for browser captures.
    let d2 = m
        .add(AddRequest { url: s.url("/f/10?cd=x.bin"), start: true, source: Some("browser".into()), confirm: Some(false), ..Default::default() })
        .unwrap();
    assert_eq!(d2.status, Status::Queued);
}

fn full_disk(_: &Path) -> Option<u64> {
    Some(MB)
}

fn roomy_disk(_: &Path) -> Option<u64> {
    Some(u64::MAX / 2)
}

#[tokio::test(flavor = "multi_thread")]
async fn disk_full_pauses_instead_of_failing() {
    let s = Server::start().await;
    let tmp = tempfile::tempdir().unwrap();
    let m = manager(&tmp.path().join("db.sqlite"), tmp.path(), 4);
    m.set_free_space_probe(full_disk);
    let mut events = m.subscribe();
    let id = add(&m, s.url("/f/20000000"));
    wait_status(&m, id, Status::Paused, 10).await;
    let info = m.get(id).unwrap();
    assert!(info.error.as_deref().unwrap_or("").contains("not enough disk space"), "{:?}", info.error);
    // Not reported as finished (no "failed" toast, no finish action).
    while let Ok(e) = events.try_recv() {
        assert!(!matches!(e, Event::Finished { .. }), "unexpected {e:?}");
    }
    // After space is freed, Resume completes it.
    m.set_free_space_probe(roomy_disk);
    m.resume(id).unwrap();
    wait_status(&m, id, Status::Completed, 30).await;
    assert!(m.get(id).unwrap().error.is_none());
}

/// Manager that starts captured links silently (no info dialog unless a duplicate).
fn silent_manager(dir: &Path) -> Arc<Manager> {
    let m = manager(&dir.join("db.sqlite"), dir, 4);
    let mut s = m.settings();
    s.ask_before_download = false;
    m.set_settings(s).unwrap();
    m
}

fn capture(m: &Manager, url: &str, policy: Option<&str>) -> sdm_proto::DownloadInfo {
    m.add(AddRequest {
        url: url.into(),
        start: true,
        source: Some("browser".into()),
        on_duplicate: policy.map(str::to_string),
        ..Default::default()
    })
    .unwrap()
}

fn files_in(dir: &Path) -> Vec<String> {
    let mut v: Vec<String> = std::fs::read_dir(dir)
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .filter(|n| !n.starts_with("db.sqlite"))
        .collect();
    v.sort();
    v
}

#[tokio::test(flavor = "multi_thread")]
async fn recapturing_a_finished_file_asks_instead_of_downloading_again() {
    let s = Server::start().await;
    let tmp = tempfile::tempdir().unwrap();
    let m = silent_manager(tmp.path());
    let url = s.url("/f/200000");
    let first = capture(&m, &url, None);
    wait_status(&m, first.id, Status::Completed, 20).await;

    // Same link again (fragment ignored): held for the dialog, nothing downloaded.
    let again = capture(&m, &format!("{url}#x"), None);
    assert_eq!(again.status, Status::Paused);
    assert_eq!(m.pending_confirmations().len(), 1);
    assert!(matches!(
        m.find_duplicate(&again.url, &again.dest_dir, again.file_name.as_deref(), Some(again.id)),
        Some(sdm_core::Duplicate::Download(d)) if d.id == first.id
    ));
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert_eq!(files_in(tmp.path()), ["200000"]);

    // "Replace": same name, old file gone, no "(1)".
    m.confirm_with(again.id, None, None, true, Some("overwrite")).unwrap();
    wait_status(&m, again.id, Status::Completed, 20).await;
    assert_eq!(files_in(tmp.path()), ["200000"]);
    assert!(m.get(first.id).is_err(), "the old entry is replaced");
}

#[tokio::test(flavor = "multi_thread")]
async fn duplicate_policies_skip_resume_and_rename() {
    let s = Server::start().await;
    let tmp = tempfile::tempdir().unwrap();
    let m = silent_manager(tmp.path());
    let url = s.url("/f/4000000?throttle=500000");
    let first = capture(&m, &url, None);
    wait_status(&m, first.id, Status::Downloading, 10).await;
    m.pause(first.id).unwrap();
    wait_status(&m, first.id, Status::Paused, 10).await;

    // skip: returns the existing download, adds nothing.
    assert_eq!(capture(&m, &url, Some("skip")).id, first.id);
    assert_eq!(m.list().len(), 1);
    // resume: continues the existing one.
    assert_eq!(capture(&m, &url, Some("resume")).id, first.id);
    assert_ne!(m.get(first.id).unwrap().status, Status::Paused);
    // CLI/scripts (no source) keep the old behaviour: a second, numbered file.
    let second = m.add(AddRequest { url: url.clone(), start: true, ..Default::default() }).unwrap();
    assert_ne!(second.id, first.id);
    assert_eq!(m.list().len(), 2);
}

#[tokio::test(flavor = "multi_thread")]
async fn existing_file_on_disk_asks_too() {
    let s = Server::start().await;
    let tmp = tempfile::tempdir().unwrap();
    let m = silent_manager(tmp.path());
    std::fs::write(tmp.path().join("1000"), b"old").unwrap();
    // skip for a stray file is an error (there is no download to return).
    let e = m
        .add(AddRequest { url: s.url("/f/1000?v=2"), source: Some("browser".into()), on_duplicate: Some("skip".into()), ..Default::default() })
        .unwrap_err();
    assert!(e.to_string().contains("already exists"), "{e}");
    assert!(m.list().is_empty());
    // Default for captures: held for the dialog.
    let d = capture(&m, &s.url("/f/1000"), None);
    assert_eq!(d.status, Status::Paused, "held for the dialog");
    assert!(matches!(
        m.find_duplicate(&d.url, &d.dest_dir, Some("1000"), Some(d.id)),
        Some(sdm_core::Duplicate::File(_))
    ));
    // "Download again" keeps the old file and numbers the new one.
    m.confirm(d.id, None, None, true).unwrap();
    wait_status(&m, d.id, Status::Completed, 20).await;
    assert_eq!(files_in(tmp.path()), ["1000", "1000 (1)"]);
}

use sdm_proto::{Rule, RuleActions, RuleMatch};

fn rule(when: RuleMatch, then: RuleActions) -> Rule {
    Rule { name: "t".into(), when, then, ..Default::default() }
}

#[tokio::test(flavor = "multi_thread")]
async fn rules_route_rename_and_hold_downloads() {
    let s = Server::start().await;
    let tmp = tempfile::tempdir().unwrap();
    let m = silent_manager(tmp.path());
    m.set_rules(vec![
        // Host rule: everything from the test server goes to "Local/<host>".
        rule(RuleMatch { host: Some("127.0.0.1".into()), ..Default::default() }, RuleActions { folder: Some("Local/{host}".into()), ..Default::default() }),
        // Name rule: PDFs are renamed and filed (the name only comes from Content-Disposition).
        rule(
            RuleMatch { name: Some("*.pdf".into()), ..Default::default() },
            RuleActions { folder: Some("Docs".into()), rename: Some("{name} (archived).{ext}".into()), ..Default::default() },
        ),
        // Size rule: hold anything over 10 MB.
        rule(RuleMatch { min_size: Some(10 * MB), ..Default::default() }, RuleActions { start_paused: Some(true), ..Default::default() }),
    ])
    .unwrap();

    let plain = capture(&m, &s.url("/f/150000"), None);
    let pdf = capture(&m, &s.url("/f/120000?cd=report.pdf"), None);
    let big = capture(&m, &s.url("/f/12000000"), None);
    wait_status(&m, plain.id, Status::Completed, 20).await;
    wait_status(&m, pdf.id, Status::Completed, 20).await;
    wait_status(&m, big.id, Status::Paused, 20).await;

    let p = m.get(plain.id).unwrap().file_path.unwrap();
    assert!(Path::new(&p).starts_with(tmp.path().join("Local").join("127.0.0.1")), "{p}");
    let p = m.get(pdf.id).unwrap().file_path.unwrap();
    assert_eq!(Path::new(&p), tmp.path().join("Docs").join("report (archived).pdf"));
    let b = m.get(big.id).unwrap();
    assert_eq!(b.total, Some(12_000_000), "probed before being held");
    assert_eq!(b.downloaded, 0);
}

#[tokio::test(flavor = "multi_thread")]
async fn explicit_choices_beat_rules_and_rules_persist() {
    let s = Server::start().await;
    let tmp = tempfile::tempdir().unwrap();
    let db = tmp.path().join("db.sqlite");
    let m = silent_manager(tmp.path());
    let r = rule(RuleMatch::default(), RuleActions { folder: Some("Ruled".into()), ..Default::default() });
    m.set_rules(vec![r.clone()]).unwrap();
    let mine = tmp.path().join("Mine");
    let d = m
        .add(AddRequest { url: s.url("/f/1000"), dest_dir: Some(mine.to_string_lossy().into_owned()), source: Some("ui".into()), ..Default::default() })
        .unwrap();
    assert_eq!(Path::new(&d.dest_dir), mine);
    // Invalid rules are rejected as a whole.
    let bad = rule(RuleMatch { url: Some("(".into()), ..Default::default() }, RuleActions::default());
    let e = m.set_rules(vec![r.clone(), bad]).unwrap_err().to_string();
    assert!(e.contains("rule 2"), "{e}");
    assert_eq!(m.rules(), vec![r.clone()]);
    // Saved rules survive a restart.
    drop(m);
    let m2 = Manager::new(Store::open(&db).unwrap()).unwrap();
    assert_eq!(m2.rules(), vec![r]);
    // rules.test resolves relative folders.
    let out = m2.test_rules(None, &sdm_rules_input(&s.url("/f/5")));
    assert!(out.folder.unwrap().ends_with("Ruled"));
}

fn sdm_rules_input(url: &str) -> sdm_rules::Input<'_> {
    sdm_rules::Input { url, kind: "http", category: "General", ..Default::default() }
}

#[tokio::test(flavor = "multi_thread")]
async fn finished_downloads_move_to_history_and_stay_searchable() {
    let s = Server::start().await;
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("db.sqlite");
    let m = manager(&db, dir.path(), 4);
    let mut ev = m.subscribe();
    let done = add(&m, s.url("/f/4096?cd=quarterly-report.pdf"));
    let paused = m.add(AddRequest { url: s.url("/f/8192?cd=quarterly-video.mp4"), start: false, ..Default::default() }).unwrap().id;
    wait_status(&m, done, Status::Completed, 30).await;
    // Fresh downloads stay in the list.
    assert_eq!(m.archive_old().unwrap(), 0);

    // Pretend a month has passed: only the finished one moves.
    assert_eq!(m.archive_finished_before(i64::MAX).unwrap(), 1);
    let ids: Vec<i64> = m.list().iter().map(|d| d.id).collect();
    assert_eq!(ids, [paused]);
    let removed = tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            if let Ok(Event::Removed { id }) = ev.recv().await {
                return id;
            }
        }
    })
    .await
    .unwrap();
    assert_eq!(removed, done, "the UI is told to drop the row");

    // Still found by search, and `get` (open file / folder) still works.
    let hits: Vec<i64> = m.search("quarterly", false, 50).unwrap().iter().map(|d| d.id).collect();
    assert_eq!(hits, [paused, done], "newest first, list and history");
    let hist: Vec<i64> = m.search("quarterly", true, 50).unwrap().iter().map(|d| d.id).collect();
    assert_eq!(hist, [done]);
    assert_eq!(m.search("ext:pdf is:done", false, 50).unwrap().len(), 1);
    assert_eq!(m.get(done).unwrap().status, Status::Completed);
    assert_eq!(m.history_count().unwrap(), 1);

    // History survives a restart without coming back into the list.
    drop(m);
    let m = Manager::new(Store::open(&db).unwrap()).unwrap();
    assert_eq!(m.list().len(), 1);
    assert_eq!(m.search("", true, 50).unwrap().len(), 1);

    // Removing a History entry (keeping the file) and clearing.
    let path = m.get(done).unwrap().file_path.unwrap();
    m.remove(done, false).unwrap();
    assert!(Path::new(&path).exists(), "forgetting history keeps the file");
    assert_eq!(m.history_count().unwrap(), 0);
    assert!(m.get(done).is_err());
    assert_eq!(m.clear_history(None).unwrap(), 0);
}

#[tokio::test(flavor = "multi_thread")]
async fn rule_post_actions_run_after_completion_and_persist() {
    use sdm_proto::PostAction;
    let s = Server::start().await;
    let tmp = tempfile::tempdir().unwrap();
    let db = tmp.path().join("db.sqlite");
    let m = manager(&db, tmp.path(), 4);
    let mut st = m.settings();
    st.extract_archives = true; // not an archive here: skipped without a message
    m.set_settings(st).unwrap();
    m.set_rules(vec![rule(
        RuleMatch { name: Some("*.bin".into()), ..Default::default() },
        RuleActions { post: vec![PostAction::Move { folder: "Sorted/{host}".into() }], ..Default::default() },
    )])
    .unwrap();
    let mut ev = m.subscribe();
    let worker = sdm_core::postproc::spawn_worker(
        m.clone(),
        sdm_core::postproc::Env { client: m.http_client(), open: |_| Ok(()), free_space: roomy_disk },
    );
    let id = m
        .add(AddRequest {
            url: s.url("/f/5000?cd=data.bin"),
            file_name: Some("data.bin".into()),
            start: true,
            post: vec![PostAction::Copy { folder: "Backup".into() }],
            ..Default::default()
        })
        .unwrap()
        .id;
    assert_eq!(
        m.post_actions(id),
        [
            PostAction::Extract { delete_archive: false },
            PostAction::Copy { folder: "Backup".into() },
            PostAction::Move { folder: "Sorted/{host}".into() },
        ],
        "global first, then the request's, then the rules'"
    );
    let messages = tokio::time::timeout(Duration::from_secs(30), async {
        let mut got = Vec::new();
        loop {
            match ev.recv().await {
                Ok(Event::Finished { download }) => worker.send(download).unwrap(),
                Ok(Event::Activity { id: aid, message, error }) => {
                    assert_eq!(aid, id);
                    assert!(!error, "{message}");
                    got.push(message);
                    if got.len() == 2 {
                        return got;
                    }
                }
                _ => {}
            }
        }
    })
    .await
    .unwrap();
    assert!(messages[0].starts_with("Copied") && messages[1].starts_with("Moved"), "{messages:?}");
    let moved = tmp.path().join("Sorted").join("127.0.0.1").join("data.bin");
    assert_eq!(std::fs::read(&moved).unwrap(), expected(s.seed(), 5000));
    assert!(tmp.path().join("Backup").join("data.bin").exists());
    assert_eq!(m.get(id).unwrap().file_path.as_deref(), Some(&*moved.to_string_lossy()), "the list follows the move");
    assert_eq!(m.get(id).unwrap().status, Status::Completed, "actions never change the status");

    drop(worker);
    drop(m);
    let m = Manager::new(Store::open(&db).unwrap()).unwrap();
    assert_eq!(m.post_actions(id).len(), 3, "stored with the download");
}

// ---------------------------------------------------------------- site profiles (4.4)

use sdm_proto::SiteProfile;

#[tokio::test(flavor = "multi_thread")]
async fn site_profile_proxy_headers_and_folder() {
    // The "proxy" is a second test server: an HTTP proxy receives `GET http://host/path`,
    // which the test server answers by path. The site itself doesn't resolve, so the
    // download can only succeed through the profile's proxy.
    let proxy = Server::start().await;
    let tmp = tempfile::tempdir().unwrap();
    let m = silent_manager(tmp.path());
    let proxy_url = proxy.url("");
    m.set_profiles(vec![SiteProfile {
        site: "https://www.Profiled.invalid/some/page".into(), // normalised to the bare site
        proxy: Some(proxy_url),
        user_agent: Some("SDM-Profile-Test/1".into()),
        headers: vec![("X-Site".into(), "yes".into())],
        folder: Some("Sites/profiled".into()),
        max_connections: Some(2),
        ..Default::default()
    }])
    .unwrap();
    assert_eq!(m.profiles()[0].site, "profiled.invalid");
    assert!(m.profile_for("http://dl.profiled.invalid/x").is_some(), "sub-domains match");
    assert!(m.profile_for("http://notprofiled.invalid/x").is_none(), "only whole labels match");

    let d = m
        .add(AddRequest {
            url: "http://dl.profiled.invalid/f/300000?cd=via-proxy.bin".into(),
            start: true,
            user_agent: Some("Explicit/2".into()),
            ..Default::default()
        })
        .unwrap();
    assert_eq!(d.dest_dir, tmp.path().join("Sites").join("profiled").to_string_lossy());
    let headers = m.details(d.id).unwrap().headers;
    assert!(headers.contains(&("X-Site".into(), "yes".into())));
    let ua: Vec<_> = headers.iter().filter(|(k, _)| k.eq_ignore_ascii_case("user-agent")).collect();
    assert_eq!(ua, [&("User-Agent".to_string(), "Explicit/2".to_string())], "the request's own User-Agent wins");
    wait_status(&m, d.id, Status::Completed, 30).await;
    let path = m.get(d.id).unwrap().file_path.unwrap();
    assert_eq!(std::fs::read(path).unwrap(), expected(proxy.seed(), 300_000));
    assert!(proxy.requests() >= 1);

    // Without the profile the same link can't be reached.
    m.set_profiles(vec![]).unwrap();
    let d2 = m.add(AddRequest { url: "http://profiled.invalid/f/1000".into(), start: true, ..Default::default() }).unwrap();
    wait_status(&m, d2.id, Status::Failed, 30).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_server_connection_limit_is_learned() {
    let s = Server::start().await;
    let tmp = tempfile::tempdir().unwrap();
    let m = silent_manager(tmp.path());
    assert!(m.profiles().is_empty());
    // The server answers 503 beyond 2 parallel requests; SDM starts with up to 16.
    let id = add(&m, s.url(&format!("/f/{}?maxconn=2&throttle=2000000", 8 * MB)));
    wait_status(&m, id, Status::Completed, 60).await;
    assert_eq!(std::fs::read(m.get(id).unwrap().file_path.unwrap()).unwrap(), expected(s.seed(), 8 * MB));
    let learned = m.profiles();
    assert_eq!(learned.len(), 1, "{learned:?}");
    assert_eq!(learned[0].site, "127.0.0.1");
    assert!(learned[0].learned);
    assert!(learned[0].per_server.is_some_and(|n| n <= 2), "{learned:?}");

    // A user-set limit is never overwritten by learning.
    m.set_profiles(vec![SiteProfile { site: "127.0.0.1".into(), per_server: Some(8), ..Default::default() }]).unwrap();
    s.reset_stats();
    let id = add(&m, s.url(&format!("/f/{}?maxconn=2&throttle=2000000", 4 * MB)));
    wait_status(&m, id, Status::Completed, 60).await;
    assert_eq!(m.profiles()[0].per_server, Some(8));
    assert!(!m.profiles()[0].learned);
}

#[test]
fn site_profiles_validate() {
    let tmp = tempfile::tempdir().unwrap();
    let m = Manager::new(Store::open(&tmp.path().join("db.sqlite")).unwrap()).unwrap();
    let p = |site: &str| SiteProfile { site: site.into(), ..Default::default() };
    assert!(m.set_profiles(vec![p("")]).is_err());
    assert!(m.set_profiles(vec![p("example.com"), p("www.EXAMPLE.com")]).is_err(), "same site twice");
    assert!(m.set_profiles(vec![SiteProfile { proxy: Some("not a proxy url".into()), ..p("a.com") }]).is_err());
    let saved = m
        .set_profiles(vec![
            SiteProfile { proxy: Some("direct".into()), max_connections: Some(500), speed_limit: Some(0), ..p("*.example.com") },
            SiteProfile { proxy: Some("socks5://127.0.0.1:9050".into()), ..p("cdn.example.com") },
        ])
        .unwrap();
    assert_eq!(saved[0].site, "example.com");
    assert_eq!(saved[0].max_connections, Some(32), "clamped");
    assert_eq!(saved[0].speed_limit, None, "0 = no limit");
    // The most specific profile wins.
    assert_eq!(m.profile_for("https://x.cdn.example.com/a").unwrap().site, "cdn.example.com");
    assert_eq!(m.profile_for("https://www.example.com/a").unwrap().site, "example.com");
    // Persisted.
    drop(m);
    let m = Manager::new(Store::open(&tmp.path().join("db.sqlite")).unwrap()).unwrap();
    assert_eq!(m.profiles().len(), 2);
}

// ---------------------------------------------------------------- import / backup (4.7)

#[tokio::test(flavor = "multi_thread")]
async fn imported_lists_arrive_paused_without_duplicates() {
    let s = Server::start().await;
    let tmp = tempfile::tempdir().unwrap();
    let m = silent_manager(tmp.path());
    let existing = add(&m, s.url("/f/1000?cd=already.bin"));
    wait_status(&m, existing, Status::Completed, 30).await;
    std::fs::write(tmp.path().join("on-disk.zip"), b"x").unwrap();
    let session = format!(
        "{}\n dir={}\n out=sub/imported.bin\n{}\n{}\n dir={}\n out=on-disk.zip\nftp://old.example/x\n",
        s.url("/f/2000"),
        tmp.path().display(),
        s.url("/f/1000?cd=already.bin"),
        s.url("/f/3000"),
        tmp.path().display(),
    );
    let rep = m.import(sdm_core::import::parse_aria2(&session));
    assert_eq!((rep.found, rep.added, rep.duplicates), (3, 1, 2), "{rep:?}");
    assert!(rep.failed.is_empty());
    let new = m.list().into_iter().find(|d| d.url == s.url("/f/2000")).unwrap();
    assert_eq!(new.status, Status::Paused, "imports never start by themselves");
    assert_eq!(new.source.as_deref(), Some("import"));
    assert_eq!(new.dest_dir, tmp.path().join("sub").to_string_lossy());
    assert_eq!(new.file_name.as_deref(), Some("imported.bin"));
    // Importing the same list again adds nothing.
    assert_eq!(m.import(sdm_core::import::parse_aria2(&session)).added, 0);
    // Bad links are reported, not fatal.
    let rep = m.import(vec![sdm_proto::ImportItem { url: "https://".into(), ..Default::default() }]);
    assert_eq!(rep.failed.len(), 1);
}

#[test]
fn backups_restore_settings_rules_and_sites_but_not_programs() {
    let tmp = tempfile::tempdir().unwrap();
    let a = Manager::new(Store::open(&tmp.path().join("a.sqlite")).unwrap()).unwrap();
    let mut st = a.settings();
    st.max_active_downloads = 7;
    st.download_dir = tmp.path().to_string_lossy().into_owned();
    st.allowed_programs = vec![r"C:\Tools\evil.exe".into()];
    st.archive_passwords = vec!["pw1".into()];
    a.set_settings(st).unwrap();
    a.set_rules(vec![rule(RuleMatch { name: Some("*.iso".into()), ..Default::default() }, RuleActions { folder: Some("ISOs".into()), ..Default::default() })]).unwrap();
    a.set_profiles(vec![SiteProfile { site: "example.com".into(), max_connections: Some(3), ..Default::default() }]).unwrap();
    let json = serde_json::to_string(&a.export_backup()).unwrap();

    let b = Manager::new(Store::open(&tmp.path().join("b.sqlite")).unwrap()).unwrap();
    let mut mine = b.settings();
    mine.allowed_programs = vec![r"C:\Mine\ok.exe".into()];
    b.set_settings(mine).unwrap();
    let msg = b.import_backup(serde_json::from_str(&json).unwrap()).unwrap();
    assert!(msg.contains("1 rule(s) and 1 site profile(s)") && msg.contains("allowed programs were not restored"), "{msg}");
    let s = b.settings();
    assert_eq!(s.max_active_downloads, 7);
    assert_eq!(s.archive_passwords, ["pw1"]);
    assert_eq!(s.allowed_programs, [r"C:\Mine\ok.exe"], "a backup can't add programs that rules may run");
    assert_eq!(b.rules().len(), 1);
    assert_eq!(b.profiles()[0].max_connections, Some(3));

    // Nothing changes when any part is invalid.
    let mut bad: sdm_proto::Backup = serde_json::from_str(&json).unwrap();
    bad.settings.max_active_downloads = 2;
    bad.rules[0].when.url = Some("([unclosed".into());
    assert!(b.import_backup(bad).is_err());
    assert_eq!(b.settings().max_active_downloads, 7);
    let mut newer: sdm_proto::Backup = serde_json::from_str(&json).unwrap();
    newer.version = 9;
    assert!(b.import_backup(newer).unwrap_err().to_string().contains("newer SDM"));
    let mut other: sdm_proto::Backup = serde_json::from_str(&json).unwrap();
    other.format = "something-else".into();
    assert!(b.import_backup(other).is_err());
    // A folder that doesn't exist on this PC isn't taken over.
    let mut moved: sdm_proto::Backup = serde_json::from_str(&json).unwrap();
    moved.settings.download_dir = r"Z:\nowhere\at\all".into();
    let msg = b.import_backup(moved).unwrap();
    assert!(msg.contains("kept your download folder"), "{msg}");
    assert_eq!(b.settings().download_dir, tmp.path().to_string_lossy());

    // Remote control and watched folders never come from a file.
    let mut remote: sdm_proto::Backup = serde_json::from_str(&json).unwrap();
    remote.settings.web_enabled = true;
    remote.settings.web_bind = "0.0.0.0".into();
    remote.settings.web_token = "known-token".into();
    remote.settings.watch_folders = vec![tmp.path().to_string_lossy().into_owned()];
    let before = b.settings();
    let msg = b.import_backup(remote).unwrap();
    assert!(msg.contains("remote access"), "{msg}");
    let s = b.settings();
    assert_eq!((s.web_enabled, &s.web_bind, &s.web_token, &s.watch_folders), (before.web_enabled, &before.web_bind, &before.web_token, &before.watch_folders));
    // A bad queue list is caught before anything (here the rules) is replaced.
    let mut queues: sdm_proto::Backup = serde_json::from_str(&json).unwrap();
    queues.rules.clear();
    queues.queues = vec![
        sdm_proto::Queue { name: "Night".into(), ..Default::default() },
        sdm_proto::Queue { name: "night".into(), ..Default::default() },
    ];
    assert!(b.import_backup(queues).is_err());
    assert_eq!(b.rules().len(), 1);
}

// ---------------------------------------------------------------- named queues

#[tokio::test(flavor = "multi_thread")]
async fn queues_have_their_own_limits_and_can_stop() {
    use sdm_proto::Queue;
    let s = Server::start().await;
    let tmp = tempfile::tempdir().unwrap();
    let m = silent_manager(tmp.path()); // 4 at once overall
    let saved = m
        .set_queues(vec![
            Queue { id: "night".into(), name: "Night".into(), max_active: 1, ..Default::default() },
            Queue { name: "Big Files!".into(), stopped: true, ..Default::default() },
        ])
        .unwrap();
    let ids: Vec<&str> = saved.iter().map(|q| q.id.as_str()).collect();
    assert_eq!(ids, ["main", "night", "big-files"], "main is always first; ids come from names");
    let slow = |n: u32| s.url(&format!("/f/{}?throttle=200000&cd=q{n}.bin", 4 * MB));
    let add_to = |q: &str, n: u32| {
        m.add(AddRequest { url: slow(n), start: true, queue: Some(q.into()), ..Default::default() }).unwrap().id
    };
    let night: Vec<i64> = (0..3).map(|n| add_to("night", n)).collect();
    let big = add_to("big-files", 9);
    let unknown = add_to("no-such-queue", 10);
    assert_eq!(m.get(unknown).unwrap().queue, "main", "unknown queues fall back to main");
    tokio::time::sleep(Duration::from_millis(1500)).await;
    let status = |id| m.get(id).unwrap().status;
    let running = night.iter().filter(|&&id| status(id) == Status::Downloading).count();
    assert_eq!(running, 1, "Night runs one at a time");
    assert_eq!(status(big), Status::Queued, "a stopped queue starts nothing");
    assert_eq!(status(unknown), Status::Downloading);

    // Moving a waiting download to main starts it; deleting a queue moves its downloads to main.
    let waiting = *night.iter().find(|&&id| status(id) == Status::Queued).unwrap();
    m.move_to_queue(&[waiting], "main").unwrap();
    tokio::time::sleep(Duration::from_millis(800)).await;
    assert_eq!(status(waiting), Status::Downloading);
    assert!(m.move_to_queue(&[waiting], "nope").is_err());
    m.set_queues(vec![Queue { id: "night".into(), name: "Night".into(), max_active: 1, ..Default::default() }]).unwrap();
    assert_eq!(m.get(big).unwrap().queue, "main");
    tokio::time::sleep(Duration::from_millis(800)).await;
    assert_eq!(status(big), Status::Downloading, "freed from the deleted, stopped queue");
    assert!(m.set_queues(vec![Queue { name: "x".into(), ..Default::default() }, Queue { name: "X".into(), ..Default::default() }]).is_err());
    m.pause_all();
}

#[tokio::test(flavor = "multi_thread")]
async fn rules_can_pick_the_queue() {
    use sdm_proto::Queue;
    let s = Server::start().await;
    let tmp = tempfile::tempdir().unwrap();
    let m = silent_manager(tmp.path());
    m.set_queues(vec![Queue { id: "isos".into(), name: "ISOs".into(), stopped: true, ..Default::default() }]).unwrap();
    m.set_rules(vec![rule(
        RuleMatch { name: Some("*.iso".into()), ..Default::default() },
        RuleActions { queue: Some("isos".into()), ..Default::default() },
    )])
    .unwrap();
    let d = m.add(AddRequest { url: s.url("/f/1000?cd=x.iso"), file_name: Some("x.iso".into()), start: true, ..Default::default() }).unwrap();
    assert_eq!(d.queue, "isos");
    // An explicit queue beats the rule.
    let d = m
        .add(AddRequest { url: s.url("/f/1000?cd=y.iso"), file_name: Some("y.iso".into()), queue: Some("main".into()), start: true, ..Default::default() })
        .unwrap();
    assert_eq!(d.queue, "main");
    // Queues survive a restart and come back with backups.
    assert_eq!(m.export_backup().queues.len(), 2);
}

// ---------------------------------------------------------------- VPN binding + kill switch (4.8)

static VPN_UP: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(true);

fn fake_adapter(name: &str) -> Option<Vec<std::net::IpAddr>> {
    (name == "TestVPN" && VPN_UP.load(std::sync::atomic::Ordering::SeqCst)).then(|| vec!["127.0.0.1".parse().unwrap()])
}

#[tokio::test(flavor = "multi_thread")]
async fn kill_switch_holds_downloads_while_the_adapter_is_down() {
    use std::sync::atomic::Ordering::SeqCst;
    let s = Server::start().await;
    let tmp = tempfile::tempdir().unwrap();
    let m = silent_manager(tmp.path());
    m.set_adapter_probe(fake_adapter);
    let mut st = m.settings();
    st.bind_adapter = Some("TestVPN".into());
    st.kill_switch = true;
    m.set_settings(st).unwrap();
    VPN_UP.store(true, SeqCst);
    let mut ev = m.subscribe();

    // Bound to the adapter's address, downloads work normally.
    let id = add(&m, s.url(&format!("/f/{}?throttle=1500000", 6 * MB)));
    wait_status(&m, id, Status::Downloading, 10).await;
    tokio::time::sleep(Duration::from_millis(500)).await;

    // The adapter disappears: within 2 s everything stops, and nothing new starts.
    VPN_UP.store(false, SeqCst);
    let t = std::time::Instant::now();
    wait_status(&m, id, Status::Queued, 5).await;
    assert!(t.elapsed() < Duration::from_secs(2), "stopped after {:?}", t.elapsed());
    assert!(m.network_held());
    let later = add(&m, s.url("/f/1000"));
    let requests = s.requests();
    // Nothing else goes online either: probes, the clients handed out (link checks,
    // site grabs, webhooks), tool installs.
    let err = m.probe_download(later).await.unwrap_err().to_string();
    assert!(err.contains("kill switch"), "{err}");
    assert!(m.probe_url(&s.url("/f/1000"), &[]).await.is_err());
    assert!(m.install_ytdlp().await.unwrap_err().to_string().contains("kill switch"));
    for c in [m.http_client(), m.client_for_url(&s.url("/f/1000"))] {
        let r = tokio::time::timeout(Duration::from_secs(5), c.get(s.url("/f/1000")).send()).await.expect("fails at once");
        assert!(r.is_err(), "{r:?}");
    }
    tokio::time::sleep(Duration::from_millis(1500)).await;
    assert_eq!(s.requests(), requests, "no traffic while the adapter is down");
    assert_eq!(m.get(id).unwrap().status, Status::Queued);
    assert_eq!(m.get(later).unwrap().status, Status::Queued);
    let notice = tokio::time::timeout(Duration::from_secs(1), async {
        loop {
            if let Ok(Event::Activity { id: 0, message, error: true }) = ev.recv().await {
                return message;
            }
        }
    })
    .await
    .unwrap();
    assert!(notice.contains("TestVPN") && notice.contains("kill switch"), "{notice}");

    // Back: both continue on their own and finish intact.
    VPN_UP.store(true, SeqCst);
    wait_status(&m, later, Status::Completed, 20).await;
    wait_status(&m, id, Status::Completed, 30).await;
    assert_eq!(std::fs::read(m.get(id).unwrap().file_path.unwrap()).unwrap(), expected(s.seed(), 6 * MB));
    assert!(!m.network_held());

    // Without the kill switch a missing adapter doesn't hold anything.
    let mut st = m.settings();
    st.kill_switch = false;
    m.set_settings(st).unwrap();
    VPN_UP.store(false, SeqCst);
    let free = add(&m, s.url("/f/2000"));
    wait_status(&m, free, Status::Completed, 20).await;
    VPN_UP.store(true, SeqCst);
}

/// A grabbed page or a copied list arrives as one batch: no confirm dialog per link, links
/// already in the list are skipped, and one bad link doesn't stop the rest.
#[tokio::test(flavor = "multi_thread")]
async fn a_batch_is_one_confirmation_and_keeps_going_past_bad_links() {
    let s = Server::start().await;
    let dir = tempfile::tempdir().unwrap();
    let m = manager(&dir.path().join("db.sqlite"), dir.path(), 2);
    // Captures carry the name the browser saw; the server's URLs alone all end in "/f/10".
    let browser = |i: u32| AddRequest {
        url: s.url(&format!("/f/10?cd=Example.part{i}.rar")),
        file_name: Some(format!("Example.part{i}.rar")),
        start: true,
        source: Some("browser".into()),
        ..Default::default()
    };
    let first = m.add_batch(vec![browser(1)]);
    assert_eq!(first.added[0].status, Status::Paused, "a single capture still asks");
    let mut reqs: Vec<AddRequest> = (1..=5).map(browser).collect();
    reqs.insert(2, AddRequest { url: "gopher://nope/x.part9.rar".into(), ..browser(9) });
    let r = m.add_batch(reqs);
    assert_eq!(r.failed.len(), 1, "{:?}", r.failed);
    assert!(r.failed[0].url.starts_with("gopher://"));
    assert_eq!(r.added.len(), 5, "the items after the bad one were added too");
    assert_eq!(r.added[0].id, first.added[0].id, "the link already in the list is skipped, not asked about");
    assert!(r.added[1..].iter().all(|d| d.status == Status::Queued), "no per-item confirmation");
    assert_eq!(m.pending_confirmations().len(), 1, "only the earlier single capture waits");
    assert_eq!(m.list().len(), 5);
}

/// A grabbed link that is a download page (or a browser check) waits for the browser
/// instead of failing; the file caught from the browser then fills the same row.
#[tokio::test(flavor = "multi_thread")]
async fn a_download_page_waits_and_the_browser_capture_fills_the_row() {
    let s = Server::start().await;
    let dir = tempfile::tempdir().unwrap();
    let m = manager(&dir.path().join("db.sqlite"), dir.path(), 4);
    let grabbed = |url: String, name: &str| AddRequest {
        url,
        file_name: Some(name.into()),
        referer: Some("https://example.org/list".into()),
        source: Some("browser".into()),
        start: true,
        confirm: Some(false),
        ..Default::default()
    };
    let batch = m.add_batch(vec![
        grabbed(s.url("/landing/1000000"), "Set.part1.rar"),
        grabbed(s.url("/challenge/abc"), "Set.part2.rar"),
    ]);
    assert_eq!(batch.added.len(), 2, "{:?}", batch.failed);
    let (page, check) = (batch.added[0].id, batch.added[1].id);
    for id in [page, check] {
        wait_status(&m, id, Status::Paused, 20).await;
        let d = m.get(id).unwrap();
        assert!(d.needs_link, "{d:?}");
        assert!(d.error.as_deref().is_some_and(|e| e.contains("browser")), "{:?}", d.error);
    }
    // No HTML was saved under the archive's name.
    assert!(!dir.path().join("Set.part1.rar").exists());
    assert_eq!(m.page_for(page).unwrap(), s.url("/landing/1000000"));

    // The user opens the page and clicks Download: the browser hands SDM the real link.
    let caught = m
        .add(AddRequest {
            url: s.url("/f/1000000?cd=Set.part1.rar"),
            file_name: Some("Set.part1.rar".into()),
            source: Some("browser".into()),
            cookies: Some("session=1".into()),
            start: true,
            ..Default::default()
        })
        .unwrap();
    assert_eq!(caught.id, page, "the waiting row is reused");
    wait_status(&m, page, Status::Completed, 20).await;
    let d = m.get(page).unwrap();
    assert!(!d.needs_link);
    assert_eq!(d.page_url.as_deref(), Some(s.url("/landing/1000000").as_str()));
    assert_eq!(std::fs::read(d.file_path.unwrap()).unwrap(), expected(s.seed(), 1_000_000));
    assert_eq!(m.list().len(), 2, "no extra row");

    // A capture with a name nothing waits for is a normal new download.
    let other = m
        .add(AddRequest { url: s.url("/f/1000?cd=other.bin"), source: Some("browser".into()), confirm: Some(false), start: true, ..Default::default() })
        .unwrap();
    assert_ne!(other.id, check);
    assert!(m.get(check).unwrap().needs_link);
}

static OPENED: std::sync::Mutex<Vec<String>> = std::sync::Mutex::new(Vec::new());
fn fake_browser(url: &str) -> std::io::Result<()> {
    OPENED.lock().unwrap().push(url.to_string());
    Ok(())
}

/// "Open pages" opens a few waiting pages at a time and the next one each time a page's
/// file arrives from the browser.
#[tokio::test(flavor = "multi_thread")]
async fn waiting_pages_open_a_few_at_a_time() {
    let s = Server::start().await;
    let dir = tempfile::tempdir().unwrap();
    let m = manager(&dir.path().join("db.sqlite"), dir.path(), 4);
    m.set_url_opener(fake_browser);
    let reqs = (1..=3)
        .map(|i| AddRequest {
            url: s.url(&format!("/landing/{}", 1000 + i)),
            file_name: Some(format!("Pack.part{i}.rar")),
            source: Some("browser".into()),
            start: true,
            confirm: Some(false),
            ..Default::default()
        })
        .collect();
    let ids: Vec<i64> = m.add_batch(reqs).added.iter().map(|d| d.id).collect();
    for &id in &ids {
        wait_status(&m, id, Status::Paused, 20).await;
    }
    let mut ev = m.subscribe();
    assert_eq!(m.open_pages(&ids, 2).unwrap(), 3);
    assert_eq!(*OPENED.lock().unwrap(), [s.url("/landing/1001"), s.url("/landing/1002")]);
    assert_eq!(m.pages_state(), (2, 1));
    // Other events (progress updates) may come first under load: look for the Pages one.
    let t = std::time::Instant::now();
    let mut seen = false;
    while !seen && t.elapsed() < Duration::from_secs(2) {
        match tokio::time::timeout(Duration::from_millis(200), ev.recv()).await {
            Ok(Ok(sdm_proto::Event::Pages { open, waiting })) => {
                assert_eq!((open, waiting), (2, 1));
                seen = true;
            }
            _ => {}
        }
    }
    assert!(seen, "no Pages event");

    // The first page's file is caught in the browser: the third page opens.
    m.add(AddRequest { url: s.url("/f/1001?cd=Pack.part1.rar"), file_name: Some("Pack.part1.rar".into()), source: Some("browser".into()), start: true, ..Default::default() })
        .unwrap();
    assert_eq!(OPENED.lock().unwrap().len(), 3);
    assert_eq!(OPENED.lock().unwrap()[2], s.url("/landing/1003"));
    assert_eq!(m.pages_state(), (2, 0));

    // Stop forgets the rest; a row that isn't waiting can't be opened as a page batch.
    m.stop_pages();
    assert_eq!(m.pages_state(), (0, 0));
    wait_status(&m, ids[0], Status::Completed, 20).await;
    assert!(m.open_pages(&ids[..1], 3).is_err());
}

/// The parts of a multi-part set start in part order, whatever order they were added in.
#[tokio::test(flavor = "multi_thread")]
async fn set_parts_start_in_part_order() {
    let s = Server::start().await;
    let dir = tempfile::tempdir().unwrap();
    let m = manager(&dir.path().join("db.sqlite"), dir.path(), 1);
    let mut ev = m.subscribe();
    // Added paused first so all are queued together, then started at once.
    let mut ids = Vec::new();
    for n in [3, 1, 2] {
        let name = format!("Pack.part{n}.rar");
        let r = AddRequest { url: s.url(&format!("/f/{}?cd={name}", 200_000 + n)), file_name: Some(name), start: false, ..Default::default() };
        ids.push(m.add(r).unwrap().id);
    }
    m.resume_all();
    let mut order = Vec::new();
    while order.len() < 3 {
        if let Ok(Ok(sdm_proto::Event::Finished { download })) = tokio::time::timeout(Duration::from_secs(30), ev.recv()).await {
            order.push(download.file_name.unwrap());
        }
    }
    assert_eq!(order, ["Pack.part1.rar", "Pack.part2.rar", "Pack.part3.rar"]);
}

/// A set waiting for its last part is remembered across a restart of SDM.
#[test]
fn waiting_sets_survive_a_restart() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("db.sqlite");
    let w = vec![sdm_core::postproc::WaitingSet { dir: r"C:\D".into(), key: "pack|RarNew".into(), delete: true }];
    {
        let m = Manager::new(Store::open(&db).unwrap()).unwrap();
        assert!(m.saved_waiting_sets().is_empty());
        m.save_waiting_sets(&w);
    }
    let m = Manager::new(Store::open(&db).unwrap()).unwrap();
    assert_eq!(m.saved_waiting_sets(), w);
    let sets = sdm_core::postproc::Sets::with_waiting(m.saved_waiting_sets());
    assert_eq!(sets.waiting_list(), w);
}

/// The Link Grabber checks every link (file, web page, browser check, offline) and adds
/// only the chosen ones, with the page's cookies and file names.
#[tokio::test(flavor = "multi_thread")]
async fn link_grabber_checks_links_and_adds_the_chosen_ones() {
    use sdm_proto::grab::{Grab, GrabAdd, GrabLink};
    let s = Server::start().await;
    let dir = tempfile::tempdir().unwrap();
    let m = manager(&dir.path().join("db.sqlite"), dir.path(), 4);
    let mut ev = m.subscribe();
    let link = |path: &str, name: Option<&str>| GrabLink { url: s.url(path), name: name.map(str::to_string), kind: "link".into(), ..Default::default() };
    let origin = sdm_proto::grab::origin_of(&s.url("/")).unwrap();
    let id = m
        .open_grab(Grab {
            page: Some("https://example.org/list".into()),
            source: "browser".into(),
            links: vec![
                link("/f/300000?cd=a.zip", None),
                link("/landing/1000", Some("Set.part1.rar")),
                link("/challenge/x", Some("Set.part2.rar")),
                link("/nope/404", None),
                link("/f/300000?cd=a.zip", None), // duplicate: dropped
            ],
            cookies: [(origin, "sid=42".to_string())].into(),
            ..Default::default()
        })
        .unwrap();
    assert!(matches!(ev.recv().await, Ok(sdm_proto::Event::Grab { grab }) if grab.links.len() == 4));
    let mut states = std::collections::BTreeMap::new();
    while states.len() < 4 {
        match tokio::time::timeout(Duration::from_secs(20), ev.recv()).await.unwrap() {
            Ok(sdm_proto::Event::GrabInfo { id: gid, infos }) if gid == id => {
                for i in infos {
                    states.insert(i.index, (i.state, i.size));
                }
            }
            _ => {}
        }
    }
    assert_eq!(states[&0], ("file".to_string(), Some(300_000)));
    assert_eq!(states[&1].0, "page");
    assert_eq!(states[&2].0, "check");
    assert_eq!(states[&3].0, "offline");
    assert_eq!(m.pending_grabs().len(), 1);

    let r = m.add_from_grab(GrabAdd { id, indices: vec![0, 1], start: true, ..Default::default() }).unwrap();
    assert_eq!(r.added.len(), 2, "{:?}", r.failed);
    assert!(m.pending_grabs().is_empty(), "adding closes the list");
    let page = r.added.iter().find(|d| d.url.contains("/landing/")).unwrap();
    assert_eq!(page.file_name.as_deref(), Some("Set.part1.rar"));
    let details = m.details(page.id).unwrap();
    let sent = serde_json::to_string(&details).unwrap();
    assert!(sent.contains("sid=42") && sent.contains("example.org/list"), "cookie and referer kept: {sent}");
    assert!(m.add_from_grab(GrabAdd { id, indices: vec![2], ..Default::default() }).is_err(), "closed");
}

/// A stream lists its qualities (with sizes from the playlist), and the picked quality
/// is kept with the download.
#[tokio::test(flavor = "multi_thread")]
async fn a_stream_lists_its_qualities_and_keeps_the_choice() {
    let s = Server::start().await;
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("db.sqlite");
    let m = manager(&db, dir.path(), 4);
    let d = m.add(AddRequest { url: s.url("/hls/plain/master.m3u8"), start: false, confirm: Some(true), ..Default::default() }).unwrap();
    let c = m.media_choices(d.id).await.unwrap();
    let keys: Vec<&str> = c.choices.iter().map(|c| c.key.as_str()).collect();
    assert_eq!(keys, ["h720", "h360"]);
    assert!(c.choices.iter().all(|c| c.size.is_some_and(|s| s > 0)), "{c:?}");
    assert_eq!(c.current, None, "nothing picked yet");
    // A quality picked when it was added (the browser's button) is reported as the pick,
    // so the download-info dialog shows it instead of the Settings default.
    let b = m.add(AddRequest { url: s.url("/hls/plain/master.m3u8"), start: false, confirm: Some(true), quality: Some("h360".into()), ..Default::default() }).unwrap();
    assert_eq!(m.media_choices(b.id).await.unwrap().current.as_deref(), Some("h360"));
    m.confirm_full(d.id, None, None, false, None, Some("h360".into())).unwrap();
    drop(m);
    // Kept across a restart (it decides which variant is fetched when it starts).
    let store = Store::open(&db).unwrap();
    let rec = store.get(d.id).unwrap().unwrap().0;
    assert_eq!(rec.quality.as_deref(), Some("h360"));
    // A plain file has nothing to choose.
    let m = manager(&db, dir.path(), 4);
    let f = m.add(AddRequest { url: s.url("/f/1000"), start: false, ..Default::default() }).unwrap();
    assert!(m.media_choices(f.id).await.unwrap().choices.is_empty());
}

static SAVED_LOGINS: std::sync::Mutex<Vec<(String, String, String)>> = std::sync::Mutex::new(Vec::new());
fn fake_save(h: &str, u: &str, p: &str) -> std::io::Result<()> {
    let mut v = SAVED_LOGINS.lock().unwrap();
    v.retain(|x| x.0 != h);
    v.push((h.into(), u.into(), p.into()));
    Ok(())
}
fn fake_load(h: &str) -> Option<(String, String)> {
    SAVED_LOGINS.lock().unwrap().iter().find(|x| x.0 == h).map(|x| (x.1.clone(), x.2.clone()))
}
fn fake_delete(h: &str) {
    SAVED_LOGINS.lock().unwrap().retain(|x| x.0 != h);
}

/// A site that asks for a login: the download waits ("sign in"), signing in restarts it,
/// a remembered login is used next time; and a download started by a form works.
#[tokio::test(flavor = "multi_thread")]
async fn sign_in_and_form_downloads() {
    use base64::Engine as _;
    let s = Server::start().await;
    let dir = tempfile::tempdir().unwrap();
    let m = manager(&dir.path().join("db.sqlite"), dir.path(), 4);
    m.set_login_store(sdm_core::manager::LoginStore { load: fake_load, save: fake_save, delete: fake_delete });
    let host = "127.0.0.1";
    let id = add(&m, s.url(&format!("/auth/digest/{}", 2 * MB)));
    wait_status(&m, id, Status::Paused, 20).await;
    let d = m.get(id).unwrap();
    assert_eq!(d.needs_login.as_deref(), Some("Test files"));
    assert!(d.error.unwrap().contains("sign in"));
    assert!(m.sign_in(host, "", "x", false).is_err());
    assert_eq!(m.sign_in(host, sdm_testserver::AUTH_USER, sdm_testserver::AUTH_PASS, true).unwrap(), 1);
    wait_status(&m, id, Status::Completed, 30).await;
    assert!(m.get(id).unwrap().needs_login.is_none());
    assert_eq!(fake_load(host).map(|x| x.0).as_deref(), Some(sdm_testserver::AUTH_USER), "remembered");

    // A new session (the in-memory login is gone) uses the saved one by itself.
    drop(m);
    let m = manager(&dir.path().join("db2.sqlite"), dir.path(), 4);
    m.set_login_store(sdm_core::manager::LoginStore { load: fake_load, save: fake_save, delete: fake_delete });
    let id = add(&m, s.url("/auth/basic/300000"));
    wait_status(&m, id, Status::Completed, 30).await;
    m.forget_login(host);
    assert!(fake_load(host).is_none());

    // A form download: the body goes with every request.
    let body = base64::engine::general_purpose::STANDARD.encode(sdm_testserver::POST_BODY);
    let f = m
        .add(AddRequest { url: s.url(&format!("/post/{}", MB)), method: Some("POST".into()), body: Some(body), start: true, ..Default::default() })
        .unwrap();
    wait_status(&m, f.id, Status::Completed, 30).await;
    assert_eq!(std::fs::read(m.get(f.id).unwrap().file_path.unwrap()).unwrap(), expected(s.seed(), MB));
    assert!(m.add(AddRequest { url: s.url("/post/10"), method: Some("POST".into()), body: Some("%%%".into()), ..Default::default() }).is_err());
}

/// The hourly download quota stops downloads once used up; they wait in the queue and
/// continue when it allows more.
#[tokio::test(flavor = "multi_thread")]
async fn download_quota_holds_and_releases() {
    let s = Server::start().await;
    let dir = tempfile::tempdir().unwrap();
    let m = manager(&dir.path().join("db.sqlite"), dir.path(), 4);
    let mut st = m.settings();
    st.quota_hour_mb = 1;
    m.set_settings(st.clone()).unwrap();
    let id = add(&m, s.url(&format!("/f/{}?throttle=1500000", 6 * MB)));
    // Held after about 1 MB: back in the queue, not failed.
    let t = std::time::Instant::now();
    while !m.quota_held() {
        assert!(t.elapsed() < Duration::from_secs(20), "quota never reached");
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    wait_status(&m, id, Status::Queued, 10).await;
    let (hour, day) = m.quota_usage();
    assert!(hour >= MB && day >= MB, "{hour} {day}");
    tokio::time::sleep(Duration::from_millis(1500)).await;
    assert_eq!(m.get(id).unwrap().status, Status::Queued, "nothing starts while held");
    // More allowed: it continues from where it stopped and completes.
    st.quota_hour_mb = 0;
    m.set_settings(st).unwrap();
    wait_status(&m, id, Status::Completed, 30).await;
    assert!(!m.quota_held());
    assert_eq!(std::fs::read(m.get(id).unwrap().file_path.unwrap()).unwrap(), expected(s.seed(), 6 * MB));
}

/// A download whose drive isn't there waits for it ("Waiting for X:") instead of failing,
/// and finishes by itself once the drive is back (a `subst` drive here).
#[cfg(windows)]
#[tokio::test(flavor = "multi_thread")]
async fn download_waits_for_its_drive() {
    let Some(letter) = ('P'..='Y').rev().find(|c| !std::path::Path::new(&format!("{c}:\\")).exists()) else {
        eprintln!("skipped: no free drive letter");
        return;
    };
    let drive = format!("{letter}:");
    let subst = |args: &[&str]| std::process::Command::new("subst").args(args).status().map(|s| s.success()).unwrap_or(false);
    let s = Server::start().await;
    let dir = tempfile::tempdir().unwrap();
    let target = dir.path().join("usb");
    std::fs::create_dir_all(&target).unwrap();
    let m = manager(&dir.path().join("db.sqlite"), dir.path(), 4);
    let d = m
        .add(AddRequest { url: s.url(&format!("/f/{}", MB)), dest_dir: Some(format!(r"{drive}\dl")), start: true, ..Default::default() })
        .unwrap();
    // The drive isn't there: queued and waiting, not failed.
    let t = std::time::Instant::now();
    loop {
        let x = m.get(d.id).unwrap();
        assert_ne!(x.status, Status::Failed, "{:?}", x.error);
        if x.status == Status::Queued && x.error.as_deref().is_some_and(|e| e.contains(&drive)) {
            break;
        }
        assert!(t.elapsed() < Duration::from_secs(15), "never waited: {x:?}");
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    // The drive comes back: it starts again and completes. (The guard removes the drive
    // letter again even if the test fails.)
    struct Unsubst(String);
    impl Drop for Unsubst {
        fn drop(&mut self) {
            let _ = std::process::Command::new("subst").args([self.0.as_str(), "/d"]).status();
        }
    }
    assert!(subst(&[&drive, &target.to_string_lossy()]), "subst failed");
    let _guard = Unsubst(drive.clone());
    wait_status(&m, d.id, Status::Completed, 30).await;
    let name = m.get(d.id).unwrap().file_name.unwrap();
    assert_eq!(std::fs::read(target.join("dl").join(name)).unwrap(), expected(s.seed(), MB));
}

/// A download's own speed limit holds it down, survives a restart of the row, and can be
/// lifted while it runs.
#[tokio::test(flavor = "multi_thread")]
async fn per_download_speed_limit() {
    let s = Server::start().await;
    let dir = tempfile::tempdir().unwrap();
    let m = manager(&dir.path().join("db.sqlite"), dir.path(), 4);
    // 1 MiB at 256 KiB/s: about 4 s (the bucket allows a quarter second of burst).
    let t = std::time::Instant::now();
    let d = m.add(AddRequest { url: s.url(&format!("/f/{}", MB)), start: true, speed_limit: Some(256 * 1024), ..Default::default() }).unwrap();
    assert_eq!(d.speed_limit, Some(256 * 1024));
    wait_status(&m, d.id, Status::Completed, 30).await;
    assert!(t.elapsed() >= Duration::from_millis(3200), "too fast for the limit: {:?}", t.elapsed());
    assert_eq!(std::fs::read(m.get(d.id).unwrap().file_path.unwrap()).unwrap(), expected(s.seed(), MB));

    // 8 MiB at 64 KiB/s would take two minutes; lifting the limit lets it finish now.
    let slow = m.add(AddRequest { url: s.url(&format!("/f/{}", 8 * MB)), start: true, speed_limit: Some(64 * 1024), ..Default::default() }).unwrap();
    wait_status(&m, slow.id, Status::Downloading, 10).await;
    tokio::time::sleep(Duration::from_millis(800)).await;
    m.set_download_limit(&[slow.id], None).unwrap();
    assert_eq!(m.get(slow.id).unwrap().speed_limit, None);
    wait_status(&m, slow.id, Status::Completed, 20).await;

    // An unlimited one that gets a limit picks it up while it runs.
    let fast = add(&m, s.url(&format!("/f/{}?throttle=2000000", 16 * MB)));
    wait_status(&m, fast, Status::Downloading, 10).await;
    m.set_download_limit(&[fast], Some(128 * 1024)).unwrap();
    tokio::time::sleep(Duration::from_millis(2500)).await;
    let info = m.get(fast).unwrap();
    assert!(info.status != Status::Completed, "still limited: {info:?}");
    assert_eq!(info.speed_limit, Some(128 * 1024));
}

/// A metered connection with "pause": running downloads wait in the queue and continue
/// when the connection is unmetered again.
#[tokio::test(flavor = "multi_thread")]
async fn metered_connection_pauses_and_releases() {
    use std::sync::atomic::{AtomicBool, Ordering};
    static METERED: AtomicBool = AtomicBool::new(false);
    fn probe() -> Option<sdm_proto::live::NetCost> {
        Some(sdm_proto::live::NetCost { metered: METERED.load(Ordering::SeqCst), ..Default::default() })
    }
    let s = Server::start().await;
    let dir = tempfile::tempdir().unwrap();
    let m = manager(&dir.path().join("db.sqlite"), dir.path(), 4);
    m.set_cost_probe(probe);
    let mut st = m.settings();
    st.metered_action = "pause".into();
    m.set_settings(st).unwrap();
    // Slow enough to still be running when the cost is next read (every 5 s).
    let id = add(&m, s.url(&format!("/f/{}?throttle=400000", 24 * MB)));
    wait_status(&m, id, Status::Downloading, 10).await;
    METERED.store(true, Ordering::SeqCst);
    let t = std::time::Instant::now();
    while !m.metered_held() {
        assert!(t.elapsed() < Duration::from_secs(15), "metered never noticed");
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    wait_status(&m, id, Status::Queued, 10).await;
    assert!(m.status_bar().metered.is_some_and(|x| x.holding));
    METERED.store(false, Ordering::SeqCst);
    wait_status(&m, id, Status::Downloading, 15).await;
    assert!(!m.metered_held() && m.status_bar().metered.is_none());
}

/// Subscriptions were dropped: a database and a backup made while SDM had them still load
/// (what they held about subscriptions is left alone / ignored).
#[test]
fn data_from_when_sdm_had_subscriptions_still_loads() {
    let a = tempfile::tempdir().unwrap();
    let path = a.path().join("db.sqlite");
    {
        let store = Store::open(&path).unwrap();
        store.save_value("subscriptions", &serde_json::json!([{ "id": "s1", "kind": "feed", "url": "https://example.org/feed.xml" }])).unwrap();
        store.save_value("subs.seen.s1", &["k1", "k2"]).unwrap();
    }
    let m = Manager::new(Store::open(&path).unwrap()).unwrap();
    let mut b = serde_json::to_value(m.export_backup()).unwrap();
    // An old backup that lists subscriptions, and one from before they existed.
    b["subscriptions"] = serde_json::json!([{ "name": "Pod", "url": "https://example.org/feed.xml" }]);
    let msg = m.import_backup(serde_json::from_value(b.clone()).unwrap()).unwrap();
    assert!(!msg.contains("subscription"), "{msg}");
    b.as_object_mut().unwrap().remove("subscriptions");
    m.import_backup(serde_json::from_value(b).unwrap()).unwrap();
}

// ---------------------------------------------------------------- review fixes

/// Removing a download with its files leaves a file that another row (in the list or in
/// History) has too, e.g. one downloaded again after the first copy was deleted by hand.
#[tokio::test(flavor = "multi_thread")]
async fn deleting_files_spares_a_file_another_download_has() {
    let s = Server::start().await;
    let tmp = tempfile::tempdir().unwrap();
    let m = silent_manager(tmp.path());
    let url = s.url("/f/3000");
    let first = add(&m, url.clone());
    wait_status(&m, first, Status::Completed, 20).await;
    let path = m.get(first).unwrap().file_path.unwrap();
    std::fs::remove_file(&path).unwrap();
    let second = m.add(AddRequest { url: url.clone(), start: true, on_duplicate: Some("rename".into()), ..Default::default() }).unwrap().id;
    wait_status(&m, second, Status::Completed, 20).await;
    assert_eq!(m.get(second).unwrap().file_path.as_deref(), Some(path.as_str()));
    m.remove(first, true).unwrap();
    assert!(Path::new(&path).is_file(), "the other download's file stays");
    // A History row with the same file as a row in the list.
    assert_eq!(m.archive_finished_before(i64::MAX).unwrap(), 1);
    std::fs::remove_file(&path).unwrap();
    let third = m.add(AddRequest { url, start: true, on_duplicate: Some("rename".into()), ..Default::default() }).unwrap().id;
    wait_status(&m, third, Status::Completed, 20).await;
    assert_eq!(m.get(third).unwrap().file_path.as_deref(), Some(path.as_str()));
    m.remove(second, true).unwrap();
    assert!(Path::new(&path).is_file(), "the list row's file stays");
    m.remove(third, true).unwrap();
    assert!(!Path::new(&path).exists(), "its own file is deleted");
}

/// "Replace" only replaces what is where the new download goes: a download of the same
/// link saved in another folder keeps its row and its file.
#[tokio::test(flavor = "multi_thread")]
async fn replace_leaves_the_same_link_in_another_folder() {
    let s = Server::start().await;
    let tmp = tempfile::tempdir().unwrap();
    let m = silent_manager(tmp.path());
    let other = tmp.path().join("other");
    let url = s.url("/f/2000");
    let first = add(&m, url.clone());
    wait_status(&m, first, Status::Completed, 20).await;
    let first_path = m.get(first).unwrap().file_path.unwrap();
    let d = m
        .add(AddRequest {
            url: url.clone(),
            dest_dir: Some(other.to_string_lossy().into_owned()),
            start: true,
            on_duplicate: Some("overwrite".into()),
            ..Default::default()
        })
        .unwrap();
    wait_status(&m, d.id, Status::Completed, 20).await;
    assert!(m.get(first).is_ok(), "the download in the other folder stays");
    assert!(Path::new(&first_path).is_file());
    assert!(other.join("2000").is_file());
    // Same with the dialog's "Replace".
    let again = capture(&m, &url, Some("ask"));
    m.confirm_with(again.id, None, Some(tmp.path().join("third").to_string_lossy().into_owned()), true, Some("overwrite")).unwrap();
    wait_status(&m, again.id, Status::Completed, 20).await;
    assert!(m.get(first).is_ok() && m.get(d.id).is_ok());
    assert!(Path::new(&first_path).is_file() && other.join("2000").is_file());
}

/// A relative folder given with a download is inside the download folder, never above it.
#[tokio::test(flavor = "multi_thread")]
async fn a_relative_folder_stays_in_the_download_folder() {
    let tmp = tempfile::tempdir().unwrap();
    let m = silent_manager(tmp.path());
    let base = m.settings().download_dir;
    for dir in [r"..\..\Windows", "isos/../../x", "isos"] {
        let d = m.add(AddRequest { url: format!("https://example.com/{}.iso", dir.len()), dest_dir: Some(dir.into()), ..Default::default() }).unwrap();
        assert!(d.dest_dir.starts_with(&base) && !d.dest_dir.contains(".."), "{dir} -> {}", d.dest_dir);
    }
}

/// Rules see a torrent as "Torrents" (the sidebar's name), not "Video".
#[tokio::test(flavor = "multi_thread")]
async fn a_new_torrent_is_in_the_torrents_category() {
    let tmp = tempfile::tempdir().unwrap();
    let m = silent_manager(tmp.path());
    let d = m.add(AddRequest { url: format!("magnet:?xt=urn:btih:{}&dn=x", "ab".repeat(20)), ..Default::default() }).unwrap();
    assert_eq!((d.kind.as_str(), d.category.as_str()), ("torrent", "Torrents"));
}

/// A download's own limit applies after it ran without one: a limiter left from an earlier
/// run isn't mistaken for one in use.
#[tokio::test(flavor = "multi_thread")]
async fn a_new_limit_applies_after_a_run_without_one() {
    let s = Server::start().await;
    let dir = tempfile::tempdir().unwrap();
    let m = manager(&dir.path().join("db.sqlite"), dir.path(), 4);
    let d = m.add(AddRequest { url: s.url(&format!("/f/{}?throttle=2000000", 32 * MB)), start: true, speed_limit: Some(64 * 1024), ..Default::default() }).unwrap();
    wait_status(&m, d.id, Status::Downloading, 10).await;
    m.pause(d.id).unwrap();
    wait_status(&m, d.id, Status::Paused, 10).await;
    m.set_download_limit(&[d.id], None).unwrap();
    m.resume(d.id).unwrap();
    wait_status(&m, d.id, Status::Downloading, 10).await;
    tokio::time::sleep(Duration::from_millis(500)).await;
    m.set_download_limit(&[d.id], Some(64 * 1024)).unwrap();
    tokio::time::sleep(Duration::from_millis(1500)).await;
    let a = m.get(d.id).unwrap().downloaded;
    tokio::time::sleep(Duration::from_millis(2000)).await;
    let b = m.get(d.id).unwrap().downloaded;
    assert!(b.saturating_sub(a) < MB, "limited again: {} bytes in 2 s", b.saturating_sub(a));
}

/// Once shutting down, nothing new starts.
#[tokio::test(flavor = "multi_thread")]
async fn nothing_starts_after_shutdown() {
    let s = Server::start().await;
    let tmp = tempfile::tempdir().unwrap();
    let m = silent_manager(tmp.path());
    m.shutdown().await;
    let id = add(&m, s.url("/f/1000"));
    tokio::time::sleep(Duration::from_millis(1500)).await;
    assert_eq!(m.get(id).unwrap().status, Status::Queued);
    assert_eq!(s.requests(), 0);
}

/// Post-processing reads finished downloads from their own channel: each one arrives
/// exactly once even when the reader is slow and the event broadcast overflows.
#[tokio::test(flavor = "multi_thread")]
async fn every_finish_reaches_the_finished_channel_once() {
    let s = Server::start().await;
    let dir = tempfile::tempdir().unwrap();
    let m = manager(&dir.path().join("db.sqlite"), dir.path(), 8);
    let mut finished = m.take_finished_receiver();
    let mut slow = m.subscribe(); // not read until the end, like a stuck reader
    let n = 24;
    let ids: Vec<i64> = (0..n).map(|i| add(&m, s.url(&format!("/f/{}?cd=many{i}.bin", 20_000 + i)))).collect();
    // Many other events meanwhile: far more than the broadcast keeps.
    for _ in 0..2000 {
        m.broadcast(Event::ShowWindow);
    }
    for &id in &ids {
        wait_status(&m, id, Status::Completed, 30).await;
    }
    // A slow reader: take them one by one, late.
    tokio::time::sleep(Duration::from_millis(300)).await;
    let mut got = Vec::new();
    while let Ok(Some(d)) = tokio::time::timeout(Duration::from_millis(500), finished.recv()).await {
        tokio::time::sleep(Duration::from_millis(5)).await;
        assert_eq!(d.status, Status::Completed);
        got.push(d.id);
    }
    got.sort();
    assert_eq!(got, ids, "each finished download exactly once");
    // The broadcast reader, by contrast, lost events.
    assert!(matches!(slow.try_recv(), Err(tokio::sync::broadcast::error::TryRecvError::Lagged(_))));
}

/// "Locate files…": a paused download whose files the user moved to another folder
/// carries on from where it stopped in the new folder; a finished one is linked up to
/// its new place (Open, Show in folder).
#[tokio::test(flavor = "multi_thread")]
async fn moved_downloads_are_linked_up() {
    let s = Server::start().await;
    let dir = tempfile::tempdir().unwrap();
    let old = dir.path().join("old");
    let new = dir.path().join("new");
    std::fs::create_dir_all(&old).unwrap();
    std::fs::create_dir_all(&new).unwrap();
    let m = manager(&dir.path().join("db.sqlite"), &old, 4);
    let size = 16 * MB;

    // Unfinished: pause, move its partial file and resume state, link up, continue.
    let id = add(&m, s.url(&format!("/f/{size}?cd=moved.bin&throttle={}", 2 * MB)));
    wait_status(&m, id, Status::Downloading, 10).await;
    tokio::time::sleep(Duration::from_millis(1200)).await;
    m.pause(id).unwrap();
    wait_status(&m, id, Status::Paused, 10).await;
    let had = m.get(id).unwrap().downloaded;
    assert!(had > MB && had < size, "{had}");
    let mut moved = 0;
    for f in std::fs::read_dir(&old).unwrap() {
        let f = f.unwrap().path();
        std::fs::rename(&f, new.join(f.file_name().unwrap())).unwrap();
        moved += 1;
    }
    assert!(moved >= 2, "a partial file and its resume state");
    assert!(m.locate_files(id, &old).await.is_err(), "nothing is left in the old folder");
    assert_eq!(m.locate_files(id, &new).await.unwrap(), new);
    let t = std::time::Instant::now();
    let mut least = u64::MAX;
    loop {
        let d = m.get(id).unwrap();
        // (A resumed download reports 0 once, before its state is read.)
        if d.status == Status::Downloading && d.downloaded > 0 {
            least = least.min(d.downloaded);
        }
        if d.status == Status::Completed {
            break;
        }
        assert!(t.elapsed() < Duration::from_secs(40), "{d:?}");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert!(least >= had, "continued from {had}, not from the start (saw {least})");
    let d = m.get(id).unwrap();
    assert_eq!(Path::new(d.file_path.as_deref().unwrap()), new.join("moved.bin"));
    assert_eq!(std::fs::read(new.join("moved.bin")).unwrap(), expected(s.seed(), size));
    assert_eq!(std::fs::read_dir(&old).unwrap().count(), 0, "nothing written to the old folder");

    // Finished: move the file, link the row up.
    let later = dir.path().join("later");
    std::fs::create_dir_all(&later).unwrap();
    std::fs::rename(new.join("moved.bin"), later.join("moved.bin")).unwrap();
    assert_eq!(m.locate_files(id, &later).await.unwrap(), later);
    let d = m.get(id).unwrap();
    assert_eq!(d.status, Status::Completed, "a finished file stays finished");
    assert_eq!(Path::new(d.file_path.as_deref().unwrap()), later.join("moved.bin"));
    assert_eq!(Path::new(&d.dest_dir), later);
    m.shutdown().await;
}

/// "Download again" (F-6.5): a finished download whose file was deleted is fetched again
/// into its folder under its name; refused while the file is still there.
#[tokio::test(flavor = "multi_thread")]
async fn a_deleted_file_is_downloaded_again() {
    let s = Server::start().await;
    let dir = tempfile::tempdir().unwrap();
    let m = manager(&dir.path().join("db.sqlite"), dir.path(), 4);
    let id = add(&m, s.url(&format!("/f/{}?cd=again.bin", MB)));
    wait_status(&m, id, Status::Completed, 30).await;
    let path = m.get(id).unwrap().file_path.unwrap();
    assert!(m.download_again(id).await.is_err(), "refused while the file is there");
    std::fs::remove_file(&path).unwrap();
    m.download_again(id).await.unwrap();
    wait_status(&m, id, Status::Completed, 30).await;
    let d = m.get(id).unwrap();
    assert_eq!(d.file_path.as_deref(), Some(path.as_str()), "same folder, same name");
    assert_eq!(std::fs::read(&path).unwrap(), expected(s.seed(), MB));
    assert!(m.log(id).unwrap().iter().any(|l| l.message.contains("Downloading again")));
}
