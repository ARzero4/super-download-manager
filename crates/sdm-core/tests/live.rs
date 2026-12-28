//! Details-pane and status-bar data (`speed.history`, `connections`, `log`, `headers`,
//! `status.bar`, `speed.set`) against real downloads.

use sdm_core::{Manager, Store};
use sdm_proto::live::{ConnState, LogKind, SpeedLimitChange};
use sdm_proto::{AddRequest, Settings, Status};
use sdm_testserver::Server;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

const MB: u64 = 1024 * 1024;

fn manager(dir: &Path, s: Settings) -> Arc<Manager> {
    let m = Manager::new(Store::open(&dir.join("db.sqlite")).unwrap()).unwrap();
    m.set_settings(Settings { download_dir: dir.to_string_lossy().into_owned(), use_category_folders: false, ..s }).unwrap();
    m.start();
    m
}

async fn wait_status(m: &Manager, id: i64, want: Status, secs: u64) {
    let t = std::time::Instant::now();
    while m.get(id).unwrap().status != want {
        assert!(t.elapsed() < Duration::from_secs(secs), "timeout waiting for {want:?}, still {:?}", m.get(id).unwrap().status);
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

fn kinds(m: &Manager, id: i64) -> Vec<LogKind> {
    m.log(id).unwrap().into_iter().map(|e| e.kind).collect()
}

#[tokio::test(flavor = "multi_thread")]
async fn a_running_download_has_a_chart_connections_headers_and_a_log() {
    let s = Server::start().await;
    let dir = tempfile::tempdir().unwrap();
    let m = manager(dir.path(), Settings { max_connections: 2, ..Settings::default() });
    // Two connections at 1 MB/s each: about four seconds.
    let url = s.url(&format!("/f/{}?cd=live.bin&throttle={}", 8 * MB, MB));
    let id = m.add(AddRequest { url, start: true, ..Default::default() }).unwrap().id;
    wait_status(&m, id, Status::Downloading, 10).await;

    // A couple of seconds in: samples once a second, some of them moving.
    tokio::time::sleep(Duration::from_millis(2600)).await;
    let h = m.speed_history(Some(id)).unwrap();
    assert_eq!(h.interval_ms, 1000);
    assert!((2..=4).contains(&h.samples.len()), "{h:?}");
    assert!(h.peak() > 0, "{h:?}");
    let total = m.speed_history(None).unwrap();
    assert!(total.samples.len() >= h.samples.len() && total.peak() > 0, "{total:?}");

    // Connections: the first call has no rates yet, the next one does.
    let first = m.connections(id).unwrap();
    assert!(!first.is_empty());
    assert!(first.iter().all(|c| c.host == "127.0.0.1" && c.speed == 0 && c.start < c.end));
    assert_eq!(first.iter().map(|c| c.index).collect::<Vec<_>>(), (1..=first.len() as u32).collect::<Vec<_>>());
    tokio::time::sleep(Duration::from_millis(600)).await;
    let next = m.connections(id).unwrap();
    assert!(next.iter().any(|c| c.state == ConnState::Active && c.speed > 0), "{next:?}");
    // Calls too close together keep the previous rates instead of measuring noise.
    let again = m.connections(id).unwrap();
    assert_eq!(next.iter().map(|c| c.speed).collect::<Vec<_>>(), again.iter().map(|c| c.speed).collect::<Vec<_>>());

    let headers = m.headers(id).unwrap();
    assert!(headers.response.iter().any(|(k, v)| k == "Content-Length" && *v == (8 * MB).to_string()), "{headers:?}");
    assert!(headers.response.iter().any(|(k, v)| k == "Accept-Ranges" && v == "bytes"), "{headers:?}");

    wait_status(&m, id, Status::Completed, 30).await;
    assert_eq!(kinds(&m, id), [LogKind::Added, LogKind::Started, LogKind::Connected, LogKind::Completed]);
    let done = m.log(id).unwrap().pop().unwrap();
    assert!(done.message.starts_with("Completed: 8.0 MB in "), "{}", done.message);
    // Finished: the table shows every part done, with no rates.
    assert!(m.connections(id).unwrap_or_default().iter().all(|c| c.speed == 0));
}

#[tokio::test(flavor = "multi_thread")]
async fn failures_pauses_and_retries_are_logged() {
    let s = Server::start().await;
    let dir = tempfile::tempdir().unwrap();
    let m = manager(dir.path(), Settings::default());
    let bad = format!("sha1:{}", "0".repeat(40));
    let id = m.add(AddRequest { url: s.url("/f/100000?cd=c.bin"), checksum: Some(bad), start: true, ..Default::default() }).unwrap().id;
    wait_status(&m, id, Status::Failed, 20).await;
    let log = m.log(id).unwrap();
    let failed = log.last().unwrap();
    assert_eq!(failed.kind, LogKind::Failed);
    assert!(failed.error && failed.message.contains("SHA-1 mismatch"), "{failed:?}");
    m.resume(id).unwrap();
    wait_status(&m, id, Status::Failed, 20).await;
    let k = kinds(&m, id);
    assert!(k.contains(&LogKind::Retried) && k.iter().filter(|k| **k == LogKind::Failed).count() == 2, "{k:?}");

    // Paused by the user while running.
    let slow = m.add(AddRequest { url: s.url(&format!("/f/{}?cd=p.bin&throttle={}", 4 * MB, 256 * 1024)), start: true, ..Default::default() }).unwrap().id;
    wait_status(&m, slow, Status::Downloading, 10).await;
    tokio::time::sleep(Duration::from_millis(1500)).await;
    m.pause(slow).unwrap();
    wait_status(&m, slow, Status::Paused, 10).await;
    assert_eq!(*kinds(&m, slow).last().unwrap(), LogKind::Paused);
    // A stopped download's chart runs on with zeros rather than ending.
    tokio::time::sleep(Duration::from_millis(1100)).await;
    let h = m.speed_history(Some(slow)).unwrap();
    assert_eq!(*h.samples.last().unwrap(), 0, "{h:?}");

    // Unknown downloads are an error, not an empty answer.
    assert!(m.log(9999).is_err() && m.speed_history(Some(9999)).is_err() && m.connections(9999).is_err());
}

fn roomy(_: &Path) -> Option<u64> {
    Some(123 * MB)
}

#[tokio::test(flavor = "multi_thread")]
async fn status_bar_reflects_settings_and_speed_set_changes_only_the_limit() {
    let dir = tempfile::tempdir().unwrap();
    let m = manager(dir.path(), Settings::default());
    m.set_free_space_probe(roomy);
    let bar = m.status_bar();
    assert_eq!((bar.active, bar.total, bar.speed), (0, 0, 0));
    assert_eq!(bar.speed_limit.effective, 0);
    assert!(bar.quota.is_none() && bar.adapter.is_none() && bar.remote.is_none() && bar.schedule.is_none());
    assert_eq!(bar.free_space, Some(123 * MB));
    assert_eq!(bar.download_dir, dir.path().to_string_lossy());

    let mut s = m.settings();
    s.quota_day_mb = 500;
    s.bind_adapter = Some("SDM Test VPN".into());
    s.web_enabled = true;
    s.schedule_enabled = true;
    s.schedule_start = "01:00".into();
    s.schedule_days = 0x7f;
    m.set_settings(s).unwrap();
    let bar = m.status_bar();
    let q = bar.quota.unwrap();
    assert_eq!((q.day_limit, q.hour_limit, q.held), (500 * MB, 0, false));
    // No adapter probe in tests: the adapter reads as down, and nothing is held yet.
    let a = bar.adapter.unwrap();
    assert_eq!((a.name.as_str(), a.up, a.kill_switch, a.holding), ("SDM Test VPN", false, true, false));
    assert_eq!(bar.remote.unwrap().port, 4180);
    let sch = bar.schedule.unwrap();
    let now = chrono::Utc::now().timestamp_millis();
    let next = sch.next_start.unwrap();
    assert!(next > now && next <= now + 25 * 3600 * 1000, "{sch:?}");
    assert_eq!(sch.next_stop, None, "no stop time set");

    // speed.set: one field at a time, the rest of the settings untouched.
    let l = m.set_speed_limit(SpeedLimitChange { limit: Some(5 * MB), ..Default::default() }).unwrap();
    assert_eq!((l.limit, l.effective, l.alt), (5 * MB, 5 * MB, false));
    let l = m.set_speed_limit(SpeedLimitChange { alt: Some(true), alt_limit: Some(MB), ..Default::default() }).unwrap();
    assert_eq!((l.limit, l.alt_limit, l.effective), (5 * MB, MB, MB));
    assert_eq!(m.status_bar().speed_limit, l);
    let saved = m.settings();
    assert!(saved.alt_speed && saved.web_enabled && saved.quota_day_mb == 500);
}
