//! The live-data, status-bar, flyout and notification RPCs over a real pipe, decoded into
//! the `sdm_proto::live` types the UI uses.

use super::*;
use sdm_core::Store;
use sdm_ipc::{Client, IpcError, Listener};
use sdm_proto::Status;
use sdm_proto::live::{Connection, HeadersInfo, LogEntry, LogKind, SpeedHistory, SpeedLimit, StatusBar};
use std::time::Duration;

struct Env {
    c: Client,
    service: Arc<Service>,
    m: Arc<Manager>,
    _dir: tempfile::TempDir,
}

async fn start() -> Env {
    let dir = tempfile::tempdir().unwrap();
    let m = Manager::new(Store::open(&dir.path().join("db.sqlite")).unwrap()).unwrap();
    m.set_settings(Settings { download_dir: dir.path().to_string_lossy().into_owned(), use_category_folders: false, ..Settings::default() }).unwrap();
    m.start();
    let (quit, _) = tokio::sync::mpsc::unbounded_channel();
    let service = Arc::new(Service::new(m.clone(), quit));
    service.headless.store(true, std::sync::atomic::Ordering::Relaxed); // never launch sdm-ui
    let nanos = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos();
    let name = format!(r"\\.\pipe\sdm.rpctest.{}.{nanos}", std::process::id());
    tokio::spawn(sdm_ipc::serve(Listener::bind(&name).unwrap(), service.clone()));
    let c = Client::connect_to(&name).await.unwrap();
    Env { c, service, m, _dir: dir }
}

