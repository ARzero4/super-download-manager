//! The web server against a real `Manager` and the service's own RPC dispatch.

use super::*;
use reqwest::header::{CONTENT_TYPE as CT, HeaderName};
use sdm_core::{Manager, Store};
use sdm_proto::Status;
use sdm_testserver::{Server, expected};
use serde_json::json;
use tokio::sync::mpsc::UnboundedReceiver;

struct Env {
    base: String,
    token: String,
    m: Arc<Manager>,
    http: reqwest::Client,
    dir: tempfile::TempDir,
}

async fn start() -> Env {
    let dir = tempfile::tempdir().unwrap();
    let m = Manager::new(Store::open(&dir.path().join("db.sqlite")).unwrap()).unwrap();
    let token = new_token();
    m.set_settings(Settings {
        download_dir: dir.path().to_string_lossy().into_owned(),
        use_category_folders: false,
        web_token: token.clone(),
        ..Settings::default()
    })
    .unwrap();
    m.start();
    let (quit, _) = tokio::sync::mpsc::unbounded_channel();
    let service = Arc::new(Service::new(m.clone(), quit));
    service.headless.store(true, std::sync::atomic::Ordering::Relaxed); // never launch sdm-ui
    let l = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", l.local_addr().unwrap());
    tokio::spawn(serve(l, Web::new(service)));
    let http = reqwest::Client::builder().no_proxy().build().unwrap();
    Env { base, token, m, http, dir }
}

impl Env {
    fn post(&self, path: &str, body: Value) -> reqwest::RequestBuilder {
        self.http.post(format!("{}{path}", self.base)).header(CT, "application/json").body(body.to_string())
    }

    fn call(&self, method: &str, params: Value) -> reqwest::RequestBuilder {
        self.post("/rpc", json!({ "jsonrpc": "2.0", "id": 1, "method": method, "params": params }))
    }

    /// An authorized call that must succeed; returns `result`.
    async fn ok(&self, method: &str, params: Value) -> Value {
        let r = self.call(method, params).bearer_auth(&self.token).send().await.unwrap();
        assert_eq!(r.status(), 200, "{method}");
        let v: Value = serde_json::from_slice(&r.bytes().await.unwrap()).unwrap();
        assert!(v.get("error").is_none(), "{method}: {v}");
        v["result"].clone()
    }
}

async fn json_of(r: reqwest::Response) -> Value {
    serde_json::from_slice(&r.bytes().await.unwrap()).unwrap()
}

/// Read `GET /events` into a channel of parsed events.
async fn events(r: reqwest::Response) -> UnboundedReceiver<Value> {
    assert_eq!(r.status(), 200);
    assert_eq!(r.headers()[CT], "text/event-stream");
    let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
    let mut r = r;
    tokio::spawn(async move {
        let mut buf = String::new();
        while let Ok(Some(chunk)) = r.chunk().await {
            buf.push_str(&String::from_utf8_lossy(&chunk));
            while let Some(i) = buf.find("\n\n") {
                let block: String = buf.drain(..i + 2).collect();
                for line in block.lines() {
                    if let Some(d) = line.strip_prefix("data: ") {
                        let _ = tx.send(serde_json::from_str::<Value>(d).unwrap());
                    }
                }
            }
        }
    });
    rx
}

async fn next_matching(rx: &mut UnboundedReceiver<Value>, secs: u64, f: impl Fn(&Value) -> bool) -> Value {
    tokio::time::timeout(Duration::from_secs(secs), async {
        loop {
            let v = rx.recv().await.expect("event stream ended");
            if f(&v) {
                return v;
            }
        }
    })
    .await
    .expect("timed out waiting for an event")
}

