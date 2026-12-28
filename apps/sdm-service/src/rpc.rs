//! JSON-RPC method dispatch for the service.

use sdm_core::{Manager, ManagerError};
use sdm_ipc::{Handler, HandlerResult};
use sdm_proto::rpc::{INTERNAL_ERROR, INVALID_PARAMS, METHOD_NOT_FOUND, NOT_FOUND};
use crate::toast::ToastAction;
use sdm_proto::live::{ShowTarget, SpeedLimitChange, TrayAnchor};
use sdm_proto::{AddRequest, DownloadId, Event, PROTOCOL_VERSION, Settings};
use serde::de::DeserializeOwned;
use serde_json::{Value, json};
use std::path::{Path, PathBuf};
use std::process::Child;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use tokio::sync::broadcast;

pub struct Service {
    pub manager: Arc<Manager>,
    ui: Mutex<Option<Child>>,
    pub quit: tokio::sync::mpsc::UnboundedSender<()>,
    /// `--headless`: never start the desktop UI (one that is already connected may still show).
    pub headless: std::sync::atomic::AtomicBool,
    /// Streams downloads to a player ("Watch while downloading").
    pub preview: crate::preview::Preview,
    /// Notification buttons given out (`toast.activate`).
    pub toasts: crate::toast::Toasts,
    /// Where the tray icon is, kept current by the tray loop (`tray.rect`).
    tray_anchor: Mutex<Option<TrayAnchor>>,
    /// What the last `ShowWindow` asked for, and when (`ui.show_target`).
    show_target: Mutex<Option<(Instant, ShowTarget)>>,
}

/// A flyout request older than this has been missed (the UI wasn't listening): show the
/// main window instead of a flyout out of the blue.
const SHOW_TARGET_TTL: Duration = Duration::from_secs(10);

fn params<T: DeserializeOwned>(v: Value) -> Result<T, (i64, String)> {
    serde_json::from_value(v).map_err(|e| (INVALID_PARAMS, e.to_string()))
}

fn id_param(v: &Value) -> Result<DownloadId, (i64, String)> {
    v.get("id").and_then(Value::as_i64).ok_or((INVALID_PARAMS, "missing id".to_string()))
}

fn merr(e: ManagerError) -> (i64, String) {
    match e {
        ManagerError::NotFound(_) => (NOT_FOUND, e.to_string()),
        ManagerError::InvalidUrl(_) | ManagerError::InvalidParams(_) => (INVALID_PARAMS, e.to_string()),
        _ => (INTERNAL_ERROR, e.to_string()),
    }
}

/// What a video page (yt-dlp) or an HLS/DASH stream offers, for a link not added yet.
/// `headers` are the browser's (cookies, user agent, referrer) when the extension asks.
async fn media_choices_for(m: &Manager, url: &str, kind: Option<&str>, headers: &[(String, String)]) -> Result<sdm_proto::MediaChoices, (i64, String)> {
    let client = m.client_for_url(url);
    let r = match kind {
        Some("media") => sdm_media::quality::ytdlp_choices(&client, url, headers, &m.tool_net(url)).await,
        Some("hls") => sdm_media::quality::hls_choices(&client, url, headers).await,
        Some("dash") => sdm_media::quality::dash_choices(&client, url, headers).await,
        _ if sdm_media::looks_like_hls(url) => sdm_media::quality::hls_choices(&client, url, headers).await,
        _ if sdm_media::looks_like_dash(url) => sdm_media::quality::dash_choices(&client, url, headers).await,
        _ => sdm_media::quality::ytdlp_choices(&client, url, headers, &m.tool_net(url)).await,
    };
    r.map_err(|e| (INTERNAL_ERROR, e.to_string()))
}

/// The torrent port's reachability, with what Windows Firewall does about it.
async fn torrent_network(m: &Manager) -> sdm_proto::live::TorrentNetwork {
    let mut n = m.torrent_network().await;
    if let Some(exe) = m.torrent_engine_exe() {
        n.firewall = tokio::task::spawn_blocking(move || sdm_platform::firewall::app_status(&exe).as_str())
            .await
            .unwrap_or("unknown")
            .into();
    }
    n
}

fn to_json<T: serde::Serialize>(v: T) -> HandlerResult {
    serde_json::to_value(v).map_err(|e| (INTERNAL_ERROR, e.to_string()))
}