impl Env {
    async fn call<T: serde::de::DeserializeOwned>(&self, method: &str, params: Value) -> T {
        self.c.call(method, params).await.unwrap_or_else(|e| panic!("{method}: {e}"))
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn live_details_round_trip() {
    let s = sdm_testserver::Server::start().await;
    let e = start().await;
    // Long enough (16 s at 1 MiB/s) to still be running, with its resume state on disk,
    // when the headers are read under a loaded machine.
    let url = s.url(&format!("/f/{}?cd=rpc.bin&throttle={}", 16 << 20, 1 << 20));
    let d: sdm_proto::DownloadInfo = e.call("add", json!({ "url": url })).await;
    let t = Instant::now();
    while e.m.get(d.id).unwrap().status != Status::Downloading {
        assert!(t.elapsed() < Duration::from_secs(10));
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    tokio::time::sleep(Duration::from_millis(1300)).await;

    let h: SpeedHistory = e.call("speed.history", json!({ "id": d.id })).await;
    assert_eq!(h.interval_ms, 1000);
    assert!(!h.samples.is_empty(), "{h:?}");
    let total: SpeedHistory = e.call("speed.history", Value::Null).await;
    assert!(!total.samples.is_empty());
    let conns: Vec<Connection> = e.call("connections", json!({ "id": d.id })).await;
    assert!(!conns.is_empty() && conns[0].host == "127.0.0.1", "{conns:?}");
    let log: Vec<LogEntry> = e.call("log", json!({ "id": d.id })).await;
    assert_eq!(log[0].kind, LogKind::Added);
    assert!(log.iter().any(|l| l.kind == LogKind::Started), "{log:?}");
    // The response side comes from the resume state, saved every 2 s.
    let t = Instant::now();
    loop {
        let headers: HeadersInfo = e.call("headers", json!({ "id": d.id })).await;
        if headers.response.iter().any(|(k, _)| k == "Content-Length") {
            break;
        }
        assert!(t.elapsed() < Duration::from_secs(5), "{headers:?}");
        tokio::time::sleep(Duration::from_millis(200)).await;
    }

    // Errors come back as JSON-RPC errors.
    match e.c.call::<Value>("log", json!({ "id": 424242 })).await {
        Err(IpcError::Rpc { code, .. }) => assert_eq!(code, NOT_FOUND),
        other => panic!("{other:?}"),
    }
    match e.c.call::<Value>("connections", Value::Null).await {
        Err(IpcError::Rpc { code, .. }) => assert_eq!(code, INVALID_PARAMS),
        other => panic!("{other:?}"),
    }
    // Not a torrent: a clear error, not a hang.
    assert!(e.c.call::<Value>("torrent.peers", json!({ "id": d.id })).await.is_err());
}

#[tokio::test(flavor = "multi_thread")]
async fn status_bar_and_speed_set_round_trip() {
    let e = start().await;
    let bar: StatusBar = e.call("status.bar", Value::Null).await;
    assert_eq!((bar.active, bar.total, bar.speed_limit.effective), (0, 0, 0));
    let mut ev = e.m.subscribe();
    let l: SpeedLimit = e.call("speed.set", json!({ "limit": 2048 })).await;
    assert_eq!((l.limit, l.effective), (2048, 2048));
    // Clients learn about it like any settings change.
    let changed = tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            if let Ok(Event::SettingsChanged { settings }) = ev.recv().await {
                return settings;
            }
        }
    })
    .await
    .unwrap();
    assert_eq!(changed.global_speed_limit, 2048);
    let l: SpeedLimit = e.call("speed.set", json!({ "alt": true, "alt_limit": 1024 })).await;
    assert_eq!((l.limit, l.alt_limit, l.alt, l.effective), (2048, 1024, true, 1024));
    let bar: StatusBar = e.call("status.bar", Value::Null).await;
    assert_eq!(bar.speed_limit, l);
    let s: Settings = e.call("settings.get", Value::Null).await;
    assert!(s.alt_speed && s.alt_speed_limit == 1024);
    match e.c.call::<Value>("speed.set", json!({ "limit": "fast" })).await {
        Err(IpcError::Rpc { code, .. }) => assert_eq!(code, INVALID_PARAMS),
        other => panic!("{other:?}"),
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn tray_click_asks_for_the_flyout_once() {
    let e = start().await;
    // No tray icon in tests (or with --headless).
    let r: Option<TrayAnchor> = e.call("tray.rect", Value::Null).await;
    assert_eq!(r, None);
    let anchor = TrayAnchor { icon: sdm_proto::live::ScreenRect { x: 1800, y: 1040, width: 24, height: 40 }, work_area: None };
    e.service.set_tray_anchor(Some(anchor));
    assert_eq!(e.call::<Option<TrayAnchor>>("tray.rect", Value::Null).await, Some(anchor));

    let mut ev = e.m.subscribe();
    e.service.show_flyout();
    assert!(matches!(ev.recv().await, Ok(Event::ShowWindow)));
    let t: ShowTarget = e.call("ui.show_target", Value::Null).await;
    assert_eq!(t, ShowTarget { flyout: true, anchor: Some(anchor) });
    // Used up: the next ShowWindow (e.g. from a captured link) is for the main window.
    assert_eq!(e.call::<ShowTarget>("ui.show_target", Value::Null).await, ShowTarget::default());
    // A second `sdm-ui --flyout` passes the request on through show_window.
    let _: Value = e.call("show_window", json!({ "flyout": true })).await;
    assert!(e.call::<ShowTarget>("ui.show_target", Value::Null).await.flyout);
    let _: Value = e.call("show_window", Value::Null).await;
    assert!(!e.call::<ShowTarget>("ui.show_target", Value::Null).await.flyout);
}

#[tokio::test(flavor = "multi_thread")]
async fn notification_retry_button_restarts_a_failed_download() {
    let s = sdm_testserver::Server::start().await;
    let e = start().await;
    let bad = format!("sha1:{}", "0".repeat(40));
    let d = e.m.add(AddRequest { url: s.url("/f/1000?cd=t.bin"), checksum: Some(bad), start: true, ..Default::default() }).unwrap();
    let t = Instant::now();
    while e.m.get(d.id).unwrap().status != Status::Failed {
        assert!(t.elapsed() < Duration::from_secs(20));
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    let mut ev = e.m.subscribe();
    let retry = e.service.toasts.uri(ToastAction::Retry(d.id));
    let _: Value = e.call("toast.activate", json!({ "uri": retry })).await;
    assert!(e.m.log(d.id).unwrap().iter().any(|l| l.kind == LogKind::Retried));
    assert_ne!(e.m.get(d.id).unwrap().status, Status::Failed);
    // A token this service never gave out (an old toast after a restart) opens the window.
    let _: Value = e.call("toast.activate", json!({ "uri": "sdm-toast:00112233445566778899aabbccddeeff" })).await;
    let shown = tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            if let Ok(Event::ShowWindow) = ev.recv().await {
                return;
            }
        }
    })
    .await;
    assert!(shown.is_ok(), "no ShowWindow for an unknown token");
}