#[tokio::test(flavor = "multi_thread")]
async fn page_is_public_but_everything_else_needs_the_token() {
    let e = start().await;
    let page = e.http.get(format!("{}/", e.base)).send().await.unwrap();
    assert_eq!(page.status(), 200);
    let h = page.headers();
    assert_eq!(h["cache-control"], "no-store");
    assert_eq!(h["x-content-type-options"], "nosniff");
    assert!(h["content-security-policy"].to_str().unwrap().contains("script-src 'self'"));
    assert!(page.text().await.unwrap().contains("app.js"));
    let js = e.http.get(format!("{}/app.js", e.base)).send().await.unwrap();
    assert_eq!(js.headers()[CT], "text/javascript; charset=utf-8");

    let r = e.call("list", Value::Null).send().await.unwrap();
    assert_eq!(r.status(), 401);
    assert_eq!(r.headers()["cache-control"], "no-store");
    let r = e.call("list", Value::Null).bearer_auth("0".repeat(32)).send().await.unwrap();
    assert_eq!(r.status(), 401);
    let r = e.http.get(format!("{}/events", e.base)).send().await.unwrap();
    assert_eq!(r.status(), 401);
    let r = e.http.get(format!("{}/events", e.base)).header("cookie", "sdm_session=forged").send().await.unwrap();
    assert_eq!(r.status(), 401);
    let r = e.http.get(format!("{}/nope", e.base)).send().await.unwrap();
    assert_eq!(r.status(), 404);
    let r = e.http.get(format!("{}/rpc", e.base)).send().await.unwrap();
    assert_eq!(r.status(), 405);
}

#[tokio::test(flavor = "multi_thread")]
async fn add_batch_downloads_and_events_stream_progress() {
    const SIZE: u64 = 2 * 1024 * 1024;
    let s = Server::start().await;
    let e = start().await;
    let mut ev = events(e.http.get(format!("{}/events", e.base)).bearer_auth(&e.token).send().await.unwrap()).await;

    assert_eq!(e.ok("list", Value::Null).await, json!([]));
    let added = e.ok("add_batch", json!([{ "url": s.url(&format!("/f/{SIZE}?cd=web.bin")), "source": "web" }])).await;
    let id = added["added"][0]["id"].as_i64().unwrap();
    assert_eq!(added["failed"], json!([]));

    next_matching(&mut ev, 10, |v| v["type"] == "added" && v["download"]["id"] == id).await;
    let done = next_matching(&mut ev, 30, |v| v["type"] == "finished" && v["download"]["id"] == id).await;
    assert_eq!(done["download"]["status"], "completed");
    let path = done["download"]["file_path"].as_str().unwrap().to_string();
    assert!(path.ends_with("web.bin"));
    assert!(path.starts_with(&*e.dir.path().to_string_lossy()));
    assert_eq!(std::fs::read(&path).unwrap(), expected(s.seed(), SIZE));
    assert_eq!(e.m.get(id).unwrap().status, Status::Completed);

    let list = e.ok("list", Value::Null).await;
    assert_eq!(list.as_array().unwrap().len(), 1);
    let found = e.ok("history.search", json!({ "query": "web.bin" })).await;
    assert_eq!(found[0]["id"], id);

    // Settings reach web clients without secrets.
    let mut st = e.m.settings();
    st.global_speed_limit = 4096;
    st.archive_passwords = vec!["hunter2".into()];
    e.m.set_settings(st).unwrap();
    let changed = next_matching(&mut ev, 10, |v| v["type"] == "settings_changed").await;
    assert_eq!(changed["settings"]["global_speed_limit"], 4096);
    for k in HIDDEN {
        assert!(changed["settings"].get(*k).is_none(), "{k} leaked over SSE");
    }
    let got = e.ok("settings.get", Value::Null).await;
    assert_eq!(got["global_speed_limit"], 4096);
    assert!(got.get("web_token").is_none() && got.get("archive_passwords").is_none());
    assert!(!got.to_string().contains(&e.token));
}

