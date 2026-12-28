//! Optional web UI and HTTP JSON-RPC (roadmap 8.7). Off by default (`Settings::web_enabled`).
//!
//! - `GET /` (+ `app.js`, `app.css`): one static page, embedded in the binary.
//! - `POST /rpc`: the same JSON-RPC 2.0 calls as the named pipe, through the service's own
//!   dispatch ([`Service`]), limited to [`ALLOWED`] methods.
//! - `GET /events`: Server-Sent Events, one `data:` line per [`Event`] (same as `subscribe`).
//! - `POST /login` `{"token": …}` sets an HttpOnly session cookie; `POST /logout` ends it.
//!
//! Every request except the page itself needs `Authorization: Bearer <token>` or the
//! session cookie. The `Host` header must name this machine (an IP address, `localhost`, the
//! computer name or the configured bind name) so DNS-rebinding pages are refused, and a
//! state-changing request with an `Origin` must come from that same origin.
//!
//! hyper is used directly (it is already linked for reqwest): six routes don't need a
//! router, and axum would add tower, matchit and friends to the release binary.

use crate::rpc::Service;
use bytes::Bytes;
use http_body_util::combinators::BoxBody;
use http_body_util::{BodyExt, Full, Limited};
use hyper::body::{Frame, Incoming};
use hyper::header::{self, HeaderMap, HeaderValue};
use hyper::{Method, Request, Response, StatusCode};
use hyper_util::rt::{TokioIo, TokioTimer};
use sdm_ipc::Handler;
use sdm_proto::rpc::{self as jrpc, INVALID_REQUEST, PARSE_ERROR};
use sdm_proto::{AddRequest, Event, PostAction, Settings};
use serde_json::Value;
use std::convert::Infallible;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::pin::Pin;
use std::sync::{Arc, Mutex};
use std::task::{Context, Poll};
use std::time::{Duration, Instant};
use tokio::net::TcpListener;
use tokio::sync::{broadcast, mpsc};

const INDEX_HTML: &str = include_str!("../../../webui/index.html");
const APP_JS: &str = include_str!("../../../webui/app.js");
const APP_CSS: &str = include_str!("../../../webui/app.css");

pub const DEFAULT_PORT: u16 = 4180;
const COOKIE: &str = "sdm_session";
const SESSION_TTL: Duration = Duration::from_secs(30 * 24 * 3600);
const MAX_SESSIONS: usize = 32;
const MAX_CONNECTIONS: usize = 64;
const MAX_RPC_BODY: usize = 4 << 20;
const MAX_LOGIN_BODY: usize = 4 << 10;
/// JSON-RPC error code for a method the web may not call.
pub const NOT_ALLOWED: i64 = -32001;

/// The methods a web client may call. Everything else is refused with 403, so a method
/// added to the pipe later stays local until it is reviewed and listed here.
pub const ALLOWED: &[&str] = &[
    "version",
    "status",
    "list",
    "get",
    "segments",
    "details",
    "add",
    "add_batch",
    "pause",
    "resume",
    "download_again",
    "remove",
    "pause_all",
    "set_limit",
    "resume_all",
    "pending",
    "confirm",
    "settings.get",
    "settings.set",
    "settings.update",
    "history.search",
    "history.count",
    "history.clear",
    "history.archive_now",
    "queues.get",
    "queues.set",
    "queues.move",
    "rules.get",
    "profiles.get",
    "tools.status",
    "pages.state",
    "hash",
    "status.bar",
    "speed.set",
    "speed.history",
    "connections",
    "log",
    "headers",
];

