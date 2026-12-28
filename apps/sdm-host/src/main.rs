//! `sdm-host` — native-messaging host bridging the browser extension and the SDM service.
//!
//! Browser ⇄ host: Chrome/Firefox native messaging (u32 little-endian length + UTF-8 JSON
//! on stdio). Host ⇄ service: JSON-RPC over the per-user pipe. The host launches the
//! service if needed and answers every capture with an explicit ack/nack, so the
//! extension only cancels the browser's own download after SDM has accepted it.
//!
//!   sdm-host --register     register for Chrome, Edge, Brave, Chromium, Vivaldi, Opera, Firefox (HKCU)
//!   sdm-host --unregister
//!   (no args / chrome-extension://… / manifest path)  run as host

use sdm_ipc::{Client, connect_or_launch};
use sdm_proto::{AddRequest, BatchResult, Settings};
use serde::Deserialize;
use serde_json::{Value, json};
use std::collections::HashMap;
use std::io::{Read, Write};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

pub const HOST_NAME: &str = "com.superdownloadmanager.host";
/// Deterministic ID of the unpacked dev extension (from the `key` in its manifest).
pub const DEV_EXTENSION_ID: &str = "jafgcnajinookbkefbbigagcjmphhhec";
pub const FIREFOX_EXTENSION_ID: &str = "sdm@superdownloadmanager.app";
/// Chrome caps host→browser messages at 1 MB.
const MAX_OUT: usize = 1024 * 1024;
/// Browser→host messages are capped at 64 MiB by Chrome; refuse anything larger.
const MAX_IN: usize = 64 * 1024 * 1024;

#[derive(Debug, Deserialize)]
struct Capture {
    url: String,
    #[serde(default)]
    filename: Option<String>,
    #[serde(default)]
    referrer: Option<String>,
    #[serde(default)]
    cookies: Option<String>,
    #[serde(default, rename = "userAgent")]
    user_agent: Option<String>,
    #[serde(default)]
    headers: Vec<(String, String)>,
    /// "hls" for sniffed streams, "media" for video pages (yt-dlp).
    #[serde(default)]
    kind: Option<String>,
    /// "POST" for a download started by a form, with the form in `body` (base64).
    #[serde(default)]
    method: Option<String>,
    #[serde(default)]
    body: Option<String>,
    /// A quality picked on the page's download button: "best", "h1080", "audio".
    #[serde(default)]
    quality: Option<String>,
}

impl Capture {
    fn into_request(self, source: &str) -> AddRequest {
        AddRequest {
            url: self.url,
            file_name: self.filename.filter(|f| !f.is_empty()),
            referer: self.referrer,
            cookies: self.cookies,
            user_agent: self.user_agent,
            headers: self.headers,
            kind: self.kind,
            method: self.method,
            body: self.body,
            quality: self.quality.filter(|q| !q.trim().is_empty()),
            start: true,
            source: Some(source.into()),
            ..Default::default()
        }
    }
}

/// The request headers SDM sends when it reads a page or stream for the browser: the
/// page's own headers, then its cookies, user agent and referrer unless already there.
fn capture_headers(c: &Capture) -> Vec<(String, String)> {
    let mut h = c.headers.clone();
    let mut add = |name: &str, v: &Option<String>| {
        if let Some(v) = v.as_deref().map(str::trim).filter(|v| !v.is_empty())
            && !h.iter().any(|(k, _)| k.eq_ignore_ascii_case(name))
        {
            h.push((name.to_string(), v.to_string()));
        }
    };
    add("Cookie", &c.cookies);
    add("User-Agent", &c.user_agent);
    add("Referer", &c.referrer);
    h
}

/// One browser message, still undecoded (`None` = the browser closed the pipe).
fn read_frame(r: &mut impl Read) -> std::io::Result<Option<Vec<u8>>> {
    let mut len = [0u8; 4];
    match r.read_exact(&mut len) {
        Ok(()) => {}
        Err(e) if e.kind() == std::io::ErrorKind::UnexpectedEof => return Ok(None),
        Err(e) => return Err(e),
    }
    let n = u32::from_le_bytes(len) as usize;
    if n > MAX_IN {
        return Err(std::io::Error::new(std::io::ErrorKind::InvalidData, "message too large"));
    }
    let mut buf = vec![0u8; n];
    r.read_exact(&mut buf)?;
    Ok(Some(buf))
}