#[tokio::test(flavor = "multi_thread")]
async fn unsafe_methods_are_refused() {
    let e = start().await;
    for (method, _) in REFUSED {
        assert!(!ALLOWED.contains(method), "{method} is both allowed and refused");
        let r = e.call(method, json!({ "id": 1 })).bearer_auth(&e.token).send().await.unwrap();
        assert_eq!(r.status(), 403, "{method}");
        let v = json_of(r).await;
        assert_eq!(v["error"]["code"], NOT_ALLOWED, "{method}");
    }
    // Not listed anywhere: refused too.
    let r = e.call("something.new", Value::Null).bearer_auth(&e.token).send().await.unwrap();
    assert_eq!(r.status(), 403);

    // Allowed methods with parameters that would reach outside the download folder.
    let bad = [
        json!({ "url": "https://example.invalid/a.zip", "dest_dir": "C:\\Windows" }),
        json!({ "url": "https://example.invalid/a.zip", "file_name": "..\\..\\a.exe" }),
        json!({ "url": "https://example.invalid/a.zip", "post": [{ "do": "run", "program": "cmd.exe" }] }),
        json!({ "url": "https://example.invalid/a.zip", "post": [{ "do": "open" }] }),
        json!({ "url": "https://example.invalid/a.zip", "post": [{ "do": "move", "folder": "C:\\Users\\Public" }] }),
        json!({ "url": "https://example.invalid/a.zip", "post": [{ "do": "copy", "folder": "../up" }] }),
        json!({ "url": "https://example.invalid/a.zip", "on_duplicate": "overwrite" }),
        json!({ "url": "https://example.invalid/a.zip", "on_duplicate": " Overwrite " }),
    ];
    for b in bad {
        let r = e.call("add", b.clone()).bearer_auth(&e.token).send().await.unwrap();
        assert_eq!(r.status(), 403, "{b}");
        let r = e.call("add_batch", json!([b])).bearer_auth(&e.token).send().await.unwrap();
        assert_eq!(r.status(), 403);
    }
    assert_eq!(e.ok("list", Value::Null).await, json!([]));
    let r = e.call("confirm", json!({ "id": 1, "dest_dir": "C:\\" })).bearer_auth(&e.token).send().await.unwrap();
    assert_eq!(r.status(), 403);
    let r = e.call("confirm", json!({ "id": 1, "on_duplicate": "overwrite" })).bearer_auth(&e.token).send().await.unwrap();
    assert_eq!(r.status(), 403);
    // A harmless action is fine.
    let ok = e.ok("add", json!({ "url": "https://example.invalid/b.zip", "start": false, "post": [{ "do": "move", "folder": "Sorted/zips" }] })).await;
    assert_eq!(ok["status"], "paused");
}

#[test]
fn settings_set_keeps_protected_fields() {
    let current = Settings { web_token: "secret".into(), allowed_programs: vec!["C:\\a.exe".into()], ..Settings::default() };
    let mut sent = serde_json::to_value(Settings::default()).unwrap();
    sent["global_speed_limit"] = json!(1024);
    sent["download_dir"] = json!("C:\\Windows\\Startup");
    sent["allowed_programs"] = json!(["C:\\Windows\\System32\\cmd.exe"]);
    sent["web_bind"] = json!("0.0.0.0");
    sent["start_with_windows"] = json!(true);
    sent["update_feed_url"] = json!("https://attacker.invalid/feed.json");
    sent["update_auto"] = json!(false);
    sent["watch_folders"] = json!(["C:\\Users\\Public\\Documents"]);
    sent["finish_action"] = json!("shutdown");
    sent["proxy"] = json!("http://attacker.invalid:8080");
    sent["proxy_mode"] = json!("manual");
    sent["bind_adapter"] = json!("evil");
    sent["torrent_port"] = json!(6881);
    sent["delete_archive_after_extract"] = json!(true);
    sent["max_active_downloads"] = json!(7);
    sent["some_future_field"] = json!(true);
    sent.as_object_mut().unwrap().remove("web_token");
    let out: Settings = serde_json::from_value(web_params("settings.set", sent, &current).unwrap()).unwrap();
    assert_eq!(out.global_speed_limit, 1024);
    assert_eq!(out.max_active_downloads, 7);
    let def = Settings::default();
    assert_eq!(out.update_feed_url, def.update_feed_url);
    assert_eq!(out.update_auto, def.update_auto);
    assert_eq!(out.watch_folders, def.watch_folders);
    assert_eq!(out.finish_action, def.finish_action);
    assert_eq!((out.proxy.clone(), out.proxy_mode.clone()), (def.proxy.clone(), def.proxy_mode.clone()));
    assert_eq!(out.bind_adapter, def.bind_adapter);
    assert_eq!(out.torrent_port, def.torrent_port);
    assert_eq!(out.delete_archive_after_extract, def.delete_archive_after_extract);
    // Every web-settable name is a real setting.
    let names = serde_json::to_value(&def).unwrap();
    for k in WEB_SETTABLE {
        assert!(names.get(*k).is_some(), "{k} isn't a setting");
    }
    assert!(web_params("settings.set", json!([1]), &current).is_err());
    assert_eq!(out.web_token, "secret");
    assert_eq!(out.allowed_programs, current.allowed_programs);
    assert_eq!(out.download_dir, current.download_dir);
    assert_eq!(out.web_bind, "127.0.0.1");
    assert!(!out.start_with_windows);
}