/// Pipe methods that are refused over the web, and why (shown in the error; the check
/// itself is [`ALLOWED`]).
pub const REFUSED: &[(&str, &str)] = &[
    ("open_file", "opens a file on the PC with its default program"),
    ("open_folder", "opens Explorer on the PC"),
    ("open_page", "opens a browser on the PC"),
    ("pages.open", "opens browser tabs on the PC"),
    ("pages.stop", "only meaningful next to pages.open"),
    ("show_window", "starts the desktop UI"),
    ("grab.open", "shows the desktop Link Grabber"),
    ("grab.add", "takes a destination folder; local dialog only"),
    ("grab.close", "local dialog only"),
    ("grab.pending", "local dialog only"),
    ("quit", "stops the service"),
    ("tools.install_ffmpeg", "downloads and installs a program"),
    ("tools.install_ytdlp", "downloads and installs a program"),
    ("media.choices", "runs yt-dlp on the PC"),
    ("probe", "fetches any address from the PC and returns its headers"),
    ("refresh_url", "not needed remotely"),
    ("import.idm", "reads another program's data on the PC"),
    ("import.file", "reads any local file path"),
    ("backup.import", "replaces every setting, including allowed programs"),
    ("backup.export", "contains archive passwords and the allowed-program list"),
    ("rules.set", "rules can run programs and write to any folder"),
    ("rules.test", "not needed remotely"),
    ("profiles.set", "profiles can write to any folder"),
    ("subscribe", "use GET /events"),
    ("toast.activate", "opens files and Explorer on the PC"),
    ("tray.rect", "desktop UI only"),
    ("ui.show_target", "desktop UI only"),
    ("torrent.tune", "changes the torrent engine's internals; for measuring on the PC"),
    ("torrent.stats", "engine internals; for measuring on the PC"),
    ("torrent.export", "writes a file anywhere on the PC"),
];

/// The settings a web client may change: speeds, limits, schedules, notifications and
/// media preferences. Everything else (where files land, folders SDM watches, programs it
/// runs or installs (updates), the network path (proxy, adapter, ports), what happens when
/// downloads finish, the web server's own configuration...) keeps its current value, so a
/// setting added later stays local until it is reviewed and listed here.
pub const WEB_SETTABLE: &[&str] = &[
    "max_active_downloads",
    "max_connections",
    "max_connections_per_server",
    "global_speed_limit",
    "alt_speed_limit",
    "alt_speed",
    "alt_schedule",
    "alt_schedule_from",
    "alt_schedule_to",
    "alt_schedule_days",
    "schedule_enabled",
    "schedule_start",
    "schedule_stop",
    "schedule_days",
    "start_paused",
    "notify_on_complete",
    "play_sounds",
    "quota_hour_mb",
    "quota_day_mb",
    "media_max_height",
    "media_audio_format",
    "media_audio_lang",
    "media_subtitles",
    "media_sub_langs",
    "media_embed_metadata",
    "torrent_upload_limit",
    "torrent_upload_auto",
    "torrent_seed",
    "torrent_seed_ratio",
    "torrent_seed_minutes",
];
/// Settings removed from what a web client sees.
const HIDDEN: &[&str] = &["web_token", "allowed_programs", "archive_passwords"];

type Body = BoxBody<Bytes, Infallible>;

struct Session {
    id: String,
    expires: Instant,
}

/// The web front end of one [`Service`].
pub struct Web {
    service: Arc<Service>,
    sessions: Mutex<Vec<Session>>,
}

impl Web {
    pub fn new(service: Arc<Service>) -> Arc<Self> {
        Arc::new(Self { service, sessions: Mutex::new(Vec::new()) })
    }

    fn clear_sessions(&self) {
        self.sessions.lock().unwrap().clear();
    }

    fn new_session(&self) -> String {
        let id = random_hex(32);
        let mut s = self.sessions.lock().unwrap();
        let now = Instant::now();
        s.retain(|x| x.expires > now);
        if s.len() >= MAX_SESSIONS {
            s.remove(0);
        }
        s.push(Session { id: id.clone(), expires: now + SESSION_TTL });
        id
    }

    fn session_valid(&self, id: &str) -> bool {
        let now = Instant::now();
        // Compare against every session so the time taken doesn't depend on which matched.
        self.sessions.lock().unwrap().iter().fold(false, |hit, s| (ct_eq(s.id.as_bytes(), id.as_bytes()) & (s.expires > now)) | hit)
    }

    fn end_session(&self, id: &str) {
        self.sessions.lock().unwrap().retain(|s| !ct_eq(s.id.as_bytes(), id.as_bytes()));
    }