impl Service {
    pub fn new(manager: Arc<Manager>, quit: tokio::sync::mpsc::UnboundedSender<()>) -> Self {
        Self {
            manager,
            ui: Mutex::new(None),
            quit,
            headless: Default::default(),
            preview: Default::default(),
            toasts: Default::default(),
            tray_anchor: Mutex::new(None),
            show_target: Mutex::new(None),
        }
    }

    /// Bring the UI to front, launching it if it isn't running.
    pub fn show_ui(&self) {
        self.set_show_target(ShowTarget::default());
        self.launch_or_signal(&[]);
    }

    /// Tray click: show the flyout next to the tray icon. A UI that has no flyout (it
    /// ignores `--flyout` and never asks `ui.show_target`) shows its main window, as before.
    pub fn show_flyout(&self) {
        let anchor = *self.tray_anchor.lock().unwrap();
        self.set_show_target(ShowTarget { flyout: true, anchor });
        self.launch_or_signal(&["--flyout"]);
    }

    fn set_show_target(&self, t: ShowTarget) {
        *self.show_target.lock().unwrap() = Some((Instant::now(), t));
    }

    /// What the last show request asked for; it is used up by asking. Missed (old)
    /// requests read as "the main window".
    pub fn take_show_target(&self) -> ShowTarget {
        match self.show_target.lock().unwrap().take() {
            Some((at, t)) if at.elapsed() < SHOW_TARGET_TTL => t,
            _ => ShowTarget::default(),
        }
    }

    /// The tray loop reports where its icon is (None: no tray icon).
    pub fn set_tray_anchor(&self, a: Option<TrayAnchor>) {
        *self.tray_anchor.lock().unwrap() = a;
    }

    pub fn tray_anchor(&self) -> Option<TrayAnchor> {
        *self.tray_anchor.lock().unwrap()
    }

    /// Ask a running UI to show itself (`ShowWindow`), or start one with `args`.
    fn launch_or_signal(&self, args: &[&str]) {
        // The tray click gave this process the right to bring a window forward; pass it on
        // to the UI (else its flyout or window opens behind the one in front).
        sdm_platform::screen::allow_foreground();
        if self.headless.load(std::sync::atomic::Ordering::Relaxed) {
            self.manager.broadcast(Event::ShowWindow);
            return;
        }
        let mut ui = self.ui.lock().unwrap();
        let running = ui.as_mut().is_some_and(|c| matches!(c.try_wait(), Ok(None)));
        if running {
            self.manager.broadcast(Event::ShowWindow);
            return;
        }
        let exe = std::env::current_exe().ok().and_then(|p| p.parent().map(|d| d.join(ui_exe_name())));
        match exe {
            Some(path) if path.exists() => match std::process::Command::new(&path).args(args).spawn() {
                Ok(child) => *ui = Some(child),
                Err(e) => tracing::error!(error = %e, "failed to launch UI"),
            },
            _ => {
                // A UI started independently may be connected; ask it to show itself.
                self.manager.broadcast(Event::ShowWindow);
                tracing::warn!("UI executable not found next to the service");
            }
        }
    }

    fn ui_running(&self) -> bool {
        self.ui.lock().unwrap().as_mut().is_some_and(|c| matches!(c.try_wait(), Ok(None)))
    }

    /// Close the UI this service started (before an update replaces its files; a UI
    /// left running would start the old service again).
    fn close_ui(&self) {
        if let Some(mut c) = self.ui.lock().unwrap().take() {
            let _ = c.kill();
            let _ = c.wait();
        }
    }

    fn path_of(&self, id: DownloadId) -> Result<(PathBuf, bool), (i64, String)> {
        let d = self.manager.get(id).map_err(merr)?;
        let p = d
            .file_path
            .map(PathBuf::from)
            .unwrap_or_else(|| Path::new(&d.dest_dir).to_path_buf());
        Ok((p, d.status == sdm_proto::Status::Completed))
    }