#[tokio::test(flavor = "multi_thread")]
async fn other_origins_and_hosts_are_refused() {
    let e = start().await;
    let host = e.base.trim_start_matches("http://").to_string();
    let with = |k: &'static str, v: &str| e.call("list", Value::Null).bearer_auth(&e.token).header(HeaderName::from_static(k), v.to_string());

    assert_eq!(with("origin", "http://evil.example").send().await.unwrap().status(), 403);
    assert_eq!(with("origin", "null").send().await.unwrap().status(), 403);
    assert_eq!(with("origin", &format!("http://{host}.evil.example")).send().await.unwrap().status(), 403);
    assert_eq!(with("sec-fetch-site", "cross-site").send().await.unwrap().status(), 403);
    assert_eq!(with("origin", &format!("http://{host}")).send().await.unwrap().status(), 200);
    assert_eq!(with("sec-fetch-site", "same-origin").send().await.unwrap().status(), 200);
    // DNS rebinding: the attacker's name in Host, even with a valid token.
    assert_eq!(with("host", "rebind.evil.example").send().await.unwrap().status(), 403);
    let page = e.http.get(format!("{}/", e.base)).header("host", "rebind.evil.example:4180").send().await.unwrap();
    assert_eq!(page.status(), 403);
    assert_eq!(with("host", "localhost:4180").send().await.unwrap().status(), 200);
    // A cross-site login attempt is refused before the token is looked at.
    let r = e.post("/login", json!({ "token": e.token })).header("origin", "http://evil.example").send().await.unwrap();
    assert_eq!(r.status(), 403);
}

#[tokio::test(flavor = "multi_thread")]
async fn login_cookie_flow() {
    let e = start().await;
    let r = e.post("/login", json!({ "token": "wrong" })).send().await.unwrap();
    assert_eq!(r.status(), 401);
    assert!(r.headers().get("set-cookie").is_none());

    let r = e.post("/login", json!({ "token": e.token })).send().await.unwrap();
    assert_eq!(r.status(), 204);
    let set = r.headers()["set-cookie"].to_str().unwrap().to_string();
    assert!(set.contains("HttpOnly") && set.contains("SameSite=Strict"), "{set}");
    let cookie = set.split(';').next().unwrap().to_string();
    assert!(!cookie.contains(&e.token), "the session id must not be the token");

    let r = e.call("version", Value::Null).header("cookie", &cookie).send().await.unwrap();
    assert_eq!(r.status(), 200);
    assert_eq!(json_of(r).await["result"]["protocol"], sdm_proto::PROTOCOL_VERSION);
    let r = e.http.get(format!("{}/events", e.base)).header("cookie", format!("theme=dark; {cookie}")).send().await.unwrap();
    let mut ev = events(r).await;
    let id = e.m.add(AddRequest { url: "https://example.invalid/c.zip".into(), start: false, ..Default::default() }).unwrap().id;
    next_matching(&mut ev, 10, |v| v["type"] == "added" && v["download"]["id"] == id).await;

    let r = e.post("/logout", Value::Null).header("cookie", &cookie).send().await.unwrap();
    assert_eq!(r.status(), 204);
    let r = e.call("version", Value::Null).header("cookie", &cookie).send().await.unwrap();
    assert_eq!(r.status(), 401);
}