    fn authorized(&self, h: &HeaderMap, token: &str) -> bool {
        if token.is_empty() {
            return false;
        }
        if let Some(b) = h.get(header::AUTHORIZATION).and_then(|v| v.to_str().ok()).and_then(|v| v.strip_prefix("Bearer ")) {
            return ct_eq(b.trim().as_bytes(), token.as_bytes());
        }
        cookie(h, COOKIE).is_some_and(|id| self.session_valid(id))
    }

    async fn route(self: Arc<Self>, req: Request<Incoming>) -> Response<Body> {
        let s = self.service.manager.settings();
        let host = req.headers().get(header::HOST).and_then(|v| v.to_str().ok()).unwrap_or("").to_string();
        if !host_allowed(&host, &s.web_bind) {
            return text(StatusCode::FORBIDDEN, "This address isn't allowed. Open SDM by its IP address or computer name.");
        }
        let path = req.uri().path().to_string();
        let post = req.method() == Method::POST;
        if post && !same_origin(req.headers(), &host) {
            return text(StatusCode::FORBIDDEN, "cross-origin request refused");
        }
        match (req.method().clone(), path.as_str()) {
            (Method::GET | Method::HEAD, "/" | "/index.html") => asset(INDEX_HTML, "text/html; charset=utf-8"),
            (Method::GET | Method::HEAD, "/app.js") => asset(APP_JS, "text/javascript; charset=utf-8"),
            (Method::GET | Method::HEAD, "/app.css") => asset(APP_CSS, "text/css; charset=utf-8"),
            (Method::POST, "/login") => self.login(req, &s.web_token).await,
            (Method::POST, "/logout") => {
                if let Some(id) = cookie(req.headers(), COOKIE) {
                    self.end_session(id);
                }
                let mut r = empty(StatusCode::NO_CONTENT);
                r.headers_mut().insert(header::SET_COOKIE, HeaderValue::from_static("sdm_session=; Path=/; HttpOnly; SameSite=Strict; Max-Age=0"));
                r
            }
            (Method::POST, "/rpc") => {
                if !self.authorized(req.headers(), &s.web_token) {
                    return unauthorized();
                }
                self.rpc(req).await
            }
            (Method::GET, "/events") => {
                if !self.authorized(req.headers(), &s.web_token) {
                    return unauthorized();
                }
                self.events()
            }
            (_, "/" | "/index.html" | "/app.js" | "/app.css" | "/login" | "/logout" | "/rpc" | "/events") => {
                text(StatusCode::METHOD_NOT_ALLOWED, "method not allowed")
            }
            _ => text(StatusCode::NOT_FOUND, "not found"),
        }
    }

    async fn login(&self, req: Request<Incoming>, token: &str) -> Response<Body> {
        let body = match read_body(req, MAX_LOGIN_BODY).await {
            Ok(b) => b,
            Err(r) => return r,
        };
        let given = serde_json::from_slice::<Value>(&body).ok().and_then(|v| v.get("token").and_then(Value::as_str).map(str::to_string));
        let ok = !token.is_empty() && given.is_some_and(|g| ct_eq(g.trim().as_bytes(), token.as_bytes()));
        if !ok {
            // Slows down guessing; the token itself is 128 random bits.
            tokio::time::sleep(Duration::from_millis(400)).await;
            return unauthorized();
        }
        let id = self.new_session();
        let mut r = empty(StatusCode::NO_CONTENT);
        let c = format!("{COOKIE}={id}; Path=/; HttpOnly; SameSite=Strict; Max-Age={}", SESSION_TTL.as_secs());
        r.headers_mut().insert(header::SET_COOKIE, HeaderValue::from_str(&c).expect("cookie is ASCII"));
        r
    }