    /// A notification button was clicked (a second `sdm.exe "sdm-toast:…"` passed it on).
    /// When the action can't be done (the file was deleted, the token is from before a
    /// restart) the window opens instead, so the click is never lost.
    pub fn activate_toast(&self, uri: &str) {
        let done = match self.toasts.resolve(uri) {
            Some(ToastAction::Open(id)) => self.path_of(id).and_then(|(p, _)| sdm_platform::open_path(&p).map_err(|e| (INTERNAL_ERROR, e.to_string()))),
            Some(ToastAction::Reveal(id)) => self.path_of(id).and_then(|(p, _)| sdm_platform::reveal_path(&p).map_err(|e| (INTERNAL_ERROR, e.to_string()))),
            Some(ToastAction::Retry(id)) => self.manager.resume(id).map_err(merr),
            Some(ToastAction::Show) | None => Err((NOT_FOUND, "no action".into())),
        };
        if let Err((_, e)) = done {
            tracing::debug!(error = %e, "notification click: opening the window instead");
            self.show_ui();
        }
    }
}

fn hex_lower(b: &[u8]) -> String {
    b.iter().map(|x| format!("{x:02x}")).collect()
}

/// Keep the HKCU Run entry in sync with the setting.
pub fn apply_autostart(enabled: bool) {
    if let Ok(exe) = std::env::current_exe()
        && let Err(e) = sdm_platform::set_autostart(enabled, &format!("\"{}\"", exe.display()))
    {
        tracing::warn!(error = %e, "could not update autostart");
    }
}

fn ui_exe_name() -> &'static str {
    if cfg!(windows) { "sdm-ui.exe" } else { "sdm-ui" }
}