/// The Add dialog lists a stream's qualities before the link is added: `media.choices`
/// with a `url` (no download is made).
#[tokio::test(flavor = "multi_thread")]
async fn media_choices_for_a_link_not_added_yet() {
    let s = sdm_testserver::Server::start().await;
    let e = start().await;
    let ch: sdm_proto::MediaChoices = e.call("media.choices", json!({ "url": s.url("/hls/plain/master.m3u8") })).await;
    let keys: Vec<&str> = ch.choices.iter().map(|c| c.key.as_str()).collect();
    assert!(keys.contains(&"h720") && keys.contains(&"h360"), "{ch:?}");
    assert!(e.m.list().is_empty(), "nothing was added");
    // A held download still answers by id; neither: a parameter error.
    match e.c.call::<Value>("media.choices", Value::Null).await {
        Err(IpcError::Rpc { code, .. }) => assert_eq!(code, INVALID_PARAMS),
        other => panic!("{other:?}"),
    }
}

/// `settings.update` changes only the fields it is given and returns all settings; an
/// unknown field or a wrong type is refused (naming it) and changes nothing.
#[tokio::test(flavor = "multi_thread")]
async fn settings_update_changes_only_the_given_fields() {
    let e = start().await;
    let before = e.m.settings();
    let mut ev = e.m.subscribe();
    let s: Settings = e.call("settings.update", json!({ "global_speed_limit": 2048, "notify_on_complete": !before.notify_on_complete })).await;
    assert_eq!(s.global_speed_limit, 2048);
    assert_eq!(s.notify_on_complete, !before.notify_on_complete);
    let expect = Settings { global_speed_limit: 2048, notify_on_complete: !before.notify_on_complete, ..before.clone() };
    assert_eq!(s, expect, "nothing else changed");
    assert_eq!(e.m.settings(), expect);
    let t = Instant::now();
    loop {
        if let Ok(Event::SettingsChanged { settings }) = ev.try_recv() {
            assert_eq!(settings.global_speed_limit, 2048);
            break;
        }
        assert!(t.elapsed() < Duration::from_secs(5), "no SettingsChanged");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    // Checked and normalized like settings.set.
    let s: Settings = e.call("settings.update", json!({ "max_connections": 500 })).await;
    assert_eq!(s.max_connections, 32);
    assert_eq!(s.global_speed_limit, 2048, "an earlier update is kept");
    // Nothing to change: the settings as they are.
    let same: Settings = e.call("settings.update", json!({})).await;
    assert_eq!(same, e.m.settings());

    let refused = |r: Result<Value, IpcError>| match r {
        Err(IpcError::Rpc { code, message }) => {
            assert_eq!(code, INVALID_PARAMS, "{message}");
            message
        }
        other => panic!("not refused: {other:?}"),
    };
    let msg = refused(e.c.call::<Value>("settings.update", json!({ "max_connections": 4, "no_such_setting": 1, "other_bad": true })).await);
    assert!(msg.contains("no_such_setting") && msg.contains("other_bad"), "{msg}");
    let msg = refused(e.c.call::<Value>("settings.update", json!({ "max_connections": 4, "global_speed_limit": "fast" })).await);
    assert!(msg.contains("global_speed_limit"), "{msg}");
    refused(e.c.call::<Value>("settings.update", json!([1, 2])).await);
    let now = e.m.settings();
    assert_eq!((now.max_connections, now.global_speed_limit), (32, 2048), "a refused update changes nothing");
    // settings.set is unchanged: the whole object.
    let full: Settings = e.call("settings.set", serde_json::to_value(Settings { max_connections: 6, ..now.clone() }).unwrap()).await;
    assert_eq!(full.max_connections, 6);
}