    async fn rpc(&self, req: Request<Incoming>) -> Response<Body> {
        let body = match read_body(req, MAX_RPC_BODY).await {
            Ok(b) => b,
            Err(r) => return r,
        };
        let call: jrpc::Request = match serde_json::from_slice::<Value>(&body) {
            Err(e) => return rpc_reply(StatusCode::BAD_REQUEST, jrpc::err(Value::Null, PARSE_ERROR, e.to_string())),
            Ok(Value::Array(_)) => {
                return rpc_reply(StatusCode::BAD_REQUEST, jrpc::err(Value::Null, INVALID_REQUEST, "batches aren't supported"));
            }
            Ok(v) => match serde_json::from_value(v) {
                Ok(c) => c,
                Err(e) => return rpc_reply(StatusCode::BAD_REQUEST, jrpc::err(Value::Null, INVALID_REQUEST, e.to_string())),
            },
        };
        let id = call.id.clone().unwrap_or(Value::Null);
        let method = call.method;
        if !ALLOWED.contains(&method.as_str()) {
            let msg = match REFUSED.iter().find(|(m, _)| *m == method) {
                Some((_, why)) => format!("{method} isn't available over the web ({why})"),
                None => format!("{method} isn't available over the web"),
            };
            return rpc_reply(StatusCode::FORBIDDEN, jrpc::err(id, NOT_ALLOWED, msg));
        }
        let params = match web_params(&method, call.params, &self.service.manager.settings()) {
            Ok(p) => p,
            Err(msg) => return rpc_reply(StatusCode::FORBIDDEN, jrpc::err(id, NOT_ALLOWED, msg)),
        };
        let reply = match self.service.handle(method.clone(), params).await {
            Ok(mut v) => {
                if method.starts_with("settings.") {
                    hide_settings(&mut v);
                }
                jrpc::ok(id, v)
            }
            Err((code, msg)) => jrpc::err(id, code, msg),
        };
        if call.id.is_none() {
            return empty(StatusCode::NO_CONTENT);
        }
        rpc_reply(StatusCode::OK, reply)
    }

    fn events(&self) -> Response<Body> {
        let (tx, rx) = mpsc::channel::<Bytes>(64);
        let mut ev = self.service.events();
        tokio::spawn(async move {
            if tx.send(Bytes::from_static(b"retry: 3000\n: connected\n\n")).await.is_err() {
                return;
            }
            loop {
                let chunk = tokio::select! {
                    e = ev.recv() => match e {
                        Ok(Event::ShowWindow) => continue,
                        Ok(e) => {
                            let mut v = serde_json::to_value(&e).unwrap_or(Value::Null);
                            if let Some(s) = v.get_mut("settings") {
                                hide_settings(s);
                            }
                            format!("data: {v}\n\n")
                        }
                        // Missed events: the page reloads the list.
                        Err(broadcast::error::RecvError::Lagged(_)) => "data: {\"type\":\"resync\"}\n\n".to_string(),
                        Err(broadcast::error::RecvError::Closed) => return,
                    },
                    _ = tokio::time::sleep(Duration::from_secs(15)) => ": ping\n\n".to_string(),
                    _ = tx.closed() => return,
                };
                if tx.send(Bytes::from(chunk)).await.is_err() {
                    return;
                }
            }
        });
        let mut r = Response::new(SseBody(rx).boxed());
        r.headers_mut().insert(header::CONTENT_TYPE, HeaderValue::from_static("text/event-stream"));
        r
    }
}

/// The body of `GET /events`: whatever the event task sends, until either side goes away.
struct SseBody(mpsc::Receiver<Bytes>);

impl hyper::body::Body for SseBody {
    type Data = Bytes;
    type Error = Infallible;

