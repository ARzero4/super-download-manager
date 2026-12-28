//! Proxy modes (5.15): per-URL lookups through the injected resolver.

use parking_lot::Mutex;
use sdm_core::manager::ProxyDecision;
use sdm_core::{Manager, Store};
use sdm_proto::{AddRequest, Settings, SiteProfile, Status};
use sdm_testserver::{Server, expected};
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

/// The "proxy" the fake resolver names, and the PAC argument of each lookup.
static PROXY: Mutex<String> = Mutex::new(String::new());
static LOOKUPS: Mutex<Vec<(String, Option<String>)>> = Mutex::new(Vec::new());

/// Sends `*.pacproxied.invalid` through `PROXY`, everything else direct.
fn fake_resolver(url: &str, pac: Option<&str>) -> ProxyDecision {
    LOOKUPS.lock().push((url.to_string(), pac.map(str::to_string)));
    if url.contains(".pacproxied.invalid") {
        ProxyDecision::Proxies(vec![PROXY.lock().clone(), "http://127.0.0.1:9".into()])
    } else {
        ProxyDecision::Direct
    }
}

fn manager(dir: &Path) -> Arc<Manager> {
    let m = Manager::new(Store::open(&dir.join("db.sqlite")).unwrap()).unwrap();
    m.set_settings(Settings {
        download_dir: dir.to_string_lossy().into_owned(),
        use_category_folders: false,
        ask_before_download: false,
        ..Settings::default()
    })
    .unwrap();
    m.start();
    m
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

fn start(m: &Manager, url: &str) -> i64 {
    m.add(AddRequest { url: url.into(), start: true, ..Default::default() }).unwrap().id
}

fn set(m: &Manager, f: impl FnOnce(&mut Settings)) {
    let mut s = m.settings();
    f(&mut s);
    m.set_settings(s).unwrap();
}

#[tokio::test(flavor = "multi_thread")]
async fn downloads_follow_the_proxy_the_resolver_names() {
    // The proxy is a second test server (it answers `GET http://host/path` by path); the
    // site doesn't resolve, so a download only succeeds through the proxy.
    let proxy = Server::start().await;
    *PROXY.lock() = proxy.url("");
    let tmp = tempfile::tempdir().unwrap();
    let m = manager(tmp.path());
    assert_eq!(m.settings().proxy_mode, "auto");
    m.set_proxy_resolver(fake_resolver);

    // "auto": the resolver follows Windows (no PAC URL given).
    let id = start(&m, "http://dl.pacproxied.invalid/f/200000?cd=auto.bin");
    wait_status(&m, id, Status::Completed, 30).await;
    assert_eq!(std::fs::read(m.get(id).unwrap().file_path.unwrap()).unwrap(), expected(proxy.seed(), 200_000));
    assert!(proxy.requests() >= 1);
    assert!(LOOKUPS.lock().iter().any(|(u, pac)| u.contains("dl.pacproxied.invalid") && pac.is_none()));

    // "pac": the resolver gets the PAC script's URL.
    set(&m, |s| {
        s.proxy_mode = "pac".into();
        s.proxy_pac_url = Some("http://wpad.corp.invalid/proxy.pac".into());
    });
    let id = start(&m, "http://dl.pacproxied.invalid/f/100000?cd=pac.bin");
    wait_status(&m, id, Status::Completed, 30).await;
    assert!(LOOKUPS.lock().iter().any(|(_, pac)| pac.as_deref() == Some("http://wpad.corp.invalid/proxy.pac")));

    // A site profile set to "direct" wins over the lookup.
    m.set_profiles(vec![SiteProfile { site: "pacproxied.invalid".into(), proxy: Some("direct".into()), ..Default::default() }])
        .unwrap();
    let id = start(&m, "http://dl.pacproxied.invalid/f/1000?cd=profile.bin");
    wait_status(&m, id, Status::Failed, 30).await;
    m.set_profiles(vec![]).unwrap();

    // "none": no lookup at all.
    set(&m, |s| s.proxy_mode = "none".into());
    let before = LOOKUPS.lock().len();
    let id = start(&m, "http://dl.pacproxied.invalid/f/1000?cd=none.bin");
    wait_status(&m, id, Status::Failed, 30).await;
    assert_eq!(LOOKUPS.lock().len(), before);

    // Settings from before proxy modes: a manual proxy means "manual".
    set(&m, |s| {
        s.proxy_mode = String::new();
        s.proxy = Some(proxy.url(""));
    });
    assert_eq!(m.settings().proxy_mode, "manual");
    let id = start(&m, "http://other.invalid/f/50000?cd=manual.bin");
    wait_status(&m, id, Status::Completed, 30).await;
    assert_eq!(LOOKUPS.lock().len(), before);
}