#[cfg(test)]
fn read_message(r: &mut impl Read) -> std::io::Result<Option<Value>> {
    match read_frame(r)? {
        Some(b) => serde_json::from_slice(&b).map(Some).map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e)),
        None => Ok(None),
    }
}

/// A reply as bytes; one too large for the browser becomes an error that still carries
/// the request's `corr`, so the extension's caller gets an answer.
fn encode_reply(v: &Value) -> Vec<u8> {
    let bytes = serde_json::to_vec(v).unwrap_or_default();
    if bytes.len() <= MAX_OUT {
        return bytes;
    }
    let corr = v.get("corr").cloned().unwrap_or(Value::Null);
    serde_json::to_vec(&json!({ "type": "error", "error": "response too large", "corr": corr })).unwrap()
}

fn write_message(w: &Mutex<std::io::Stdout>, v: &Value) {
    let bytes = encode_reply(v);
    let mut out = w.lock().unwrap();
    let _ = out.write_all(&(bytes.len() as u32).to_le_bytes());
    let _ = out.write_all(&bytes);
    let _ = out.flush();
}

async fn client(cache: &tokio::sync::Mutex<Option<Client>>) -> Result<Client, String> {
    let mut c = cache.lock().await;
    if let Some(cl) = c.as_ref().filter(|c| c.is_connected()) {
        return Ok(cl.clone());
    }
    let cl = connect_or_launch().await.map_err(|e| e.to_string())?;
    *c = Some(cl.clone());
    Ok(cl)
}

/// Captures in flight or just handed over, by the extension's `corr`. When the extension
/// gives up waiting (the service took too long to start), the browser keeps its own
/// download and sends `cancel`: a capture still in flight is then taken back as soon as it
/// is added, so the file isn't downloaded twice.
#[derive(Default)]
struct Handoffs(Mutex<HashMap<String, Handoff>>);

struct Handoff {
    at: Instant,
    state: HandoffState,
}

enum HandoffState {
    /// Being added; started at this wall-clock time (Unix ms).
    Pending { since_ms: i64 },
    /// The extension gave up before the add finished (`None`: before it even started).
    Cancelled { since_ms: Option<i64> },
    /// Added: the downloads this capture created.
    Done { ids: Vec<i64> },
}

/// How long a finished capture can still be taken back.
const HANDOFF_KEEP: Duration = Duration::from_secs(10 * 60);

fn now_ms() -> i64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_millis() as i64)
}

fn corr_key(v: &Value) -> Option<String> {
    (!v.is_null()).then(|| v.to_string())
}

impl Handoffs {
    /// A capture starts; `false` if the extension already gave up on it.
    fn begin(&self, corr: &Value) -> bool {
        let Some(k) = corr_key(corr) else { return true };
        let mut m = self.0.lock().unwrap();
        m.retain(|_, h| h.at.elapsed() < HANDOFF_KEEP);
        if matches!(m.get(&k), Some(Handoff { state: HandoffState::Cancelled { .. }, .. })) {
            m.remove(&k);
            return false;
        }
        m.insert(k, Handoff { at: Instant::now(), state: HandoffState::Pending { since_ms: now_ms() } });
        true
    }

    /// The capture was added. Returns the downloads to take back if it was cancelled
    /// meanwhile (only ones it created, not an existing download it resumed).
    fn finish(&self, corr: &Value, added: &[sdm_proto::DownloadInfo]) -> Vec<i64> {
        let Some(k) = corr_key(corr) else { return Vec::new() };
        let mut m = self.0.lock().unwrap();
        let Some(h) = m.get_mut(&k) else { return Vec::new() };
        match h.state {
            HandoffState::Pending { since_ms } => {
                let ids = added.iter().filter(|d| d.created_at >= since_ms).map(|d| d.id).collect();
                h.state = HandoffState::Done { ids };
                h.at = Instant::now();
                Vec::new()
            }
            HandoffState::Cancelled { since_ms } => {
                m.remove(&k);
                let since_ms = since_ms.unwrap_or(i64::MIN);
                added.iter().filter(|d| d.created_at >= since_ms).map(|d| d.id).collect()
            }
            HandoffState::Done { .. } => Vec::new(),
        }
    }