    fn poll_frame(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Result<Frame<Bytes>, Infallible>>> {
        self.0.poll_recv(cx).map(|b| b.map(|b| Ok(Frame::data(b))))
    }
}

/// Check and adjust a call's parameters for a web client. `Err` = refuse it.
fn web_params(method: &str, p: Value, current: &Settings) -> Result<Value, String> {
    match method {
        // Parameters that don't parse are passed on: the dispatch rejects them the same way.
        "add" => {
            if let Ok(r) = serde_json::from_value::<AddRequest>(p.clone()) {
                check_add(&r)?;
            }
            Ok(p)
        }
        "add_batch" => {
            if let Ok(rs) = serde_json::from_value::<Vec<AddRequest>>(p.clone()) {
                rs.iter().try_for_each(check_add)?;
            }
            Ok(p)
        }
        "confirm" => {
            if p.get("dest_dir").is_some_and(|d| !d.is_null()) {
                return Err("the folder can't be chosen over the web".into());
            }
            check_name(p.get("file_name").and_then(Value::as_str))?;
            check_duplicate(p.get("on_duplicate").and_then(Value::as_str))?;
            Ok(p)
        }
        "settings.set" => {
            // Start from the current settings and take only the allowed fields from the
            // client; every other field it sends is ignored.
            let Some(given) = p.as_object() else { return Err("settings must be an object".into()) };
            let mut new = serde_json::to_value(current).map_err(|e| e.to_string())?;
            let Some(obj) = new.as_object_mut() else { return Err("settings aren't an object".into()) };
            for k in WEB_SETTABLE {
                if let Some(v) = given.get(*k) {
                    obj.insert((*k).to_string(), v.clone());
                }
            }
            Ok(new)
        }
        "settings.update" => {
            // Like settings.set: only the allowed fields are taken; any other the client
            // sends (a protected setting, or one that doesn't exist) is ignored.
            let Some(given) = p.as_object() else { return Err("settings must be an object".into()) };
            let allowed: serde_json::Map<String, Value> = given.iter().filter(|(k, _)| WEB_SETTABLE.contains(&k.as_str())).map(|(k, v)| (k.clone(), v.clone())).collect();
            Ok(Value::Object(allowed))
        }
        _ => Ok(p),
    }
}

/// Over the web, a download goes to the folder SDM picks (settings / rules), never to a
/// path the client names, and only harmless after-download actions are accepted.
fn check_add(r: &AddRequest) -> Result<(), String> {
    if r.dest_dir.as_deref().is_some_and(|d| !d.trim().is_empty()) {
        return Err("the folder can't be chosen over the web".into());
    }
    check_name(r.file_name.as_deref())?;
    check_duplicate(r.on_duplicate.as_deref())?;
    for a in &r.post {
        match a {
            PostAction::Extract { .. } | PostAction::Webhook { .. } => {}
            PostAction::Move { folder } | PostAction::Copy { folder } if relative_inside(folder) => {}
            other => return Err(format!("the \"{}\" action isn't allowed over the web", other.name())),
        }
    }
    Ok(())
}

/// Replacing a file that is already on the PC isn't allowed over the web.
fn check_duplicate(policy: Option<&str>) -> Result<(), String> {
    match policy {
        Some(p) if p.trim().eq_ignore_ascii_case("overwrite") => Err("overwriting existing files isn't allowed over the web".into()),
        _ => Ok(()),
    }
}

fn check_name(name: Option<&str>) -> Result<(), String> {
    match name {
        Some(n) if n.contains(['/', '\\', ':']) || n.trim_matches('.').is_empty() && !n.is_empty() => {
            Err("a file name can't contain a folder".into())
        }
        _ => Ok(()),
    }
}

/// A relative folder that stays inside the download folder.
fn relative_inside(folder: &str) -> bool {
    let p = std::path::Path::new(folder);
    !folder.trim().is_empty()
        && !folder.contains(':')
        && !folder.starts_with(['/', '\\'])
        && p.components().all(|c| matches!(c, std::path::Component::Normal(_)))
}

fn hide_settings(v: &mut Value) {
    if let Some(o) = v.as_object_mut() {
        for k in HIDDEN {
            o.remove(*k);
        }
    }
}

// ---------------------------------------------------------------- request checks

/// The `Host` a request was sent to must name this machine. A DNS-rebinding page reaches
/// us under the attacker's domain name, which is refused here.
pub fn host_allowed(host: &str, bind: &str) -> bool {
    let name = match host.strip_prefix('[') {
        Some(rest) => return rest.split_once(']').is_some_and(|(ip, _)| ip.parse::<Ipv6Addr>().is_ok()),
        None => host.rsplit_once(':').map_or(host, |(h, port)| if port.bytes().all(|b| b.is_ascii_digit()) { h } else { host }),
    };
    if name.parse::<Ipv4Addr>().is_ok() {
        return true;
    }
    let name = name.trim_end_matches('.').to_ascii_lowercase();
    if name.is_empty() {
        return false;
    }
    if name == "localhost" || name.ends_with(".localhost") || name == bind.trim().to_ascii_lowercase() {
        return true;
    }
    ["COMPUTERNAME", "HOSTNAME"].iter().filter_map(|k| std::env::var(k).ok()).any(|pc| {
        let pc = pc.trim().to_ascii_lowercase();
        !pc.is_empty() && (name == pc || name == format!("{pc}.local"))
    })
}

/// For state-changing requests: refuse other sites. Browsers send `Origin` on every POST
/// (and `Sec-Fetch-Site`); clients without them (curl, scripts) still need the token.
fn same_origin(h: &HeaderMap, host: &str) -> bool {
    if let Some(site) = h.get("sec-fetch-site").and_then(|v| v.to_str().ok())
        && !matches!(site, "same-origin" | "none")
    {
        return false;
    }
    match h.get(header::ORIGIN).map(|v| v.to_str().unwrap_or("")) {
        None => true,
        Some(o) => o
            .strip_prefix("http://")
            .or_else(|| o.strip_prefix("https://"))
            .is_some_and(|authority| authority.eq_ignore_ascii_case(host)),
    }
}

fn cookie<'a>(h: &'a HeaderMap, name: &str) -> Option<&'a str> {
    h.get_all(header::COOKIE)
        .iter()
        .filter_map(|v| v.to_str().ok())
        .flat_map(|v| v.split(';'))
        .find_map(|kv| kv.trim().strip_prefix(name).and_then(|r| r.strip_prefix('=')))
}