#[test]
fn hosts() {
    for ok in ["127.0.0.1:4180", "192.168.1.20:4180", "10.0.0.5", "[::1]:4180", "[fe80::1]", "localhost:4180", "LOCALHOST", "sdm.localhost:1"] {
        assert!(host_allowed(ok, "127.0.0.1"), "{ok}");
    }
    for bad in ["", "evil.example", "evil.example:4180", "127.0.0.1.evil.example", "[evil]:80", "localhost.evil.example"] {
        assert!(!host_allowed(bad, "127.0.0.1"), "{bad}");
    }
    assert!(host_allowed("nas.lan:4180", "nas.lan"));
    if let Ok(pc) = std::env::var("COMPUTERNAME") {
        assert!(host_allowed(&format!("{}:4180", pc.to_lowercase()), "0.0.0.0"));
        assert!(host_allowed(&format!("{pc}.local"), "0.0.0.0"));
    }
}

#[test]
fn tokens_and_compare() {
    let (a, b) = (new_token(), new_token());
    assert_eq!(a.len(), 32);
    assert_ne!(a, b);
    assert!(ct_eq(a.as_bytes(), a.clone().as_bytes()));
    assert!(!ct_eq(a.as_bytes(), b.as_bytes()));
    assert!(!ct_eq(b"abc", b"abcd"));
    assert!(relative_inside("Sorted/zips") && !relative_inside("../x") && !relative_inside("C:\\x") && !relative_inside("\\\\srv\\x"));
}

/// Over the web, `settings.update` takes only the web-settable fields, like settings.set;
/// any other is ignored, and the protected ones never come back.
#[test]
fn settings_update_over_the_web_takes_only_allowed_fields() {
    let current = Settings::default();
    let sent = json!({
        "global_speed_limit": 4096,
        "download_dir": r"C:\Windows\Startup",
        "allowed_programs": [r"C:\Windows\System32\cmd.exe"],
        "update_feed_url": "https://attacker.invalid/feed.json",
        "web_bind": "0.0.0.0",
        "some_future_field": true,
    });
    let p = web_params("settings.update", sent, &current).unwrap();
    assert_eq!(p, json!({ "global_speed_limit": 4096 }));
    assert!(web_params("settings.update", json!([1]), &current).is_err());
}

#[tokio::test(flavor = "multi_thread")]
async fn settings_update_through_the_web_server() {
    let e = start().await;
    let before = e.m.settings();
    let out = e.ok("settings.update", json!({ "max_active_downloads": 9, "download_dir": r"C:\Windows", "web_bind": "0.0.0.0" })).await;
    assert_eq!(out["max_active_downloads"], 9);
    assert!(out.get("web_token").is_none() && out.get("allowed_programs").is_none(), "hidden settings stay hidden");
    let now = e.m.settings();
    assert_eq!(now.max_active_downloads, 9);
    assert_eq!(now.download_dir, before.download_dir);
    assert_eq!(now.web_bind, before.web_bind);
    assert_eq!(now.web_token, before.web_token);
    // A wrong type is an error, as on the pipe.
    let r = e.call("settings.update", json!({ "max_active_downloads": "many" })).bearer_auth(&e.token).send().await.unwrap();
    let v = json_of(r).await;
    assert!(v["error"]["message"].as_str().unwrap_or_default().contains("max_active_downloads"), "{v}");
    assert_eq!(e.m.settings().max_active_downloads, 9);
}