    /// The capture didn't finish (refused, or the service couldn't be reached).
    fn fail(&self, corr: &Value) {
        if let Some(k) = corr_key(corr) {
            self.0.lock().unwrap().remove(&k);
        }
    }

    /// The extension gave up on capture `corr`. Returns the downloads to take back now.
    fn cancel(&self, corr: &Value) -> Vec<i64> {
        let Some(k) = corr_key(corr) else { return Vec::new() };
        let mut m = self.0.lock().unwrap();
        let since_ms = match m.remove(&k).map(|h| h.state) {
            Some(HandoffState::Done { ids }) => return ids,
            Some(HandoffState::Pending { since_ms }) => Some(since_ms),
            Some(HandoffState::Cancelled { since_ms }) => since_ms,
            None => None,
        };
        // In flight, or not started yet: take it back once added (or skip it).
        m.insert(k, Handoff { at: Instant::now(), state: HandoffState::Cancelled { since_ms } });
        Vec::new()
    }
}

/// Take back downloads a cancelled capture created. Their files are left alone: a held
/// download may point at a file that was already there.
async fn take_back(cache: &tokio::sync::Mutex<Option<Client>>, ids: Vec<i64>) -> usize {
    if ids.is_empty() {
        return 0;
    }
    let Ok(c) = client(cache).await else { return 0 };
    let mut n = 0;
    for id in ids {
        if c.call::<Value>("remove", json!({ "id": id, "delete_files": false })).await.is_ok() {
            n += 1;
        }
    }
    n
}