/// Constant-time equality (the length of the token is not a secret).
pub fn ct_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    std::hint::black_box(a.iter().zip(b).fold(0u8, |acc, (x, y)| acc | (x ^ y))) == 0
}

fn random_hex(bytes: usize) -> String {
    let mut b = vec![0u8; bytes];
    getrandom::fill(&mut b).expect("the OS random number generator failed");
    b.iter().map(|x| format!("{x:02x}")).collect()
}

/// A new access token: 128 random bits as 32 hex digits.
pub fn new_token() -> String {
    random_hex(16)
}

async fn read_body(req: Request<Incoming>, limit: usize) -> Result<Bytes, Response<Body>> {
    match Limited::new(req.into_body(), limit).collect().await {
        Ok(b) => Ok(b.to_bytes()),
        Err(_) => Err(text(StatusCode::PAYLOAD_TOO_LARGE, "request too large")),
    }
}

// ---------------------------------------------------------------- responses

fn full(status: StatusCode, content_type: &'static str, body: impl Into<Bytes>) -> Response<Body> {
    let mut r = Response::new(Full::new(body.into()).boxed());
    *r.status_mut() = status;
    r.headers_mut().insert(header::CONTENT_TYPE, HeaderValue::from_static(content_type));
    r
}

fn text(status: StatusCode, msg: &'static str) -> Response<Body> {
    full(status, "text/plain; charset=utf-8", msg)
}

fn empty(status: StatusCode) -> Response<Body> {
    let mut r = Response::new(Full::new(Bytes::new()).boxed());
    *r.status_mut() = status;
    r
}

fn asset(body: &'static str, content_type: &'static str) -> Response<Body> {
    full(StatusCode::OK, content_type, body)
}