impl Handler for Service {
    async fn handle(&self, method: String, p: Value) -> HandlerResult {
        let m = &self.manager;
        match method.as_str() {
            "version" => {
                let exe = std::env::current_exe().map(|p| p.to_string_lossy().into_owned()).unwrap_or_default();
                Ok(json!({ "protocol": PROTOCOL_VERSION, "app": env!("CARGO_PKG_VERSION"), "exe": exe }))
            }
            // -> UpdateStatus { current, version (null = up to date), notes, downloaded, restarting }
            "update.check" => {
                let feed = m.settings().update_feed_url;
                let st = tokio::task::spawn_blocking(move || crate::update::check(&feed))
                    .await
                    .map_err(|e| (INTERNAL_ERROR, e.to_string()))?
                    .map_err(|e| (INTERNAL_ERROR, e))?;
                to_json(st)
            }
            // Downloads the new version, replies, then quits; the updater installs it and
            // starts SDM again (with its window if it was open).
            "update.apply" => {
                let feed = m.settings().update_feed_url;
                let mut args: Vec<String> = std::env::args().skip(1).filter(|a| a == "--headless").collect();
                if self.ui_running() {
                    args.push("--show".into());
                }
                let st = tokio::task::spawn_blocking(move || crate::update::apply(&feed, args))
                    .await
                    .map_err(|e| (INTERNAL_ERROR, e.to_string()))?
                    .map_err(|e| (INTERNAL_ERROR, e))?;
                if st.restarting {
                    self.close_ui();
                    let quit = self.quit.clone();
                    tokio::spawn(async move {
                        // Let the reply reach the caller first.
                        tokio::time::sleep(std::time::Duration::from_millis(500)).await;
                        let _ = quit.send(());
                    });
                }
                to_json(st)
            }
            "add" => {
                let r: AddRequest = params(p)?;
                to_json(m.add(r).map_err(merr)?)
            }
            "add_batch" => {
                let reqs: Vec<AddRequest> = params(p)?;
                to_json(m.add_batch(reqs))
            }
            "grab.open" => {
                let g: sdm_proto::grab::Grab = params(p)?;
                let id = m.open_grab(g).map_err(merr)?;
                self.show_ui();
                to_json(id)
            }
            "grab.pending" => to_json(m.pending_grabs()),
            "grab.add" => {
                let a: sdm_proto::grab::GrabAdd = params(p)?;
                to_json(m.add_from_grab(a).map_err(merr)?)
            }
            "grab.close" => {
                let id = p.get("id").and_then(Value::as_u64).ok_or((INVALID_PARAMS, "missing id".to_string()))?;
                m.close_grab(id);
                Ok(Value::Null)
            }
            // Site Grabber: { url, depth?, same_site?, subdomains?, robots?, include?, exclude?,
            // max_pages?, min_size?, max_size? } -> grab id (the list fills while it crawls).
            "grab.crawl" => {
                let url = p.get("url").and_then(Value::as_str).ok_or((INVALID_PARAMS, "missing url".to_string()))?.to_string();
                let opts: sdm_proto::grab::CrawlOptions = params(p)?;
                let id = m.crawl(&url, opts).map_err(merr)?;
                self.show_ui();
                to_json(id)
            }
            // A playlist's or channel's videos: { url, headers? } -> grab id.
            "grab.playlist" => {
                let url = p.get("url").and_then(Value::as_str).ok_or((INVALID_PARAMS, "missing url".to_string()))?.to_string();
                let headers: Vec<(String, String)> = match p.get("headers") {
                    Some(h) if !h.is_null() => params(h.clone())?,
                    _ => Vec::new(),
                };
                let id = m.open_playlist(&url, &headers).await.map_err(merr)?;
                self.show_ui();
                to_json(id)
            }
            // A Hugging Face model's files: { repo } ("owner/name" or a link) -> grab id.
            "grab.model" => {
                let repo = p.get("repo").and_then(Value::as_str).ok_or((INVALID_PARAMS, "missing repo".to_string()))?.to_string();
                let id = m.open_model(&repo).await.map_err(merr)?;
                self.show_ui();
                to_json(id)
            }
            "list" => to_json(m.list()),
            "get" => to_json(m.get(id_param(&p)?).map_err(merr)?),
            "segments" => to_json(m.segments(id_param(&p)?).map_err(merr)?),
            "pause" => to_json(m.pause(id_param(&p)?).map_err(merr)?),
            "resume" => to_json(m.resume(id_param(&p)?).map_err(merr)?),
            "remove" => {
                let delete = p.get("delete_files").and_then(Value::as_bool).unwrap_or(false);
                to_json(m.remove(id_param(&p)?, delete).map_err(merr)?)
            }
            "pause_all" => {
                m.pause_all();
                Ok(Value::Null)
            }
            "resume_all" => {
                m.resume_all();
                Ok(Value::Null)
            }
            "settings.get" => to_json(m.settings()),
            "history.search" => {
                let q = p.get("query").and_then(Value::as_str).unwrap_or("");
                let history_only = p.get("history_only").and_then(Value::as_bool).unwrap_or(false);
                let limit = p.get("limit").and_then(Value::as_u64).unwrap_or(500).clamp(1, 10_000) as usize;
                to_json(m.search(q, history_only, limit).map_err(merr)?)
            }
            "history.count" => to_json(m.history_count().map_err(merr)?),
            "history.clear" => {
                let days = p.get("older_than_days").and_then(Value::as_u64).map(|d| d.min(u32::MAX as u64) as u32);
                to_json(m.clear_history(days).map_err(merr)?)
            }
            "history.archive_now" => to_json(m.archive_old().map_err(merr)?),
            "rules.get" => to_json(m.rules()),
            "import.idm" => {
                let entries = tokio::task::spawn_blocking(sdm_platform::idm_entries)
                    .await
                    .map_err(|e| (INTERNAL_ERROR, e.to_string()))?
                    .ok_or((INVALID_PARAMS, "Internet Download Manager's download list wasn't found on this PC".to_string()))?;
                to_json(m.import(sdm_core::import::from_idm(&entries)))
            }
            "import.file" => {
                // kind: "aria2" (session / input file), "links" (any text), or "auto".
                let path = p.get("path").and_then(Value::as_str).ok_or((INVALID_PARAMS, "missing path".to_string()))?;
                let kind = p.get("kind").and_then(Value::as_str).unwrap_or("auto");
                let meta = std::fs::metadata(path).map_err(|e| (INVALID_PARAMS, format!("{path}: {e}")))?;
                if meta.len() > 64 << 20 {
                    return Err((INVALID_PARAMS, "that file is too large to be a download list".into()));
                }
                let bytes = std::fs::read(path).map_err(|e| (INVALID_PARAMS, format!("{path}: {e}")))?;
                let text = String::from_utf8_lossy(&bytes);
                let aria2 = kind == "aria2" || (kind == "auto" && text.lines().any(|l| l.starts_with(char::is_whitespace) && l.contains('=')));
                let items = if aria2 { sdm_core::import::parse_aria2(&text) } else { sdm_core::import::parse_links(&text) };
                to_json(m.import(items))
            }
            "backup.export" => to_json(m.export_backup()),
            "backup.import" => {
                let b: sdm_proto::Backup = params(p).map_err(|_| (INVALID_PARAMS, "this isn't an SDM settings backup".to_string()))?;
                to_json(m.import_backup(b).map_err(merr)?)
            }
            "queues.get" => to_json(m.queues()),
            "queues.set" => {
                let list: Vec<sdm_proto::Queue> = params(p)?;
                to_json(m.set_queues(list).map_err(merr)?)
            }
            "queues.move" => {
                let ids: Vec<i64> = p.get("ids").cloned().map(serde_json::from_value).transpose().map_err(|e| (INVALID_PARAMS, e.to_string()))?.unwrap_or_default();
                let queue = p.get("queue").and_then(Value::as_str).ok_or((INVALID_PARAMS, "missing queue".to_string()))?;
                to_json(m.move_to_queue(&ids, queue).map_err(merr)?)
            }
            "profiles.get" => to_json(m.profiles()),
            "profiles.set" => {
                let list: Vec<sdm_proto::SiteProfile> = params(p)?;
                to_json(m.set_profiles(list).map_err(merr)?)
            }
            "rules.set" => {
                let rules: Vec<sdm_proto::Rule> = params(p)?;
                m.set_rules(rules).map_err(|e| (INVALID_PARAMS, e.to_string()))?;
                to_json(m.rules())
            }
            "rules.test" => {
                // { url, name?, size?, mime?, source?, referrer?, kind?, rules? } -> RuleOutcome
                let g = |k: &str| p.get(k).and_then(Value::as_str);
                let url = g("url").ok_or((INVALID_PARAMS, "missing url".to_string()))?;
                let rules: Option<Vec<sdm_proto::Rule>> = match p.get("rules") {
                    Some(v) if !v.is_null() => {
                        Some(serde_json::from_value(v.clone()).map_err(|e| (INVALID_PARAMS, e.to_string()))?)
                    }
                    _ => None,
                };
                if let Some(rs) = &rules {
                    for (i, r) in rs.iter().enumerate() {
                        sdm_rules::validate(r).map_err(|e| (INVALID_PARAMS, format!("rule {}: {e}", i + 1)))?;
                    }
                }
                let name = g("name").filter(|n| !n.is_empty());
                let category = sdm_proto::category_for(name.unwrap_or(url));
                let input = sdm_rules::Input {
                    url,
                    name,
                    size: p.get("size").and_then(Value::as_u64),
                    mime: g("mime").filter(|m| !m.is_empty()),
                    source: g("source").filter(|s| !s.is_empty()),
                    referrer: g("referrer").filter(|s| !s.is_empty()),
                    kind: g("kind").unwrap_or("http"),
                    category,
                    title: g("title"),
                };
                to_json(m.test_rules(rules.as_deref(), &input))
            }
            "settings.set" => {
                let s: Settings = params(p)?;
                let s = m.set_settings(s).map_err(merr)?;
                apply_autostart(s.start_with_windows);
                to_json(s)
            }
            // { "<setting>": <value>, ... } -> Settings: changes only the settings given (the
            // rest keep their current values), checked and saved like settings.set
            // (emits SettingsChanged). An unknown name or a wrong type is an error
            // (INVALID_PARAMS) naming it, and then nothing changes.
            "settings.update" => {
                let s = m.update_settings(p).map_err(merr)?;
                apply_autostart(s.start_with_windows);
                to_json(s)
            }
            "probe" => {
                let url = p.get("url").and_then(Value::as_str).ok_or((INVALID_PARAMS, "missing url".to_string()))?;
                let headers: Vec<(String, String)> = match p.get("headers") {
                    Some(h) if !h.is_null() => params(h.clone())?,
                    _ => Vec::new(),
                };
                let info = m.probe_url(url, &headers)
                    .await
                    .map_err(|e| (INTERNAL_ERROR, e.to_string()))?;
                to_json(info)
            }
            "pending" => to_json(m.pending_confirmations()),
            "confirm" => {
                let s = |k: &str| p.get(k).and_then(Value::as_str).map(str::to_string);
                let start = p.get("start").and_then(Value::as_bool).unwrap_or(true);
                let dup = s("on_duplicate");
                to_json(m.confirm_full(id_param(&p)?, s("file_name"), s("dest_dir"), start, dup.as_deref(), s("quality")).map_err(merr)?)
            }
            "details" => to_json(m.details(id_param(&p)?).map_err(merr)?),
            // A held download's qualities ({ id }), or a link's before it is added ({ url,
            // kind?, headers? }: the Add dialog and the browser's download button; kind
            // "media" = a video page, "hls"/"dash" = a stream, else guessed from the address).
            "media.choices" => match p.get("url").and_then(Value::as_str) {
                Some(url) => {
                    let headers: Vec<(String, String)> = p.get("headers").cloned().and_then(|h| serde_json::from_value(h).ok()).unwrap_or_default();
                    to_json(media_choices_for(m, url, p.get("kind").and_then(Value::as_str), &headers).await?)
                }
                None => to_json(m.media_choices(id_param(&p)?).await.map_err(merr)?),
            },
            "hash" => {
                let (path, done) = self.path_of(id_param(&p)?)?;
                if !done {
                    return Err((INVALID_PARAMS, "download is not complete".into()));
                }
                let digest = tokio::task::spawn_blocking(move || {
                    sdm_engine::checksum::hash_file(&path, sdm_engine::checksum::Algo::Sha256)
                })
                .await
                .map_err(|e| (INTERNAL_ERROR, e.to_string()))?
                .map_err(|e| (INTERNAL_ERROR, e.to_string()))?;
                to_json(format!("sha256:{}", hex_lower(&digest)))
            }
            "open_file" => {
                let (path, done) = self.path_of(id_param(&p)?)?;
                if !done {
                    return Err((INVALID_PARAMS, "download is not complete".into()));
                }
                sdm_platform::open_path(&path).map_err(|e| (INTERNAL_ERROR, e.to_string()))?;
                Ok(Value::Null)
            }
            "open_page" => to_json(m.open_page(id_param(&p)?).map_err(merr)?),
            "torrent.details" => to_json(m.torrent_details(id_param(&p)?).await.map_err(merr)?),
            "torrent.set_files" => {
                let wanted: Vec<bool> = params(p.get("wanted").cloned().unwrap_or(Value::Null))?;
                to_json(m.set_torrent_files(id_param(&p)?, wanted).await.map_err(merr)?)
            }
            // Fill the file in order and play it while it downloads (browser for formats
            // it plays, else the default player if it takes a web address).
            "watch" => {
                let id = id_param(&p)?;
                // A torrent plays its main video or audio file; downloading goes in order.
                let name = if m.get(id).map_err(merr)?.kind == "torrent" {
                    m.watch_torrent(id).await.map_err(merr)?
                } else {
                    m.watch(id).map_err(merr)?;
                    m.get(id).map_err(merr)?.file_name.unwrap_or_default()
                };
                let url = self.preview.url(m.clone(), id, &name).await.map_err(|e| (INTERNAL_ERROR, e.to_string()))?;
                let ext = name.rsplit_once('.').map(|(_, e)| e.to_ascii_lowercase()).unwrap_or_default();
                let in_browser = matches!(ext.as_str(), "mp4" | "m4v" | "webm" | "mp3" | "m4a" | "ogg" | "oga" | "opus" | "wav" | "flac");
                let opened = if in_browser { sdm_platform::open_url(&url) } else { sdm_platform::open_in_player(&ext, &url) };
                opened.map_err(|e| (INTERNAL_ERROR, e.to_string()))?;
                Ok(json!({ "url": url }))
            }
            "login.set" => {
                #[derive(serde::Deserialize)]
                struct P {
                    host: String,
                    user: String,
                    password: String,
                    #[serde(default)]
                    remember: bool,
                }
                let P { host, user, password, remember } = params(p)?;
                to_json(m.sign_in(&host, &user, &password, remember).map_err(merr)?)
            }
            "login.forget" => {
                let host = p.get("host").and_then(Value::as_str).ok_or((INVALID_PARAMS, "missing host".to_string()))?;
                m.forget_login(host);
                Ok(Value::Null)
            }
            "pages.open" => {
                #[derive(serde::Deserialize)]
                struct P {
                    ids: Vec<DownloadId>,
                    #[serde(default = "three")]
                    at_once: usize,
                }
                fn three() -> usize {
                    3
                }
                let P { ids, at_once } = params(p)?;
                to_json(m.open_pages(&ids, at_once).map_err(merr)?)
            }
            "pages.stop" => {
                m.stop_pages();
                Ok(Value::Null)
            }
            "pages.state" => {
                let (open, waiting) = m.pages_state();
                Ok(json!({ "open": open, "waiting": waiting }))
            }
            "open_folder" => {
                let (path, _) = self.path_of(id_param(&p)?)?;
                sdm_platform::reveal_path(&path).map_err(|e| (INTERNAL_ERROR, e.to_string()))?;
                Ok(Value::Null)
            }
            // { flyout? }: `true` asks for the tray flyout instead of the main window (a
            // second `sdm-ui --flyout` passes the request on this way).
            "show_window" => {
                if p.get("flyout").and_then(Value::as_bool) == Some(true) {
                    self.show_flyout();
                } else {
                    self.show_ui();
                }
                Ok(Value::Null)
            }
            "status" => Ok(json!({ "active": m.active_count(), "speed": m.total_speed() })),
            // ---- Live data for the details pane, status bar and flyout (`sdm_proto::live`).
            // { id? } -> SpeedHistory: 1 sample/s, 5 min per download, 60 min for the total
            // (no id). Sampled once a second while downloads run; reading copies the ring.
            "speed.history" => {
                let id = p.get("id").and_then(Value::as_i64);
                to_json(m.speed_history(id).map_err(merr)?)
            }
            // { id } -> Vec<Connection>: one row per segment with host, range, state and its
            // rate since the previous call (poll it ~1/s while the tab shows; the first call
            // reads 0). Costs one copy of the segment list.
            "connections" => to_json(m.connections(id_param(&p)?).map_err(merr)?),
            // { id } -> Vec<LogEntry>, oldest first: the last 64 events of the download, in
            // memory only (empty after a restart and for History entries).
            "log" => to_json(m.log(id_param(&p)?).map_err(merr)?),
            // { id } -> HeadersInfo: request headers sent, and the response headers kept in
            // the resume state (reads that small file; there ~2 s after a download starts).
            "headers" => to_json(m.headers(id_param(&p)?).map_err(merr)?),
            // { id } -> Vec<TorrentPeer>, fastest first; asks the torrent engine each time.
            "torrent.peers" => to_json(m.torrent_peers(id_param(&p)?).await.map_err(merr)?),
            "torrent.network" => to_json(torrent_network(m).await),
            // { prefixes: [..] } -> EngineStats: libtorrent's session counters (all when no
            // prefixes), for measuring speed problems (docs/SPEED_PLAN.md §0.3).
            "torrent.stats" => {
                let prefixes: Vec<String> = params(p.get("prefixes").cloned().unwrap_or(Value::Array(vec![])))?;
                to_json(m.torrent_stats(prefixes).await.map_err(merr)?)
            }
            // { set: [{name, value}], reset: [name] } -> the values now in force: libtorrent
            // settings by name, until the engine restarts. For A/B tests; never over the web.
            "torrent.tune" => {
                let set = params(p.get("set").cloned().unwrap_or(Value::Array(vec![])))?;
                let reset: Vec<String> = params(p.get("reset").cloned().unwrap_or(Value::Array(vec![])))?;
                to_json(m.torrent_tune(set, reset).await.map_err(merr)?)
            }
            // { ids: [..], limit: bytes/s or null }: downloads' own speed limit.
            // { id, folder }: the files were moved to `folder`; link the row up to them and
            // carry on (a torrent is checked there). → the folder the row now uses.
            "locate" => {
                let folder = p.get("folder").and_then(Value::as_str).ok_or((INVALID_PARAMS, "missing folder".to_string()))?;
                to_json(m.locate_files(id_param(&p)?, std::path::Path::new(folder)).await.map_err(merr)?)
            }
            "set_limit" => {
                let ids: Vec<i64> = params(p.get("ids").cloned().unwrap_or(Value::Null))?;
                let limit = p.get("limit").and_then(Value::as_u64);
                to_json(m.set_download_limit(&ids, limit).map_err(merr)?)
            }
            // { id, links: [..] } → { trackers, mirrors } added
            "torrent.add_sources" => {
                let links: Vec<String> = params(p.get("links").cloned().unwrap_or(Value::Null))?;
                let (trackers, mirrors) = m.add_torrent_sources(id_param(&p)?, &links).await.map_err(merr)?;
                to_json(serde_json::json!({ "trackers": trackers, "mirrors": mirrors }))
            }
            // -> Vec<String>: public trackers from the community's current list, checked.
            "torrent.fresh_trackers" => to_json(m.fresh_trackers().await.map_err(merr)?),
            // { id }: hash the files again; pieces that fail are downloaded again.
            "torrent.recheck" => to_json(m.recheck_torrent(id_param(&p)?).await.map_err(merr)?),
            "download_again" => to_json(m.download_again(id_param(&p)?).await.map_err(merr)?),
            "torrent.reannounce" => to_json(m.reannounce_torrent(id_param(&p)?).await.map_err(merr)?),
            "torrent.magnet" => to_json(m.torrent_magnet(id_param(&p)?).await.map_err(merr)?),
            "torrent.export" => {
                let path = p.get("path").and_then(Value::as_str).ok_or((INVALID_PARAMS, "missing path".to_string()))?;
                to_json(m.export_torrent(id_param(&p)?, std::path::Path::new(path)).await.map_err(merr)?)
            }
            // { id } -> how many trackers that won't work again were removed.
            "torrent.remove_dead_trackers" => to_json(m.remove_dead_trackers(id_param(&p)?).await.map_err(merr)?),
            // { id, mode: "settings" | "always" | "never" }
            "torrent.set_seeding" => {
                let mode = p.get("mode").and_then(Value::as_str).ok_or((INVALID_PARAMS, "missing mode".to_string()))?.to_string();
                to_json(m.set_torrent_seeding(id_param(&p)?, &mode).await.map_err(merr)?)
            }
            // Shows the Windows admin prompt; never allowed over the web.
            "torrent.allow_firewall" => {
                let exe = m.torrent_engine_exe().ok_or((INTERNAL_ERROR, "torrents aren't available in this build".to_string()))?;
                tokio::task::spawn_blocking(move || sdm_platform::firewall::allow_app(&exe, "Super Download Manager (torrents)"))
                    .await
                    .map_err(|e| (INTERNAL_ERROR, e.to_string()))?
                    .map_err(|e| (INTERNAL_ERROR, e))?;
                to_json(torrent_network(m).await)
            }
            // -> StatusBar: counts, speed and limit, quota, adapter and kill switch, remote,
            // schedule, free space (looked up at most every 5 s). Poll it with the list.
            "status.bar" => to_json(m.status_bar()),
            // SpeedLimitChange { limit?, alt_limit?, alt? } -> SpeedLimit. Only the given
            // fields change; saved like settings.set (emits SettingsChanged).
            "speed.set" => {
                let c: SpeedLimitChange = params(p)?;
                to_json(m.set_speed_limit(c).map_err(merr)?)
            }
            // -> Option<TrayAnchor>: the tray icon's rectangle and its monitor's work area, in
            // physical pixels (null with no tray icon, e.g. --headless).
            "tray.rect" => to_json(self.tray_anchor()),
            // -> ShowTarget: which window the last ShowWindow event was for (the flyout after
            // a tray click). Used up by asking; a UI asks once per ShowWindow.
            "ui.show_target" => to_json(self.take_show_target()),
            // { uri }: a notification button was clicked (`sdm.exe "sdm-toast:…"`).
            "toast.activate" => {
                let uri = p.get("uri").and_then(Value::as_str).ok_or((INVALID_PARAMS, "missing uri".to_string()))?;
                self.activate_toast(uri);
                Ok(Value::Null)
            }
            "refresh_url" => {
                let url = p.get("url").and_then(Value::as_str).ok_or((INVALID_PARAMS, "missing url".to_string()))?;
                let headers: Option<Vec<(String, String)>> = match p.get("headers") {
                    Some(h) if !h.is_null() => Some(params(h.clone())?),
                    _ => None,
                };
                to_json(m.refresh_url(id_param(&p)?, url.to_string(), headers).map_err(merr)?)
            }
            "tools.status" => to_json(m.tools_status()),
            "tools.install_ffmpeg" => {
                let path = sdm_media::tools::install_ffmpeg(&m.http_client())
                    .await
                    .map_err(|e| (INTERNAL_ERROR, e.to_string()))?;
                to_json(path.to_string_lossy())
            }
            "tools.install_ytdlp" => to_json(m.install_ytdlp().await.map_err(merr)?),
            "quit" => {
                let _ = self.quit.send(());
                Ok(Value::Null)
            }
            _ => Err((METHOD_NOT_FOUND, format!("unknown method {method}"))),
        }
    }

    fn events(&self) -> broadcast::Receiver<Event> {
        self.manager.subscribe()
    }
}

#[cfg(test)]
mod tests;