async fn handle(msg: Value, cache: Arc<tokio::sync::Mutex<Option<Client>>>, handoffs: Arc<Handoffs>) -> Value {
    let corr = msg.get("corr").cloned().unwrap_or(Value::Null);
    let kind = msg.get("type").and_then(Value::as_str).unwrap_or("").to_string();
    let reply = |mut v: Value| {
        v["corr"] = corr.clone();
        v
    };
    match kind.as_str() {
        "ping" => {
            let running = client(&cache).await.is_ok();
            reply(json!({ "type": "pong", "version": env!("CARGO_PKG_VERSION"), "service": running }))
        }
        "config" => match client(&cache).await {
            Ok(c) => match c.call::<Settings>("settings.get", Value::Null).await {
                Ok(s) => reply(json!({
                    "type": "config",
                    "minSize": s.capture_min_size,
                    "extensions": s.capture_extensions,
                    "skipSites": s.capture_skip_sites,
                })),
                Err(e) => reply(json!({ "type": "error", "error": e.to_string() })),
            },
            Err(e) => reply(json!({ "type": "error", "error": e })),
        },
        "download" | "batch" => {
            let reqs: Result<Vec<AddRequest>, String> = if kind == "download" {
                serde_json::from_value::<Capture>(msg.clone())
                    .map(|c| vec![c.into_request("browser")])
                    .map_err(|e| e.to_string())
            } else {
                serde_json::from_value::<Vec<Capture>>(msg.get("items").cloned().unwrap_or(Value::Null))
                    .map(|v| v.into_iter().map(|c| c.into_request("browser")).collect())
                    .map_err(|e| e.to_string())
            };
            let reqs = match reqs {
                Ok(r) if !r.is_empty() => r,
                Ok(_) => return reply(json!({ "type": "ack", "ok": false, "error": "nothing to add" })),
                Err(e) => return reply(json!({ "type": "ack", "ok": false, "error": e })),
            };
            if !handoffs.begin(&corr) {
                return reply(json!({ "type": "ack", "ok": false, "error": "cancelled" }));
            }
            let added = match client(&cache).await {
                Ok(c) => c.call::<BatchResult>("add_batch", serde_json::to_value(reqs).unwrap()).await.map_err(|e| e.to_string()),
                Err(e) => Err(e),
            };
            match &added {
                Ok(r) => {
                    let unwanted = handoffs.finish(&corr, &r.added);
                    if !unwanted.is_empty() {
                        take_back(&cache, unwanted).await;
                        return reply(json!({ "type": "ack", "ok": false, "error": "cancelled" }));
                    }
                }
                Err(_) => handoffs.fail(&corr),
            }
            match added {
                Ok(r) => {
                    let ids: Vec<i64> = r.added.iter().map(|d| d.id).collect();
                    let error = r.failed.first().map(|f| format!("{} link(s) not added: {}", r.failed.len(), f.error));
                    reply(json!({ "type": "ack", "ok": !ids.is_empty(), "ids": ids, "failed": r.failed.len(), "error": error }))
                }
                Err(e) => reply(json!({ "type": "ack", "ok": false, "error": e })),
            }
        }
        // The page's download button: the qualities a video page or stream offers.
        "qualities" => {
            let c: Capture = match serde_json::from_value(msg.clone()) {
                Ok(c) => c,
                Err(e) => return reply(json!({ "type": "error", "error": e.to_string() })),
            };
            let params = json!({ "url": c.url, "kind": c.kind, "headers": capture_headers(&c) });
            match client(&cache).await {
                Ok(cl) => match cl.call::<sdm_proto::MediaChoices>("media.choices", params).await {
                    Ok(r) => reply(json!({ "type": "qualities", "ok": true, "title": r.title, "choices": r.choices })),
                    Err(e) => reply(json!({ "type": "qualities", "ok": false, "error": e.to_string() })),
                },
                Err(e) => reply(json!({ "type": "qualities", "ok": false, "error": e })),
            }
        }
        // The extension stopped waiting for capture `ref` and let the browser download it.
        "cancel" => {
            let target = msg.get("ref").cloned().unwrap_or(Value::Null);
            let removed = take_back(&cache, handoffs.cancel(&target)).await;
            reply(json!({ "type": "ok", "removed": removed }))
        }
        // "Download all links…": the app opens the Link Grabber; nothing is added yet.
        "grab" => {
            let grab: sdm_proto::grab::Grab = match serde_json::from_value(msg.clone()) {
                Ok(g) => g,
                Err(e) => return reply(json!({ "type": "ack", "ok": false, "error": e.to_string() })),
            };
            let n = grab.links.len();
            match client(&cache).await {
                Ok(c) => match c.call::<u64>("grab.open", serde_json::to_value(grab).unwrap()).await {
                    Ok(id) => reply(json!({ "type": "ack", "ok": true, "grab": id, "links": n })),
                    Err(e) => reply(json!({ "type": "ack", "ok": false, "error": e.to_string() })),
                },
                Err(e) => reply(json!({ "type": "ack", "ok": false, "error": e })),
            }
        }
        "show" => {
            if let Ok(c) = client(&cache).await {
                let _ = c.call::<Value>("show_window", Value::Null).await;
            }
            reply(json!({ "type": "ok" }))
        }
        _ => reply(json!({ "type": "error", "error": format!("unknown message type {kind}") })),
    }
}

fn run_host() {
    let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().expect("runtime");
    let out = Arc::new(Mutex::new(std::io::stdout()));
    let cache: Arc<tokio::sync::Mutex<Option<Client>>> = Arc::default();
    let handoffs: Arc<Handoffs> = Arc::default();
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<Vec<u8>>();
    // stdin is blocking: read it on its own thread.
    std::thread::spawn(move || {
        let mut stdin = std::io::stdin().lock();
        while let Ok(Some(m)) = read_frame(&mut stdin) {
            if tx.send(m).is_err() {
                break;
            }
        }
    });
    rt.block_on(async move {
        let mut tasks = tokio::task::JoinSet::new();
        while let Some(frame) = rx.recv().await {
            let msg = match serde_json::from_slice::<Value>(&frame) {
                Ok(m) => m,
                Err(e) => {
                    // One bad message must not end the host (and every capture after it).
                    write_message(&out, &json!({ "type": "error", "error": format!("unreadable message: {e}") }));
                    continue;
                }
            };
            let (out, cache, handoffs) = (out.clone(), cache.clone(), handoffs.clone());
            tasks.spawn(async move {
                let resp = handle(msg, cache, handoffs).await;
                write_message(&out, &resp);
            });
        }
        // Browser closed the port: finish in-flight replies, then exit.
        while tasks.join_next().await.is_some() {}
    });
}