fn unauthorized() -> Response<Body> {
    let mut r = full(StatusCode::UNAUTHORIZED, "application/json", r#"{"error":"unauthorized"}"#);
    r.headers_mut().insert(header::WWW_AUTHENTICATE, HeaderValue::from_static("Bearer"));
    r
}

fn rpc_reply(status: StatusCode, resp: jrpc::Response) -> Response<Body> {
    full(status, "application/json", serde_json::to_vec(&resp).unwrap_or_default())
}

/// Headers on every response.
fn secure(r: &mut Response<Body>) {
    let h = r.headers_mut();
    h.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    h.insert(header::X_CONTENT_TYPE_OPTIONS, HeaderValue::from_static("nosniff"));
    h.insert(header::X_FRAME_OPTIONS, HeaderValue::from_static("DENY"));
    h.insert(header::REFERRER_POLICY, HeaderValue::from_static("no-referrer"));
    h.insert(
        header::CONTENT_SECURITY_POLICY,
        HeaderValue::from_static(
            "default-src 'none'; script-src 'self'; style-src 'self'; connect-src 'self'; img-src 'self' data:; \
             form-action 'self'; frame-ancestors 'none'; base-uri 'none'",
        ),
    );
    h.insert("cross-origin-opener-policy", HeaderValue::from_static("same-origin"));
    h.insert("cross-origin-resource-policy", HeaderValue::from_static("same-origin"));
}

// ---------------------------------------------------------------- server

/// Serve HTTP on `listener` until the task is dropped (which also drops every connection).
pub async fn serve(listener: TcpListener, web: Arc<Web>) {
    let mut conns = tokio::task::JoinSet::new();
    loop {
        tokio::select! {
            r = listener.accept() => {
                let (stream, _) = match r {
                    Ok(x) => x,
                    Err(e) => {
                        tracing::debug!(error = %e, "web accept failed");
                        tokio::time::sleep(Duration::from_millis(100)).await;
                        continue;
                    }
                };
                if conns.len() >= MAX_CONNECTIONS {
                    continue; // dropped: too many open connections
                }
                let web = web.clone();
                conns.spawn(async move {
                    let svc = hyper::service::service_fn(move |req| {
                        let web = web.clone();
                        async move {
                            let mut r = web.route(req).await;
                            secure(&mut r);
                            Ok::<_, Infallible>(r)
                        }
                    });
                    let conn = hyper::server::conn::http1::Builder::new()
                        .timer(TokioTimer::new())
                        .header_read_timeout(Duration::from_secs(15))
                        .serve_connection(TokioIo::new(stream), svc);
                    if let Err(e) = conn.await {
                        tracing::debug!(error = %e, "web connection ended");
                    }
                });
            }
            Some(_) = conns.join_next(), if !conns.is_empty() => {}
        }
    }
}

#[derive(Clone, PartialEq)]
struct Config {
    addr: SocketAddr,
    token: String,
}

fn config(s: &Settings) -> Option<Config> {
    if !s.web_enabled {
        return None;
    }
    let bind = s.web_bind.trim();
    let ip = match bind {
        "" | "localhost" => IpAddr::V4(Ipv4Addr::LOCALHOST),
        b => match b.trim_start_matches('[').trim_end_matches(']').parse() {
            Ok(ip) => ip,
            Err(_) => {
                tracing::warn!(bind = %b, "web UI: the listen address isn't an IP address");
                return None;
            }
        },
    };
    let port = if s.web_port == 0 { DEFAULT_PORT } else { s.web_port };
    Some(Config { addr: SocketAddr::new(ip, port), token: s.web_token.clone() })
}

/// Run the web server while the settings say so: start, stop and restart it as they
/// change (a new token or address also signs everyone out). Generates the token on first
/// enable.
pub async fn run(service: Arc<Service>) {
    let m = service.manager.clone();
    let mut ev = m.subscribe();
    let web = Web::new(service);
    let mut running: Option<(Config, tokio::task::JoinHandle<()>)> = None;
    loop {
        let mut s = m.settings();
        if s.web_enabled && s.web_token.trim().is_empty() {
            s.web_token = new_token();
            match m.set_settings(s.clone()) {
                Ok(saved) => s = saved,
                Err(e) => tracing::warn!(error = %e, "web UI: could not save the new token"),
            }
        }
        let want = config(&s);
        if running.as_ref().map(|(c, _)| c) != want.as_ref() {
            if let Some((c, task)) = running.take() {
                task.abort();
                let _ = task.await;
                tracing::info!(addr = %c.addr, "web UI stopped");
            }
            web.clear_sessions();
            if let Some(c) = want {
                match TcpListener::bind(c.addr).await {
                    Ok(l) => {
                        tracing::info!(addr = %c.addr, "web UI listening");
                        running = Some((c, tokio::spawn(serve(l, web.clone()))));
                    }
                    Err(e) => tracing::error!(addr = %c.addr, error = %e, "web UI: cannot listen"),
                }
            }
        }
        loop {
            match ev.recv().await {
                Ok(Event::SettingsChanged { .. }) | Err(broadcast::error::RecvError::Lagged(_)) => break,
                Ok(_) => {}
                Err(broadcast::error::RecvError::Closed) => return,
            }
        }
    }
}

#[cfg(test)]
mod tests;