// ------------------------------------------------------------------ registration

fn manifest_dir() -> std::path::PathBuf {
    sdm_platform::data_dir().join("native-host")
}

fn register() -> std::io::Result<()> {
    let exe = std::env::current_exe()?;
    let dir = manifest_dir();
    std::fs::create_dir_all(&dir)?;
    let mut origins = vec![format!("chrome-extension://{DEV_EXTENSION_ID}/")];
    // Store-assigned IDs can be added at install time without a rebuild.
    if let Ok(extra) = std::env::var("SDM_EXTRA_EXTENSION_IDS") {
        origins.extend(extra.split(',').filter(|s| !s.is_empty()).map(|id| format!("chrome-extension://{}/", id.trim())));
    }
    let chromium = json!({
        "name": HOST_NAME,
        "description": "Super Download Manager browser integration",
        "path": exe.to_string_lossy(),
        "type": "stdio",
        "allowed_origins": origins,
    });
    let firefox = json!({
        "name": HOST_NAME,
        "description": "Super Download Manager browser integration",
        "path": exe.to_string_lossy(),
        "type": "stdio",
        "allowed_extensions": [FIREFOX_EXTENSION_ID],
    });
    let chromium_path = dir.join(format!("{HOST_NAME}.json"));
    let firefox_path = dir.join(format!("{HOST_NAME}.firefox.json"));
    std::fs::write(&chromium_path, serde_json::to_vec_pretty(&chromium)?)?;
    std::fs::write(&firefox_path, serde_json::to_vec_pretty(&firefox)?)?;
    #[cfg(windows)]
    {
        use winreg::RegKey;
        use winreg::enums::HKEY_CURRENT_USER;
        let hkcu = RegKey::predef(HKEY_CURRENT_USER);
        for base in CHROMIUM_KEYS {
            let (k, _) = hkcu.create_subkey(format!(r"{base}\{HOST_NAME}"))?;
            k.set_value("", &chromium_path.to_string_lossy().into_owned())?;
        }
        let (k, _) = hkcu.create_subkey(format!(r"Software\Mozilla\NativeMessagingHosts\{HOST_NAME}"))?;
        k.set_value("", &firefox_path.to_string_lossy().into_owned())?;
    }
    println!("registered {HOST_NAME}\n  {}\n  {}", chromium_path.display(), firefox_path.display());
    Ok(())
}

/// Registry roots read by Chromium-family browsers. Opera and Vivaldi read Chrome's key.
#[cfg(windows)]
const CHROMIUM_KEYS: [&str; 4] = [
    r"Software\Google\Chrome\NativeMessagingHosts",
    r"Software\Microsoft\Edge\NativeMessagingHosts",
    r"Software\Chromium\NativeMessagingHosts",
    r"Software\BraveSoftware\Brave-Browser\NativeMessagingHosts",
];

fn unregister() -> std::io::Result<()> {
    #[cfg(windows)]
    {
        use winreg::RegKey;
        use winreg::enums::HKEY_CURRENT_USER;
        let hkcu = RegKey::predef(HKEY_CURRENT_USER);
        for base in CHROMIUM_KEYS {
            let _ = hkcu.delete_subkey_all(format!(r"{base}\{HOST_NAME}"));
        }
        let _ = hkcu.delete_subkey_all(format!(r"Software\Mozilla\NativeMessagingHosts\{HOST_NAME}"));
    }
    let _ = std::fs::remove_dir_all(manifest_dir());
    println!("unregistered {HOST_NAME}");
    Ok(())
}

fn main() {
    let arg = std::env::args().nth(1).unwrap_or_default();
    let r = match arg.as_str() {
        "--register" => register(),
        "--unregister" => unregister(),
        "--version" => {
            println!("sdm-host {}", env!("CARGO_PKG_VERSION"));
            Ok(())
        }
        _ => {
            run_host();
            Ok(())
        }
    };
    if let Err(e) = r {
        eprintln!("error: {e}");
        std::process::exit(1);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn quality_lookups_carry_the_browser_session() {
        let c: Capture = serde_json::from_value(json!({
            "type": "qualities", "url": "https://v.example/watch?v=1", "kind": "media",
            "cookies": "sid=1", "userAgent": "UA", "referrer": "https://v.example/",
            "headers": [["Referer", "https://v.example/list"]]
        }))
        .unwrap();
        let h = capture_headers(&c);
        let get = |k: &str| h.iter().filter(|(n, _)| n.eq_ignore_ascii_case(k)).map(|(_, v)| v.as_str()).collect::<Vec<_>>();
        assert_eq!(get("cookie"), ["sid=1"]);
        assert_eq!(get("user-agent"), ["UA"]);
        assert_eq!(get("referer"), ["https://v.example/list"], "the page's own header wins");
        let r: Capture = serde_json::from_value(json!({ "url": "https://v.example/watch?v=1", "kind": "media", "quality": "h720" })).unwrap();
        assert_eq!(r.into_request("browser").quality.as_deref(), Some("h720"));
    }

    #[test]
    fn framing_roundtrip() {
        let v = json!({ "type": "ping", "corr": 7 });
        let body = serde_json::to_vec(&v).unwrap();
        let mut framed = (body.len() as u32).to_le_bytes().to_vec();
        framed.extend_from_slice(&body);
        let mut cur = std::io::Cursor::new(framed);
        assert_eq!(read_message(&mut cur).unwrap().unwrap(), v);
        assert!(read_message(&mut cur).unwrap().is_none());
    }

    #[test]
    fn capture_maps_headers() {
        let c: Capture = serde_json::from_value(json!({
            "url": "https://x/a.zip",
            "referrer": "https://x/",
            "cookies": "s=1",
            "userAgent": "UA",
            "headers": [["Authorization", "Bearer t"]]
        }))
        .unwrap();
        let r = c.into_request("browser");
        assert_eq!(r.referer.as_deref(), Some("https://x/"));
        assert_eq!(r.cookies.as_deref(), Some("s=1"));
        assert_eq!(r.headers, vec![("Authorization".to_string(), "Bearer t".to_string())]);
        assert!(r.start);
    }

    #[test]
    fn oversized_reply_keeps_corr() {
        let big = json!({ "type": "ack", "corr": 42, "pad": "x".repeat(MAX_OUT + 1) });
        let v: Value = serde_json::from_slice(&encode_reply(&big)).unwrap();
        assert_eq!(v["type"], "error");
        assert_eq!(v["corr"], 42);
        let small = json!({ "type": "pong", "corr": 1 });
        assert_eq!(serde_json::from_slice::<Value>(&encode_reply(&small)).unwrap(), small);
    }

    fn info(id: i64, created_at: i64) -> sdm_proto::DownloadInfo {
        let mut d: sdm_proto::DownloadInfo = serde_json::from_value(json!({
            "id": id, "url": "https://x/a.zip", "dest_dir": "", "status": "queued", "downloaded": 0, "speed": 0.0,
            "connections": 0, "resumable": false, "category": "", "created_at": 0, "kind": "http", "queue": "main"
        }))
        .unwrap();
        d.created_at = created_at;
        d
    }

    #[test]
    fn handoff_cancel_before_during_and_after_add() {
        let h = Handoffs::default();
        // Cancelled while in flight: what it created is taken back once added, but not an
        // existing download it resumed.
        assert!(h.begin(&json!(1)));
        assert!(h.cancel(&json!(1)).is_empty());
        assert_eq!(h.finish(&json!(1), &[info(7, now_ms()), info(3, 1000)]), vec![7]);
        // Cancelled after it was added: taken back at once.
        assert!(h.begin(&json!(2)));
        assert!(h.finish(&json!(2), &[info(8, now_ms())]).is_empty());
        assert_eq!(h.cancel(&json!(2)), vec![8]);
        assert!(h.cancel(&json!(2)).is_empty());
        // Cancelled before it started: never added.
        assert!(h.cancel(&json!(3)).is_empty());
        assert!(!h.begin(&json!(3)));
        // Not cancelled: kept.
        assert!(h.begin(&json!(4)));
        assert!(h.finish(&json!(4), &[info(9, now_ms())]).is_empty());
        h.fail(&json!(5));
    }
}
