//! Download manager: catalog, queue/scheduler, global limits, progress batching, events.

use crate::store::{Record, Scope, Store};
use parking_lot::{Mutex, RwLock};
use sdm_engine::{
    ClientConfig, DownloadOptions, DownloadRequest, Job, Limiter, Outcome, Phase, Progress, SavedState,
    build_client, reqwest,
};
use sdm_proto::live::LogKind;
use sdm_proto::{AddRequest, DownloadId, DownloadInfo, Event, Rule, RuleOutcome, Segment, Settings, SiteProfile, Status, category_for};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use tokio::sync::{Notify, broadcast, watch};
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;

mod crawl;
mod ftp;
mod grabs;
mod live;
mod drives;
mod metered;
mod pages;
mod preview;
mod proxy;
mod quota;
mod sources;
mod speed_schedule;
mod status;
mod torrent;
mod watched;
pub use torrent::{TorrentDetails, is_torrent_link};
pub use preview::PreviewSource;
pub use proxy::{ProxyDecision, ProxyResolver};
pub use metered::CostProbe;
pub use grabs::MAX_LINKS;
pub use pages::{MAX_AT_ONCE, UrlOpener};
pub use sources::HF_LOGIN;
pub use status::{next_schedule, parse_hhmm};

#[derive(Debug, thiserror::Error)]
pub enum ManagerError {
    #[error("download {0} not found")]
    NotFound(DownloadId),
    #[error("invalid URL: {0}")]
    InvalidUrl(String),
    #[error("database error: {0}")]
    Db(#[from] rusqlite::Error),
    /// The caller's request is wrong (e.g. an unknown setting).
    #[error("{0}")]
    InvalidParams(String),
    #[error("{0}")]
    Other(String),
}

type Result<T> = std::result::Result<T, ManagerError>;

struct Running {
    cancel: CancellationToken,
    progress: watch::Receiver<Progress>,
    /// None while the run is being started (see [`Manager::start_launch`]), and once
    /// `shutdown` took it to wait for it.
    task: Option<JoinHandle<()>>,
    /// Which launch this run is (the task is handed only to its own run).
    seq: u64,
}

/// What [`Manager::start_launch`] needs from the entry, taken while the list was locked.
struct Launch {
    rec: Record,
    rules_probe: bool,
    sequential: bool,
    profile: Option<SiteProfile>,
    max_conn: usize,
    tx: watch::Sender<Progress>,
    cancel: CancellationToken,
    seq: u64,
}

struct Entry {
    rec: Record,
    run: Option<Running>,
    last_persist: Instant,
    /// Delete files once the running task has stopped.
    delete_after_stop: bool,
    removed: bool,
    /// Folder / name were chosen automatically (rules may still change them).
    auto_dest: bool,
    auto_name: bool,
    /// Rules depend on the real name/size/type: probe before starting.
    rules_probe: bool,
    /// Server connection limit already passed on to the site profiles.
    learned_limit: Option<usize>,
    /// Stopped by the kill switch: wait in the queue instead of pausing.
    hold_for_network: bool,
    /// "Watch while downloading": fill the file in order.
    sequential: bool,
    /// Speed chart and event log (details pane).
    live: live::EntryLive,
}

impl Entry {
    fn new(rec: Record) -> Self {
        Entry {
            rec,
            run: None,
            last_persist: Instant::now(),
            delete_after_stop: false,
            removed: false,
            auto_dest: false,
            auto_name: false,
            rules_probe: false,
            learned_limit: None,
            hold_for_network: false,
            sequential: false,
            live: Default::default(),
        }
    }
}

/// Addresses of the named adapter while it is up.
pub type AdapterProbe = fn(&str) -> Option<Vec<std::net::IpAddr>>;

/// (proxy, ignore system proxies, HTTP/2) of a site profile's client.
type ClientKey = (Option<String>, bool, bool);

pub struct Manager {
    entries: Mutex<BTreeMap<DownloadId, Entry>>,
    store: Store,
    events: broadcast::Sender<Event>,
    client: RwLock<reqwest::Client>,
    /// Handed out instead of any other client while the kill switch holds.
    blocked: reqwest::Client,
    global: Arc<Limiter>,
    settings: RwLock<Settings>,
    wake: Notify,
    /// Per-server connection permits (politeness cap shared by all downloads to a host).
    hosts: Mutex<std::collections::HashMap<String, Arc<tokio::sync::Semaphore>>>,
    /// Captured downloads waiting for the download-info dialog.
    pending: Mutex<std::collections::BTreeSet<DownloadId>>,
    /// Free-space probe handed to the engine (replaceable in tests).
    free_space: RwLock<fn(&Path) -> Option<u64>>,
    rules: RwLock<Vec<Rule>>,
    profiles: RwLock<Vec<SiteProfile>>,
    /// Looks up a network adapter's addresses (None = down); set by the service.
    adapter_probe: RwLock<Option<AdapterProbe>>,
    /// Address of the adapter downloads are bound to, while it is up.
    bound_ip: RwLock<Option<std::net::IpAddr>>,
    /// The bound adapter's global IPv6 addresses (torrents use them too).
    bound_v6: RwLock<Vec<std::net::IpAddr>>,
    /// The bound adapter is down and the kill switch holds all downloads.
    net_down: std::sync::atomic::AtomicBool,
    /// The service is shutting down: nothing new starts.
    stopping: std::sync::atomic::AtomicBool,
    queues: RwLock<Vec<sdm_proto::Queue>>,
    /// Speed limiters of queues that have one.
    queue_limiters: Mutex<std::collections::HashMap<String, Arc<Limiter>>>,
    /// Each limited download's own limiter, kept so a new limit applies while it runs.
    download_limiters: Mutex<std::collections::HashMap<DownloadId, Arc<Limiter>>>,
    /// Clients for site profiles with their own proxy / HTTP-2 choice: (proxy, direct, http2).
    clients: Mutex<std::collections::HashMap<ClientKey, reqwest::Client>>,
    /// Speed limiters shared by all downloads of a profiled site.
    site_limiters: Mutex<std::collections::HashMap<String, Arc<Limiter>>>,
    /// Opens a link in the user's browser; set by the service.
    url_opener: RwLock<Option<UrlOpener>>,
    /// Looks up the proxy per URL (proxy modes "auto" / "pac"); set by the service.
    proxy_resolver: RwLock<Option<ProxyResolver>>,
    /// Waiting rows whose pages are being opened a few at a time.
    pages: Mutex<pages::Pages>,
    /// Link lists open in the Link Grabber.
    grabs: Mutex<grabs::Grabs>,
    /// Site logins given this session (host → credentials).
    logins: Mutex<std::collections::HashMap<String, sdm_engine::Credentials>>,
    login_store: RwLock<Option<LoginStore>>,
    quota: Mutex<quota::Quota>,
    /// Metered connection state and policy.
    metered: Mutex<metered::Metered>,
    /// Drives and shares that went away while downloads needed them.
    drives: Mutex<drives::Drives>,
    /// Watched folders' scanning state.
    watched: Mutex<watched::Watch>,
    /// The torrent engine (sidecar), started on first use.
    torrents: torrent::Torrents,
    /// Speed charts, connection snapshots, status-bar cache.
    live: live::LiveState,
    /// Held by [`Manager::update_settings`] from reading the settings to saving them.
    settings_update: Mutex<()>,
    /// Numbers the runs (see [`Running::seq`]).
    launch_seq: std::sync::atomic::AtomicU64,
    /// Row updates made with the entry list locked, written in order right after it is
    /// released (see [`Manager::flush_writes`]).
    pending_writes: Mutex<Vec<Record>>,
    /// Held while rows are written, so they reach the database in the order they were made.
    db_writes: Mutex<()>,
    /// Gets every `Finished` event once (see [`Manager::take_finished_receiver`]).
    finished_tx: Mutex<Option<tokio::sync::mpsc::UnboundedSender<DownloadInfo>>>,
}

/// Where saved site logins live (the service plugs in the Windows Credential Manager).
#[derive(Clone, Copy)]
pub struct LoginStore {
    pub load: fn(&str) -> Option<(String, String)>,
    pub save: fn(&str, &str, &str) -> std::io::Result<()>,
    pub delete: fn(&str),
}

/// How a download task ended, across all download kinds.
#[allow(clippy::large_enum_variant)] // one value per finished download
enum Done {
    Completed { path: PathBuf, size: u64 },
    Paused { state: Option<SavedState> },
    /// Out of disk space: kept paused (not failed) so it can continue once space is freed.
    NoSpace(String),
    /// The folder's drive or share may be gone: wait for it if so (see `drives.rs`).
    NoDrive(String),
    /// The link gave a page, a browser check or an expired answer: wait for a fresh link
    /// from the browser instead of failing.
    NeedsLink(String),
    /// The site asks for a user name and password: (message, realm).
    NeedsLogin(String, Option<String>),
    Failed(String),
}

impl From<sdm_engine::Result<Outcome>> for Done {
    fn from(r: sdm_engine::Result<Outcome>) -> Self {
        match r {
            Ok(Outcome::Completed { path, size }) => Done::Completed { path, size },
            Ok(Outcome::Paused { state }) => Done::Paused { state: Some(state) },
            Err(sdm_engine::Error::Cancelled) => Done::Paused { state: None },
            Err(e) if e.is_disk_full() => Done::NoSpace(e.to_string()),
            Err(e) if e.is_drive_missing() => Done::NoDrive(e.to_string()),
            Err(e) if e.needs_new_link() => Done::NeedsLink(e.to_string()),
            Err(e @ sdm_engine::Error::AuthRequired { .. }) => {
                let realm = match &e {
                    sdm_engine::Error::AuthRequired { realm, .. } => realm.clone(),
                    _ => None,
                };
                Done::NeedsLogin(e.to_string(), realm)
            }
            Err(e) => Done::Failed(e.to_string()),
        }
    }
}

impl From<sdm_engine::Result<sdm_media::MediaOutcome>> for Done {
    fn from(r: sdm_engine::Result<sdm_media::MediaOutcome>) -> Self {
        match r {
            Ok(sdm_media::MediaOutcome::Completed { path, size }) => Done::Completed { path, size },
            Ok(sdm_media::MediaOutcome::Paused) | Err(sdm_engine::Error::Cancelled) => Done::Paused { state: None },
            Err(e) if e.is_disk_full() => Done::NoSpace(e.to_string()),
            Err(e) if e.is_drive_missing() => Done::NoDrive(e.to_string()),
            Err(e) if e.needs_new_link() => Done::NeedsLink(e.to_string()),
            Err(e) => Done::Failed(e.to_string()),
        }
    }
}

/// Check and complete a queue list: names, unique ids, sane numbers, "main" first.
fn normalize_queues(list: Vec<sdm_proto::Queue>) -> Result<Vec<sdm_proto::Queue>> {
    let mut out: Vec<sdm_proto::Queue> = Vec::new();
    for mut q in list {
        q.name = q.name.trim().to_string();
        if q.id.trim().is_empty() {
            q.id = queue_id(&q.name);
        }
        if q.id == sdm_proto::MAIN_QUEUE && q.name.is_empty() {
            q.name = "Main".into();
        }
        if q.name.is_empty() {
            return Err(ManagerError::Other("every queue needs a name".into()));
        }
        if out.iter().any(|o| o.id == q.id || o.name.eq_ignore_ascii_case(&q.name)) {
            return Err(ManagerError::Other(format!("there are two queues called \"{}\"", q.name)));
        }
        q.speed_limit = q.speed_limit.filter(|&n| n > 0);
        q.max_active = q.max_active.min(64);
        out.push(q);
    }
    Ok(with_main_queue(out))
}

/// The list with "main" first (added if missing).
fn with_main_queue(mut list: Vec<sdm_proto::Queue>) -> Vec<sdm_proto::Queue> {
    match list.iter().position(|q| q.id == sdm_proto::MAIN_QUEUE) {
        Some(0) => {}
        Some(i) => {
            let m = list.remove(i);
            list.insert(0, m);
        }
        None => list.insert(0, sdm_proto::Queue { id: sdm_proto::MAIN_QUEUE.into(), name: "Main".into(), ..Default::default() }),
    }
    list
}

/// "Night downloads" → "night-downloads".
fn queue_id(name: &str) -> String {
    let mut id = String::new();
    for c in name.trim().to_lowercase().chars() {
        if c.is_alphanumeric() {
            id.push(c);
        } else if !id.ends_with('-') && !id.is_empty() {
            id.push('-');
        }
    }
    let id = id.trim_end_matches('-').to_string();
    if id.is_empty() { format!("q{}", now_ms() % 1_000_000) } else { id }
}

/// Normalise and check site profiles (one per site, usable proxies, sane numbers).
fn validate_profiles(list: &mut [SiteProfile]) -> Result<()> {
    let mut seen = std::collections::HashSet::new();
    for p in list.iter_mut() {
        p.site = SiteProfile::normalize_site(&p.site);
        if p.site.is_empty() || !p.site.contains(|c: char| c.is_ascii_alphanumeric()) {
            return Err(ManagerError::Other("each site profile needs a site, e.g. example.com".into()));
        }
        if !seen.insert(p.site.clone()) {
            return Err(ManagerError::Other(format!("{} has two profiles", p.site)));
        }
        for v in [&mut p.proxy, &mut p.user_agent, &mut p.folder] {
            if v.as_deref().is_some_and(|x| x.trim().is_empty()) {
                *v = None;
            }
        }
        if let Some(px) = p.proxy.as_deref().filter(|x| !x.eq_ignore_ascii_case("direct")) {
            sdm_engine::reqwest::Proxy::all(px).map_err(|e| ManagerError::Other(format!("{}: bad proxy {px}: {e}", p.site)))?;
        }
        // Same folder rules as download rules: no "..", reserved names or bad characters.
        p.folder = p.folder.as_deref().map(sdm_rules::clean_folder).filter(|f| !f.is_empty());
        p.max_connections = p.max_connections.map(|n| n.clamp(1, 32));
        p.per_server = p.per_server.map(|n| n.clamp(1, 64));
        p.speed_limit = p.speed_limit.filter(|&n| n > 0);
    }
    Ok(())
}

/// `base` plus the actions in `more` it doesn't already have, in order.
fn merge_post(mut base: Vec<sdm_proto::PostAction>, more: &[sdm_proto::PostAction]) -> Vec<sdm_proto::PostAction> {
    for a in more {
        if !base.contains(a) {
            base.push(a.clone());
        }
    }
    base
}

fn now_ms() -> i64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_millis() as i64).unwrap_or(0)
}

fn client_for(s: &Settings, local_address: Option<std::net::IpAddr>) -> reqwest::Client {
    let (proxy, direct, allow_http2) = proxy::global_key(s);
    let cfg = ClientConfig { allow_http2, proxy, direct, local_address, ..Default::default() };
    build_client(&cfg).unwrap_or_else(|e| {
        tracing::error!(error = %e, "invalid client settings; using defaults");
        build_client(&ClientConfig::default()).expect("default client")
    })
}

/// While the kill switch holds, every request goes through this proxy, which can't be
/// reached (connecting to 0.0.0.0 fails at once), so nothing uses the real network.
const BLOCKED_PROXY: &str = "http://0.0.0.0:9";

/// What anything that would go online says while the kill switch holds.
pub(crate) const NET_HELD: &str = "the VPN adapter is down; the kill switch holds network traffic";

/// The client used while the kill switch holds: every request fails.
fn blocked_client() -> reqwest::Client {
    let cfg = ClientConfig { proxy: Some(BLOCKED_PROXY.into()), local_address: Some(std::net::Ipv4Addr::LOCALHOST.into()), ..Default::default() };
    build_client(&cfg).expect("blocked client")
}

/// A global IPv6 address (2000::/3): not link-local, unique-local or loopback.
fn is_global_v6(ip: &std::net::IpAddr) -> bool {
    matches!(ip, std::net::IpAddr::V6(v6) if (v6.segments()[0] & 0xe000) == 0x2000)
}

/// yt-dlp's network policy from a client key's (proxy, direct) and the bound address.
fn tool_net(proxy: Option<String>, direct: bool, bound: Option<std::net::IpAddr>) -> sdm_media::ytdlp::ToolNet {
    sdm_media::ytdlp::ToolNet {
        // "Direct" must also stop yt-dlp from taking the Windows proxy: an empty --proxy.
        proxy: if direct { Some(String::new()) } else { proxy },
        source_address: bound,
    }
}

/// An existing download or file that a new download would duplicate.
#[derive(Debug, Clone, PartialEq)]
pub enum Duplicate {
    Download(Box<DownloadInfo>),
    /// A file of that name is already in the folder (not in the list).
    File(PathBuf),
}

/// URL identity for duplicate checks: no fragment, no surrounding whitespace.
fn url_key(u: &str) -> String {
    let u = u.trim();
    u.split_once('#').map_or(u, |(a, _)| a).to_string()
}

fn same_dir(a: &str, b: &str) -> bool {
    let norm = |p: &str| p.trim_end_matches(['/', '\\']).replace('/', "\\").to_lowercase();
    norm(a) == norm(b)
}

pub fn default_download_dir() -> String {
    let home = std::env::var("USERPROFILE").or_else(|_| std::env::var("HOME")).unwrap_or_else(|_| ".".into());
    Path::new(&home).join("Downloads").to_string_lossy().into_owned()
}

impl Manager {
    /// Load the catalog and settings. Downloads that were running or waiting when SDM
    /// stopped (quit, update, reboot, crash) carry on, unless `start_paused`; the ones the
    /// user paused stay paused. `shutdown` stores running downloads as queued for this.
    pub fn new(store: Store) -> Result<Arc<Self>> {
        let mut settings = store.load_settings().unwrap_or_default();
        settings.normalize_proxy_mode();
        if settings.download_dir.is_empty() {
            settings.download_dir = default_download_dir();
        }
        let mut entries = BTreeMap::new();
        for mut rec in store.load_all()? {
            if rec.info.status == Status::Downloading || rec.info.status == Status::Queued {
                rec.info.status = if settings.start_paused { Status::Paused } else { Status::Queued };
                store.update(&rec)?;
            }
            // Refresh progress from the engine's state file, which is more recent than the DB.
            if let Some(sp) = &rec.state_path
                && let Ok(s) = SavedState::load(Path::new(sp)) {
                    rec.info.downloaded = s.downloaded();
                    // Written by an older SDM, with cookies or a password in it: write it
                    // again without (resuming takes them from the record).
                    if s.has_secrets()
                        && let Err(e) = s.save()
                    {
                        tracing::warn!(error = %e, path = %sp, "could not rewrite a state file without its secrets");
                    }
                }
            entries.insert(rec.info.id, Entry::new(rec));
        }
        let rules = store.load_rules();
        let profiles = store.load_profiles();
        let store_queues = store.load_queues();
        let (events, _) = broadcast::channel(256);
        let m = Arc::new(Self {
            entries: Mutex::new(entries),
            store,
            events,
            client: RwLock::new(client_for(&settings, None)),
            blocked: blocked_client(),
            adapter_probe: RwLock::new(None),
            bound_ip: RwLock::new(None),
            bound_v6: RwLock::new(Vec::new()),
            net_down: std::sync::atomic::AtomicBool::new(false),
            stopping: std::sync::atomic::AtomicBool::new(false),
            global: Arc::new(Limiter::new(settings.speed_limit().effective)),
            settings: RwLock::new(settings),
            wake: Notify::new(),
            hosts: Mutex::new(Default::default()),
            pending: Mutex::new(Default::default()),
            free_space: RwLock::new(sdm_engine::fileio::free_space),
            rules: RwLock::new(rules),
            profiles: RwLock::new(profiles),
            queues: RwLock::new(with_main_queue(store_queues)),
            queue_limiters: Mutex::new(Default::default()),
            download_limiters: Mutex::new(Default::default()),
            clients: Mutex::new(Default::default()),
            site_limiters: Mutex::new(Default::default()),
            url_opener: RwLock::new(None),
            proxy_resolver: RwLock::new(None),
            pages: Mutex::new(Default::default()),
            grabs: Mutex::new(Default::default()),
            logins: Mutex::new(Default::default()),
            login_store: RwLock::new(None),
            quota: Mutex::new(Default::default()),
            metered: Mutex::new(Default::default()),
            drives: Mutex::new(Default::default()),
            watched: Mutex::new(Default::default()),
            torrents: Default::default(),
            live: Default::default(),
            settings_update: Mutex::new(()),
            launch_seq: Default::default(),
            pending_writes: Mutex::new(Vec::new()),
            db_writes: Mutex::new(()),
            finished_tx: Mutex::new(None),
        });
        Ok(m)
    }

    /// Spawn the scheduler and progress ticker. Must be called inside a Tokio runtime.
    pub fn start(self: &Arc<Self>) {
        let me = self.clone();
        tokio::spawn(async move {
            loop {
                me.check_network();
                me.check_quota();
                me.check_metered();
                me.check_drives();
                me.check_speed_schedule();
                me.check_watch_folders();
                me.schedule();
                tokio::select! {
                    _ = me.wake.notified() => {}
                    _ = tokio::time::sleep(Duration::from_secs(1)) => {}
                }
            }
        });
        let me = self.clone();
        tokio::spawn(async move {
            let mut iv = tokio::time::interval(Duration::from_secs(3600));
            loop {
                iv.tick().await;
                if let Err(e) = me.archive_old() {
                    tracing::warn!(error = %e, "could not move old downloads to history");
                }
            }
        });
        let me = self.clone();
        tokio::spawn(async move {
            let mut iv = tokio::time::interval(Duration::from_millis(250));
            loop {
                iv.tick().await;
                me.tick();
            }
        });
    }

    /// Test hook: pretend the disk has this much free space.
    #[doc(hidden)]
    pub fn set_free_space_probe(&self, f: fn(&Path) -> Option<u64>) {
        *self.free_space.write() = f;
    }

    pub fn subscribe(&self) -> broadcast::Receiver<Event> {
        self.events.subscribe()
    }

    fn emit(&self, e: Event) {
        let _ = self.events.send(e);
    }

    /// A channel that gets every finished download (completed or failed) exactly once, in
    /// order, however slowly it is read: unlike [`Manager::subscribe`], nothing is dropped
    /// when the reader falls behind. Only finishes after the first call are sent; there is
    /// one receiver (a second call replaces the first).
    pub fn take_finished_receiver(&self) -> tokio::sync::mpsc::UnboundedReceiver<DownloadInfo> {
        let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
        *self.finished_tx.lock() = Some(tx);
        rx
    }

    fn emit_finished(&self, download: DownloadInfo) {
        {
            let mut tx = self.finished_tx.lock();
            if tx.as_ref().is_some_and(|t| t.send(download.clone()).is_err()) {
                *tx = None; // the receiver is gone
            }
        }
        self.emit(Event::Finished { download });
    }

    /// Note a row update made with the entry list locked; [`Manager::flush_writes`] writes
    /// it once the lock is released.
    fn queue_write(&self, rec: &Record) {
        self.pending_writes.lock().push(rec.clone());
    }

    /// Write the noted row updates, in order, in one transaction (the last one per row).
    /// Called after the entry list is unlocked; the caller's own updates are written when it
    /// returns (another caller may have written them first).
    fn flush_writes(&self) {
        let _order = self.db_writes.lock();
        self.write_pending();
    }

    /// With `db_writes` held.
    fn write_pending(&self) {
        let rows = std::mem::take(&mut *self.pending_writes.lock());
        if rows.is_empty() {
            return;
        }
        let mut seen = std::collections::HashSet::new();
        let mut last: Vec<Record> = rows.into_iter().rev().filter(|r| seen.insert(r.info.id)).collect();
        last.reverse();
        if let Err(e) = self.store.update_many(&last) {
            tracing::warn!(error = %e, rows = last.len(), "could not save download rows");
        }
    }

    /// Write one row now, after any noted earlier (callers that report database errors).
    fn write_now(&self, rec: &Record) -> rusqlite::Result<()> {
        let _order = self.db_writes.lock();
        self.write_pending();
        self.store.update(rec)
    }

    pub fn settings(&self) -> Settings {
        self.settings.read().clone()
    }

    pub fn set_settings(&self, mut s: Settings) -> Result<Settings> {
        if s.download_dir.trim().is_empty() {
            s.download_dir = default_download_dir();
        }
        s.max_active_downloads = s.max_active_downloads.clamp(1, 64);
        s.max_connections = s.max_connections.clamp(1, 32);
        s.max_connections_per_server = s.max_connections_per_server.clamp(1, 64);
        s.normalize_proxy_mode();
        let old = self.settings.read().clone();
        if proxy::global_key(&old) != proxy::global_key(&s) {
            *self.client.write() = client_for(&s, *self.bound_ip.read());
            self.clients.lock().clear();
        }
        self.global.set_rate(s.speed_limit().effective);
        if old.max_connections_per_server != s.max_connections_per_server {
            self.hosts.lock().clear();
        }
        self.store.save_settings(&s)?;
        *self.settings.write() = s.clone();
        self.emit(Event::SettingsChanged { settings: s.clone() });
        // A torrent engine that kept stopping may be tried again with these.
        self.torrents.reset_restarts();
        self.push_torrent_settings();
        if old.metered_action != s.metered_action {
            self.apply_cost(self.net_cost());
        }
        self.wake.notify_one();
        if old.history_after_days != s.history_after_days {
            self.archive_old()?;
        }
        Ok(s)
    }

    /// Change only the settings named in `patch` (a JSON object of setting name → new
    /// value), keeping every other one as it is now, then check and save them like
    /// [`Manager::set_settings`]. Returns all settings. An unknown name or a value of the
    /// wrong type is an error naming it, and then nothing changes.
    pub fn update_settings(&self, patch: serde_json::Value) -> Result<Settings> {
        let serde_json::Value::Object(patch) = patch else {
            return Err(ManagerError::InvalidParams("settings.update takes an object of the settings to change".into()));
        };
        // One update at a time, each merged into the newest settings, so two quick ones
        // (the UI saves every change at once) can't undo each other.
        let _one = self.settings_update.lock();
        let current = self.settings();
        let mut merged = serde_json::to_value(&current).map_err(|e| ManagerError::Other(e.to_string()))?;
        let Some(obj) = merged.as_object_mut() else { return Err(ManagerError::Other("settings aren't an object".into())) };
        let unknown: Vec<&str> = patch.keys().filter(|k| !obj.contains_key(k.as_str())).map(String::as_str).collect();
        if !unknown.is_empty() {
            return Err(ManagerError::InvalidParams(format!("unknown setting(s): {}", unknown.join(", "))));
        }
        for (k, v) in &patch {
            // Each value on its own first, so the error names the setting.
            let mut one = obj.clone();
            one.insert(k.clone(), v.clone());
            if let Err(e) = serde_json::from_value::<Settings>(serde_json::Value::Object(one)) {
                return Err(ManagerError::InvalidParams(format!("{k}: {e}")));
            }
        }
        for (k, v) in patch {
            obj.insert(k, v);
        }
        let new: Settings = serde_json::from_value(merged).map_err(|e| ManagerError::InvalidParams(e.to_string()))?;
        self.set_settings(new)
    }

    // ------------------------------------------------------------------ history

    /// Move downloads that finished more than `history_after_days` ago out of the list and
    /// into History (still searchable; files untouched). Returns how many moved.
    pub fn archive_old(&self) -> Result<usize> {
        let days = self.settings.read().history_after_days;
        if days == 0 {
            return Ok(0);
        }
        self.archive_finished_before(now_ms() - i64::from(days) * 86_400_000)
    }

    /// Move every download completed before `cutoff` (unix ms) to History.
    pub fn archive_finished_before(&self, cutoff: i64) -> Result<usize> {
        let (ids, torrents): (Vec<DownloadId>, Vec<Record>) = {
            let mut entries = self.entries.lock();
            let ids: Vec<DownloadId> = entries
                .values()
                .filter(|e| !e.removed && e.run.is_none() && e.rec.info.status == Status::Completed)
                .filter(|e| e.rec.info.completed_at.unwrap_or(e.rec.info.created_at) < cutoff)
                .map(|e| e.rec.info.id)
                .collect();
            if ids.is_empty() {
                return Ok(0);
            }
            self.store.archive(&ids)?;
            let mut torrents = Vec::new();
            for id in &ids {
                if let Some(e) = entries.remove(id)
                    && e.rec.info.kind == "torrent"
                {
                    torrents.push(e.rec);
                }
            }
            (ids, torrents)
        };
        // A seeding torrent leaves the engine with its row (its files stay): nothing in
        // History could show or stop it.
        for rec in &torrents {
            self.forget_unlisted_torrent(rec, false);
        }
        for &id in &ids {
            self.emit(Event::Removed { id });
        }
        Ok(ids.len())
    }

    /// Search the list and History with the [`sdm_proto::query`] language, newest first.
    /// List entries come from memory, so their progress is current.
    pub fn search(&self, text: &str, history_only: bool, limit: usize) -> Result<Vec<DownloadInfo>> {
        let q = sdm_proto::query::Query::parse(text, now_ms());
        let scope = if history_only { Scope::History } else { Scope::All };
        let mut found = self.store.search(&q, scope, limit)?;
        if !history_only {
            let entries = self.entries.lock();
            found.retain_mut(|d| match entries.get(&d.id) {
                Some(e) if e.removed => false,
                Some(e) => {
                    *d = e.rec.info.clone();
                    q.matches(d)
                }
                None => true,
            });
        }
        Ok(found)
    }

    /// Forget History entries older than `days` (None = all of History). Files stay on disk.
    pub fn clear_history(&self, older_than_days: Option<u32>) -> Result<usize> {
        let before = older_than_days.map(|d| now_ms() - i64::from(d) * 86_400_000);
        let torrents = self.store.history_torrents(before)?;
        let n = self.store.purge_history(before)?;
        // Torrents moved to History by an older SDM may still be in the engine.
        for t in torrents {
            if let Some(tid) = t.strip_prefix("torrent:") {
                self.forget_unlisted_id(sdm_torrent::TorrentId(tid.to_string()), false);
            }
        }
        Ok(n)
    }

    pub fn remove_from_history(&self, id: DownloadId) -> Result<()> {
        let Some((rec, true)) = self.store.get(id)? else { return Err(ManagerError::NotFound(id)) };
        if !self.store.delete_history(id)? {
            return Err(ManagerError::NotFound(id));
        }
        self.forget_unlisted_torrent(&rec, false);
        Ok(())
    }

    pub fn history_count(&self) -> Result<u64> {
        Ok(self.store.history_count()?)
    }

    // ------------------------------------------------------------------ site profiles

    pub fn profiles(&self) -> Vec<SiteProfile> {
        self.profiles.read().clone()
    }

    /// Replace all site profiles (validated: a site, a usable proxy, one profile per site).
    pub fn set_profiles(&self, mut list: Vec<SiteProfile>) -> Result<Vec<SiteProfile>> {
        validate_profiles(&mut list)?;
        self.store.save_profiles(&list)?;
        *self.profiles.write() = list.clone();
        self.clients.lock().clear();
        self.site_limiters.lock().clear();
        self.hosts.lock().clear();
        Ok(list)
    }

    // ------------------------------------------------------------------ network binding (4.8)

    /// Set how adapters are looked up (the service passes `sdm_platform::adapter_addrs`).
    pub fn set_adapter_probe(&self, probe: AdapterProbe) {
        *self.adapter_probe.write() = Some(probe);
        self.wake.notify_one();
    }

    /// Whether the kill switch currently holds downloads.
    pub fn network_held(&self) -> bool {
        self.net_down.load(std::sync::atomic::Ordering::SeqCst)
    }

    /// Follow the bound adapter (called every second): rebind when its address changes;
    /// with the kill switch on, stop everything while it's gone and restart when it's back.
    fn check_network(self: &Arc<Self>) {
        use std::sync::atomic::Ordering::SeqCst;
        let (bind, kill_switch) = {
            let s = self.settings.read();
            (s.bind_adapter.clone().filter(|n| !n.trim().is_empty()), s.kill_switch)
        };
        let probe = *self.adapter_probe.read();
        let (ip, held, v6) = match (bind.as_deref(), probe) {
            (Some(name), Some(probe)) => {
                let ips = probe(name).unwrap_or_default();
                let v6: Vec<std::net::IpAddr> = ips.iter().copied().filter(is_global_v6).collect();
                let ip = ips.into_iter().next();
                (ip, ip.is_none() && kill_switch, v6)
            }
            _ => (None, false, Vec::new()),
        };
        let mut changed = false;
        if *self.bound_v6.read() != v6 {
            *self.bound_v6.write() = v6;
            changed = true;
        }
        // Holding starts before the binding is dropped, and ends only after the new
        // binding is in place, so no request in between can take the unbound route.
        let was = self.net_down.load(SeqCst);
        if held {
            self.net_down.store(true, SeqCst);
        }
        if ip != *self.bound_ip.read() {
            *self.bound_ip.write() = ip;
            *self.client.write() = client_for(&self.settings(), ip);
            self.clients.lock().clear();
            tracing::info!(?ip, "download network binding changed");
            changed = true;
        }
        if !held {
            self.net_down.store(false, SeqCst);
        }
        // The torrent engine follows the new address and the kill switch too.
        if changed || held != was {
            self.push_torrent_settings();
        }
        if held && !was {
            let name = bind.unwrap_or_default();
            let mut n = 0;
            {
                let mut entries = self.entries.lock();
                for e in entries.values_mut().filter(|e| !e.removed) {
                    let Some(r) = &e.run else { continue };
                    e.hold_for_network = true;
                    r.cancel.cancel();
                    n += 1;
                    e.note(LogKind::Waiting, format!("{name} is disconnected: stopped by the kill switch until it's back"), true);
                }
            }
            tracing::warn!(adapter = %name, stopped = n, "kill switch: adapter down");
            self.activity(0, format!("{name} is disconnected: {n} download(s) stopped and waiting (kill switch). They continue when it's back."), true);
        } else if !held && was {
            self.activity(0, "The network adapter is back: downloads continue.".into(), false);
            self.wake.notify_one();
        }
    }

    // ------------------------------------------------------------------ queues

    pub fn queues(&self) -> Vec<sdm_proto::Queue> {
        self.queues.read().clone()
    }

    /// Replace the queue list. "main" always exists (first); ids are made from names when
    /// missing; downloads of a removed queue move to "main".
    pub fn set_queues(&self, list: Vec<sdm_proto::Queue>) -> Result<Vec<sdm_proto::Queue>> {
        let out = normalize_queues(list)?;
        self.apply_queues(out)
    }

    fn apply_queues(&self, out: Vec<sdm_proto::Queue>) -> Result<Vec<sdm_proto::Queue>> {
        let removed: Vec<String> =
            self.queues.read().iter().filter(|o| !out.iter().any(|q| q.id == o.id)).map(|q| q.id.clone()).collect();
        self.store.save_queues(&out)?;
        *self.queues.write() = out.clone();
        self.queue_limiters.lock().clear();
        let mut moved = Vec::new();
        for id in removed {
            self.store.requeue(&id, sdm_proto::MAIN_QUEUE)?;
            for e in self.entries.lock().values_mut().filter(|e| e.rec.info.queue == id) {
                e.rec.info.queue = sdm_proto::MAIN_QUEUE.into();
                moved.push(e.rec.info.clone());
            }
        }
        if !moved.is_empty() {
            self.emit(Event::Updated { downloads: moved });
        }
        self.wake.notify_one();
        Ok(out)
    }

    /// Move downloads to another queue. Running ones keep running.
    pub fn move_to_queue(&self, ids: &[DownloadId], queue: &str) -> Result<()> {
        if !self.queues.read().iter().any(|q| q.id == queue) {
            return Err(ManagerError::Other(format!("there is no queue \"{queue}\"")));
        }
        let mut changed = Vec::new();
        {
            let mut entries = self.entries.lock();
            for id in ids {
                let e = entries.get_mut(id).filter(|e| !e.removed).ok_or(ManagerError::NotFound(*id))?;
                if e.rec.info.queue != queue {
                    e.rec.info.queue = queue.to_string();
                    self.write_now(&e.rec)?;
                    changed.push(e.rec.info.clone());
                }
            }
        }
        if !changed.is_empty() {
            self.emit(Event::Updated { downloads: changed });
        }
        self.wake.notify_one();
        Ok(())
    }

    /// Give downloads their own speed limit (bytes/s; `None` or 0 removes it). Running ones
    /// follow at once; one that had no limit picks it up within a second (it restarts from
    /// where it is).
    pub fn set_download_limit(self: &Arc<Self>, ids: &[DownloadId], limit: Option<u64>) -> Result<()> {
        let limit = limit.filter(|v| *v > 0);
        let mut changed = Vec::new();
        {
            let mut entries = self.entries.lock();
            for id in ids {
                let e = entries.get_mut(id).ok_or(ManagerError::NotFound(*id))?;
                if e.rec.info.speed_limit == limit {
                    continue;
                }
                e.rec.info.speed_limit = limit;
                self.write_now(&e.rec)?;
                let limiter = self.download_limiters.lock().get(id).cloned();
                match limiter {
                    // Its limiter is in place: just change the rate (0 = no limit).
                    Some(l) => l.set_rate(limit.unwrap_or(0)),
                    // Running without one (or a video page, whose yt-dlp got the old rate):
                    // restart it from where it is, with the new limit. Torrents have none.
                    None if e.rec.info.kind != "torrent" => {
                        if let Some(r) = &e.run {
                            e.hold_for_network = true;
                            r.cancel.cancel();
                        }
                    }
                    None => {}
                }
                changed.push(e.rec.info.clone());
            }
        }
        if !changed.is_empty() {
            self.emit(Event::Updated { downloads: changed });
            self.wake.notify_one();
        }
        Ok(())
    }

    fn queue_limiter(&self, queue: &str) -> Option<Arc<Limiter>> {
        let rate = self.queues.read().iter().find(|q| q.id == queue)?.speed_limit?;
        Some(self.queue_limiters.lock().entry(queue.to_string()).or_insert_with(|| Arc::new(Limiter::new(rate))).clone())
    }

    // ------------------------------------------------------------------ import / backup

    /// Add downloads read from another download manager, paused. Links already in the
    /// list, and files that already exist where they would be saved, are skipped.
    pub fn import(&self, items: Vec<sdm_proto::ImportItem>) -> sdm_proto::ImportReport {
        let mut rep = sdm_proto::ImportReport { found: items.len(), ..Default::default() };
        let mut known: std::collections::HashSet<String> =
            self.entries.lock().values().filter(|e| !e.removed).map(|e| url_key(&e.rec.info.url)).collect();
        for it in items {
            let key = url_key(&it.url);
            let on_disk = match (&it.dest_dir, &it.file_name) {
                (Some(d), Some(n)) => Path::new(d).join(n).exists(),
                _ => false,
            };
            if known.contains(&key) || on_disk {
                rep.duplicates += 1;
                continue;
            }
            let req = AddRequest {
                url: it.url.clone(),
                dest_dir: it.dest_dir,
                file_name: it.file_name,
                referer: it.referer,
                headers: it.headers,
                checksum: it.checksum,
                start: false,
                source: Some("import".into()),
                confirm: Some(false),
                on_duplicate: Some("rename".into()),
                ..Default::default()
            };
            match self.add(req) {
                Ok(_) => {
                    rep.added += 1;
                    known.insert(key);
                }
                Err(e) => rep.failed.push(format!("{}: {e}", it.url)),
            }
        }
        rep
    }

    /// Settings, rules and site profiles as one file.
    pub fn export_backup(&self) -> sdm_proto::Backup {
        sdm_proto::Backup {
            format: "sdm-backup".into(),
            version: 1,
            app_version: env!("CARGO_PKG_VERSION").into(),
            created_at: now_ms(),
            settings: self.settings(),
            rules: self.rules(),
            profiles: self.profiles(),
            queues: self.queues(),
        }
    }

    /// Restore a backup. Everything is checked before anything changes. For safety the
    /// list of programs rules may run is never taken from a file: it stays as it is.
    /// Returns a short description of what was restored.
    pub fn import_backup(&self, b: sdm_proto::Backup) -> Result<String> {
        if b.format != "sdm-backup" {
            return Err(ManagerError::Other("this isn't an SDM settings backup".into()));
        }
        if b.version > 1 {
            return Err(ManagerError::Other(format!("this backup is from a newer SDM (format {}); update SDM first", b.version)));
        }
        for (i, r) in b.rules.iter().enumerate() {
            sdm_rules::validate(r).map_err(|e| ManagerError::Other(format!("rule {} ({}): {e}", i + 1, r.name)))?;
        }
        let mut profiles = b.profiles;
        validate_profiles(&mut profiles)?;
        let queues = if b.queues.is_empty() { None } else { Some(normalize_queues(b.queues)?) };
        let current = self.settings();
        let mut s = b.settings;
        let programs_dropped = s.allowed_programs.iter().any(|p| !current.allowed_programs.contains(p));
        s.allowed_programs = current.allowed_programs.clone();
        let mut notes = Vec::new();
        // Nor is remote control (web UI on, its address and token) or the folders SDM
        // takes files from: a file must not open SDM to the network or feed it downloads.
        let remote = (s.web_enabled, &s.web_bind, s.web_port, &s.web_token, &s.watch_folders)
            != (current.web_enabled, &current.web_bind, current.web_port, &current.web_token, &current.watch_folders);
        s.web_enabled = current.web_enabled;
        s.web_bind = current.web_bind.clone();
        s.web_port = current.web_port;
        s.web_token = current.web_token.clone();
        s.watch_folders = current.watch_folders.clone();
        if remote {
            notes.push("remote access and watched folders were not restored; set them in Settings".to_string());
        }
        if !s.download_dir.is_empty() && !Path::new(&s.download_dir).is_dir() {
            notes.push(format!("kept your download folder ({} doesn't exist here)", s.download_dir));
            s.download_dir = current.download_dir.clone();
        }
        if programs_dropped {
            notes.push("allowed programs were not restored; add them again in Settings › After download".into());
        }
        let (nr, np) = (b.rules.len(), profiles.len());
        self.set_rules(b.rules)?;
        self.set_profiles(profiles)?;
        if let Some(q) = queues {
            self.apply_queues(q)?;
        }
        self.set_settings(s)?;
        let mut msg = format!("Restored settings, {nr} rule(s) and {np} site profile(s)");
        if !notes.is_empty() {
            msg.push_str("; ");
            msg.push_str(&notes.join("; "));
        }
        Ok(msg)
    }

    /// The most specific enabled profile for `url`'s host.
    pub fn profile_for(&self, url: &str) -> Option<SiteProfile> {
        let host = url::Url::parse(url).ok()?.host_str()?.to_ascii_lowercase();
        self.profiles
            .read()
            .iter()
            .filter(|p| p.enabled && p.matches_host(&host))
            .max_by_key(|p| p.site.len())
            .cloned()
    }

    /// The HTTP client for `url`: the global one unless its site profile or the proxy
    /// lookup ("auto" / "pac" modes) picks another proxy or HTTP/2 setting (those clients
    /// are cached).
    pub fn client_for_url(&self, url: &str) -> reqwest::Client {
        self.client_with(url, self.profile_for(url).as_ref())
    }

    /// [`Manager::client_for_url`] with the link's site profile already looked up.
    fn client_with(&self, url: &str, p: Option<&SiteProfile>) -> reqwest::Client {
        if self.network_held() {
            return self.blocked.clone();
        }
        let s = self.settings.read().clone();
        let pp = p.and_then(|p| p.proxy.as_deref());
        let key = proxy::client_key(&s, pp, p.and_then(|p| p.http2), || self.resolve_proxy(&s, url));
        if key == proxy::global_key(&s) {
            return self.client.read().clone();
        }
        let (proxy, direct, http2) = key.clone();
        let mut cache = self.clients.lock();
        if let Some(c) = cache.get(&key) {
            return c.clone();
        }
        let cfg = ClientConfig { allow_http2: http2, proxy, direct, local_address: *self.bound_ip.read(), ..Default::default() };
        match build_client(&cfg) {
            Ok(c) => {
                cache.insert(key, c.clone());
                c
            }
            Err(e) => {
                tracing::warn!(?key, error = %e, "proxy / site profile client failed; using the global one");
                self.client.read().clone()
            }
        }
    }

    /// How yt-dlp must reach `url`: the proxy and adapter that SDM's own client for that link
    /// uses (site profile, PAC / Windows decision, manual proxy, "no proxy").
    pub fn tool_net(&self, url: &str) -> sdm_media::ytdlp::ToolNet {
        self.tool_net_with(url, self.profile_for(url).as_ref())
    }

    fn tool_net_with(&self, url: &str, p: Option<&SiteProfile>) -> sdm_media::ytdlp::ToolNet {
        if self.network_held() {
            return sdm_media::ytdlp::ToolNet { proxy: Some(BLOCKED_PROXY.into()), source_address: None };
        }
        let s = self.settings.read().clone();
        let pp = p.and_then(|p| p.proxy.as_deref());
        let (proxy, direct, _) = proxy::client_key(&s, pp, None, || self.resolve_proxy(&s, url));
        tool_net(proxy, direct, *self.bound_ip.read())
    }

    /// Global limiter plus the site's own, if its profile has a speed limit.
    fn limiters_with(&self, p: Option<&SiteProfile>) -> Vec<Arc<Limiter>> {
        let mut v = vec![self.global.clone()];
        if let Some(p) = p
            && let Some(rate) = p.speed_limit
        {
            let l = self.site_limiters.lock().entry(p.site.clone()).or_insert_with(|| Arc::new(Limiter::new(rate))).clone();
            v.push(l);
        }
        v
    }

    /// A server refused more than `n` connections: remember it as a learned profile so
    /// the next download to that site starts within the limit. User-set limits win.
    fn learn_limit(&self, url: &str, n: usize) -> Option<String> {
        let host = url::Url::parse(url).ok().and_then(|u| u.host_str().map(str::to_ascii_lowercase))?;
        let n = n.clamp(1, 64) as u32;
        let mut list = self.profiles();
        let site = host.trim_start_matches("www.").to_string();
        let idx = list.iter().enumerate().filter(|(_, p)| p.matches_host(&host)).max_by_key(|(_, p)| p.site.len()).map(|(i, _)| i);
        match idx {
            Some(i) if list[i].per_server.is_some() && !list[i].learned => return None,
            Some(i) if list[i].per_server.is_some_and(|c| c <= n) => return None,
            Some(i) => {
                list[i].per_server = Some(n);
                if list[i].max_connections.is_none_or(|m| m > n) && list[i].learned {
                    list[i].max_connections = Some(n);
                }
            }
            None => list.push(SiteProfile {
                site: site.clone(),
                per_server: Some(n),
                max_connections: Some(n),
                learned: true,
                ..Default::default()
            }),
        }
        self.set_profiles(list).ok()?;
        tracing::info!(%site, n, "learned a connection limit");
        Some(site)
    }

    pub fn rules(&self) -> Vec<Rule> {
        self.rules.read().clone()
    }

    /// Replace all rules (validated first; nothing changes on error).
    pub fn set_rules(&self, rules: Vec<Rule>) -> Result<()> {
        for (i, r) in rules.iter().enumerate() {
            sdm_rules::validate(r).map_err(|e| {
                let name = if r.name.is_empty() { format!("rule {}", i + 1) } else { format!("rule {} ({})", i + 1, r.name) };
                ManagerError::Other(format!("{name}: {e}"))
            })?;
        }
        self.store.save_rules(&rules)?;
        *self.rules.write() = rules;
        Ok(())
    }

    /// What `rules` (or the saved rules) would do to a download with these details.
    pub fn test_rules(&self, rules: Option<&[Rule]>, input: &sdm_rules::Input) -> RuleOutcome {
        let saved;
        let rules = match rules {
            Some(r) => r,
            None => {
                saved = self.rules();
                &saved
            }
        };
        let mut out = sdm_rules::evaluate(rules, input, &chrono::Local::now());
        if let Some(f) = &out.folder {
            out.folder = Some(resolve_folder(&self.settings().download_dir, f));
        }
        out
    }

    pub fn add(&self, req: AddRequest) -> Result<DownloadInfo> {
        let url = req.url.trim().to_string();
        let parsed = url::Url::parse(&url).map_err(|e| ManagerError::InvalidUrl(e.to_string()))?;
        // A local .torrent file (opened with SDM, dropped in a watched folder) is fine too.
        let local_torrent = parsed.scheme() == "file" && torrent::local_torrent(&url).is_some_and(|p| p.is_file());
        if !matches!(parsed.scheme(), "http" | "https" | "ftp" | "ftps" | "magnet") && !local_torrent {
            return Err(ManagerError::InvalidUrl(format!("unsupported scheme {}", parsed.scheme())));
        }
        // A download caught from the browser may be the file a waiting row needs (its page
        // was opened and Download clicked): continue that row instead of adding a new one.
        if req.source.as_deref() == Some("browser")
            && let Some(id) = self.waiting_for(req.file_name.as_deref().map(str::to_string).or_else(|| sdm_engine::filename::from_url(&parsed)).as_deref())
        {
            self.refresh_url(id, url, Some(request_headers(&req)))?;
            self.activity(id, "Continuing with the link from the browser".into(), false);
            return self.get(id);
        }
        let settings = self.settings();
        let captured = matches!(req.source.as_deref(), Some("browser" | "clipboard"));
        let confirm = req.confirm.unwrap_or(captured && settings.ask_before_download);
        let kind = match req.kind.as_deref().unwrap_or("").trim() {
            k @ ("http" | "hls" | "dash" | "media" | "torrent") => k.to_string(),
            _ if torrent::is_torrent_link(&url) => "torrent".to_string(),
            _ if sdm_media::looks_like_hls(&url) => "hls".to_string(),
            _ if sdm_media::looks_like_dash(&url) => "dash".to_string(),
            _ => "http".to_string(),
        };
        // The same torrent again (another magnet for it, perhaps with other trackers): no
        // second row, whatever the duplicate policy; its new trackers join the one listed.
        if kind == "torrent"
            && let Some(existing) = self.same_torrent(&url)
        {
            self.merge_torrent_link(&existing, &url);
            return Ok(existing);
        }
        let guess_name = req
            .file_name
            .clone()
            .or_else(|| if kind == "http" { sdm_engine::filename::from_url(&parsed) } else { None })
            .unwrap_or_default();
        let category = match kind.as_str() {
            "http" => category_for(&guess_name),
            "torrent" => "Torrents",
            _ => "Video", // hls, dash, media
        }
        .to_string();
        // Rules. For plain links without an explicit name, the name guessed from the URL
        // may be wrong (Content-Disposition), so renames wait for the probe.
        let rules = self.rules();
        let name_reliable = req.file_name.is_some() || kind != "http";
        let applied = sdm_rules::evaluate(
            &rules,
            &sdm_rules::Input {
                url: &url,
                name: Some(guess_name.as_str()).filter(|n| !n.is_empty()),
                size: None,
                mime: None,
                source: req.source.as_deref(),
                referrer: req.referer.as_deref(),
                kind: &kind,
                category: &category,
                title: req.title.as_deref(),
            },
            &chrono::Local::now(),
        );
        if !applied.matched.is_empty() {
            tracing::debug!(rules = ?applied.matched, "rules matched at add");
        }
        let category = applied.category.clone().unwrap_or(category);
        let explicit_dir = req.dest_dir.as_deref().filter(|d| !d.trim().is_empty()).map(str::to_string);
        let auto_dest = explicit_dir.is_none();
        let auto_name = req.file_name.is_none();
        // A download started by a form: its method and body go with every request.
        let form = match (req.method.as_deref().map(str::trim), req.body.as_ref()) {
            (Some(m), Some(b)) if !m.is_empty() && !m.eq_ignore_ascii_case("GET") => {
                use base64::Engine as _;
                base64::engine::general_purpose::STANDARD.decode(b).map_err(|_| ManagerError::Other("the form data isn't valid base64".into()))?;
                Some(crate::store::Form { method: m.to_ascii_uppercase(), body: b.clone() })
            }
            _ => None,
        };
        // Probing sends a GET, which a form download can't answer.
        let rules_probe = kind == "http" && auto_name && form.is_none() && sdm_rules::needs_details(&rules);
        let requested_name = req.file_name.clone().or(if name_reliable { applied.file_name.clone() } else { None });
        let profile = self.profile_for(&url);
        let dest_dir = match explicit_dir {
            Some(d) => explicit_folder(&settings.download_dir, &d),
            None if applied.folder.is_some() => resolve_folder(&settings.download_dir, applied.folder.as_deref().unwrap_or_default()),
            None if profile.as_ref().is_some_and(|p| p.folder.is_some()) => {
                resolve_folder(&settings.download_dir, profile.as_ref().and_then(|p| p.folder.as_deref()).unwrap_or_default())
            }
            None if settings.use_category_folders && category != "General" => {
                Path::new(&settings.download_dir).join(&category).to_string_lossy().into_owned()
            }
            None => settings.download_dir.clone(),
        };
        let interactive = matches!(req.source.as_deref(), Some("ui" | "browser" | "clipboard"));
        let policy = req
            .on_duplicate
            .as_deref()
            .or(applied.on_duplicate.as_deref())
            .unwrap_or(if interactive { "ask" } else { "rename" });
        let mut confirm = confirm;
        if policy != "rename"
            && let Some(dup) = self.find_duplicate(&url, &dest_dir, Some(&guess_name).filter(|n| !n.is_empty()).map(|n| n.as_str()), None)
        {
            match (policy, &dup) {
                ("skip", Duplicate::Download(d)) => return Ok((**d).clone()),
                ("resume", Duplicate::Download(d)) => {
                    if d.status != Status::Completed {
                        self.resume(d.id)?;
                    }
                    return self.get(d.id);
                }
                ("skip" | "resume", Duplicate::File(p)) => {
                    return Err(ManagerError::Other(format!("{} already exists", p.display())));
                }
                ("overwrite", _) => self.discard_duplicate(&dup, &dest_dir, Some(guess_name.as_str()).filter(|n| !n.is_empty()), None)?,
                _ => confirm = true, // "ask" or unknown: let the user decide
            }
        }
        let mut headers = request_headers(&req);
        // Site profile headers fill in what the request didn't send; rules override both.
        if let Some(p) = &profile {
            let mut base: Vec<(String, String)> = p.headers.clone();
            if let Some(ua) = p.user_agent.as_deref().filter(|u| !u.trim().is_empty()) {
                base.push(("User-Agent".into(), ua.to_string()));
            }
            for (k, v) in base {
                if !headers.iter().any(|(h, _)| h.eq_ignore_ascii_case(&k)) {
                    headers.push((k, v));
                }
            }
        }
        merge_headers(&mut headers, &applied.headers);
        let start = req.start && applied.start_paused != Some(true);
        let queue = req
            .queue
            .as_deref()
            .or(applied.queue.as_deref())
            .filter(|q| self.queues.read().iter().any(|x| x.id == *q))
            .unwrap_or(sdm_proto::MAIN_QUEUE)
            .to_string();
        let mut rec = Record {
            info: DownloadInfo {
                id: 0,
                url,
                file_name: requested_name.clone().or(Some(guess_name).filter(|n| !n.is_empty())),
                file_path: None,
                dest_dir,
                status: if start && !confirm { Status::Queued } else { Status::Paused },
                total: None,
                downloaded: 0,
                speed: 0.0,
                eta_secs: None,
                connections: 0,
                resumable: false,
                error: None,
                category,
                created_at: now_ms(),
                completed_at: None,
                source: req.source.clone(),
                kind,
                queue,
                needs_link: false,
                page_url: None,
                needs_login: None,
                speed_limit: req.speed_limit.filter(|v| *v > 0),
            },
            headers,
            state_path: None,
            requested_name,
            checksum: req.checksum.filter(|c| !c.trim().is_empty()),
            post: merge_post(req.post.clone(), &applied.post),
            quality: req.quality.clone().filter(|q| !q.trim().is_empty()),
            form,
        };
        if let Some(c) = &rec.checksum
            && sdm_engine::checksum::parse_user(c).is_none() {
                return Err(ManagerError::Other(format!("unrecognized checksum: {c}")));
            }
        rec.info.id = self.store.insert(&rec)?;
        let info = rec.info.clone();
        let mut entry = Entry::new(rec);
        entry.auto_dest = auto_dest;
        entry.auto_name = auto_name;
        entry.rules_probe = rules_probe;
        let from = info.source.as_deref().map(|s| format!(" (from {s})")).unwrap_or_default();
        entry.note(LogKind::Added, format!("Added{from}: {}", host_of(&info.url)), false);
        self.entries.lock().insert(info.id, entry);
        self.emit(Event::Added { download: info.clone() });
        if confirm {
            self.pending.lock().insert(info.id);
            self.emit(Event::Confirm { download: info.clone() });
        }
        self.wake.notify_one();
        Ok(info)
    }

    /// Add several links in one go. Every item is tried; failures are listed, not fatal.
    /// With more than one item the batch itself is the user's confirmation: no per-item
    /// "ask before download" dialog, and links already in the list are skipped instead of
    /// asked about, unless the request says otherwise.
    pub fn add_batch(&self, reqs: Vec<AddRequest>) -> sdm_proto::BatchResult {
        let many = reqs.len() > 1;
        let mut out = sdm_proto::BatchResult::default();
        for mut r in reqs {
            if many {
                r.confirm.get_or_insert(false);
                r.on_duplicate.get_or_insert_with(|| "skip".into());
            }
            let url = r.url.clone();
            match self.add(r) {
                Ok(d) => out.added.push(d),
                Err(e) => out.failed.push(sdm_proto::BatchFailure { url, error: e.to_string() }),
            }
        }
        out
    }

    /// Find a download with the same link, or a download/file with the same name in
    /// the same folder. `exclude` skips the download being checked.
    pub fn find_duplicate(&self, url: &str, dest_dir: &str, name: Option<&str>, exclude: Option<DownloadId>) -> Option<Duplicate> {
        let key = url_key(url);
        let by_link = self
            .entries
            .lock()
            .values()
            .find(|e| !e.removed && Some(e.rec.info.id) != exclude && url_key(&e.rec.info.url) == key)
            .map(|e| Duplicate::Download(Box::new(e.rec.info.clone())));
        by_link.or_else(|| self.duplicate_at(dest_dir, name?, exclude))
    }

    /// A download, or a file not in the list, saved as `name` in `dest_dir`.
    fn duplicate_at(&self, dest_dir: &str, name: &str, exclude: Option<DownloadId>) -> Option<Duplicate> {
        let entries = self.entries.lock();
        if let Some(e) = entries.values().find(|e| {
            !e.removed
                && Some(e.rec.info.id) != exclude
                && same_dir(&e.rec.info.dest_dir, dest_dir)
                && e.rec.info.file_name.as_deref().is_some_and(|n| n.eq_ignore_ascii_case(name))
        }) {
            return Some(Duplicate::Download(Box::new(e.rec.info.clone())));
        }
        drop(entries);
        let p = Path::new(dest_dir).join(sdm_engine::filename::sanitize(name));
        p.is_file().then_some(Duplicate::File(p))
    }

    /// "Replace": remove the download and its file (or the stray file) that the new one,
    /// saved as `name` in `dest_dir`, takes the place of. A download that only has the same
    /// link but is saved elsewhere stays, with its file.
    fn discard_duplicate(&self, dup: &Duplicate, dest_dir: &str, name: Option<&str>, exclude: Option<DownloadId>) -> Result<()> {
        let at_dest = match dup {
            Duplicate::Download(d) => {
                let same_name = match (name, d.file_name.as_deref()) {
                    (Some(a), Some(b)) => a.eq_ignore_ascii_case(b),
                    _ => true,
                };
                if same_dir(&d.dest_dir, dest_dir) && same_name { Some(dup.clone()) } else { name.and_then(|n| self.duplicate_at(dest_dir, n, exclude)) }
            }
            Duplicate::File(_) => Some(dup.clone()),
        };
        match at_dest {
            Some(Duplicate::Download(d)) => self.remove(d.id, true),
            Some(Duplicate::File(p)) => std::fs::remove_file(&p).map_err(|e| ManagerError::Other(format!("could not replace {}: {e}", p.display()))),
            None => Ok(()),
        }
    }

    /// Downloads waiting for the download-info dialog (for a UI that just connected).
    pub fn pending_confirmations(&self) -> Vec<DownloadInfo> {
        let ids: Vec<DownloadId> = self.pending.lock().iter().copied().collect();
        ids.into_iter().filter_map(|id| self.get(id).ok()).collect()
    }

    /// Answer the download-info dialog: optionally rename / move, then start or keep paused.
    pub fn confirm(&self, id: DownloadId, file_name: Option<String>, dest_dir: Option<String>, start: bool) -> Result<()> {
        self.confirm_with(id, file_name, dest_dir, start, None)
    }

    /// `confirm`, plus how to treat a duplicate: "overwrite" replaces the existing
    /// download/file; anything else keeps it (the new file gets a numbered name).
    pub fn confirm_with(
        &self,
        id: DownloadId,
        file_name: Option<String>,
        dest_dir: Option<String>,
        start: bool,
        on_duplicate: Option<&str>,
    ) -> Result<()> {
        self.confirm_full(id, file_name, dest_dir, start, on_duplicate, None)
    }

    /// [`Manager::confirm_with`] plus the video quality picked in the dialog.
    pub fn confirm_full(
        &self,
        id: DownloadId,
        file_name: Option<String>,
        dest_dir: Option<String>,
        start: bool,
        on_duplicate: Option<&str>,
        quality: Option<String>,
    ) -> Result<()> {
        self.pending.lock().remove(&id);
        let download_dir = self.settings.read().download_dir.clone();
        {
            let mut entries = self.entries.lock();
            let e = entries.get_mut(&id).ok_or(ManagerError::NotFound(id))?;
            if let Some(q) = quality.map(|q| q.trim().to_string()) {
                e.rec.quality = Some(q).filter(|q| !q.is_empty());
            }
            if e.run.is_none() && e.rec.info.file_path.is_none() {
                if let Some(n) = file_name.map(|n| n.trim().to_string()).filter(|n| !n.is_empty()) {
                    e.auto_name = false;
                    let n = sdm_engine::filename::sanitize(&n);
                    e.rec.requested_name = Some(n.clone());
                    e.rec.info.file_name = Some(n);
                }
                if let Some(d) = dest_dir.map(|d| d.trim().to_string()).filter(|d| !d.is_empty()) {
                    e.auto_dest = false;
                    e.rec.info.dest_dir = explicit_folder(&download_dir, &d);
                }
                self.write_now(&e.rec)?;
                let info = e.rec.info.clone();
                drop(entries);
                self.emit(Event::Updated { downloads: vec![info] });
            }
        }
        if on_duplicate == Some("overwrite") {
            let info = self.get(id)?;
            if let Some(dup) = self.find_duplicate(&info.url, &info.dest_dir, info.file_name.as_deref(), Some(id)) {
                self.discard_duplicate(&dup, &info.dest_dir, info.file_name.as_deref(), Some(id))?;
            }
        }
        if start { self.resume(id) } else { Ok(()) }
    }

    /// Fill in what a pre-flight probe learned (name, size, resumability) before the
    /// download starts; re-applies rules and re-sorts into the right folder.
    pub fn set_probe(&self, id: DownloadId, p: &sdm_engine::ProbeInfo) {
        self.apply_probe(id, p, false);
    }

    /// Returns the rules' "start paused" verdict, if any. `launching`: called by the
    /// download task itself (the entry is already marked running).
    fn apply_probe(&self, id: DownloadId, p: &sdm_engine::ProbeInfo, launching: bool) -> Option<bool> {
        let settings = self.settings();
        let rules = self.rules();
        let mut entries = self.entries.lock();
        let e = entries.get_mut(&id)?;
        if (e.run.is_some() && !launching) || e.rec.info.file_path.is_some() || e.rec.info.kind != "http" {
            return None;
        }
        e.rules_probe = false;
        let auto_dest = e.auto_dest;
        let auto_name = e.auto_name && e.rec.requested_name.is_none();
        let rec = &mut e.rec;
        rec.info.total = p.total;
        rec.info.resumable = p.resumable;
        let base = Path::new(&settings.download_dir);
        let auto_dir = |c: &str| {
            if settings.use_category_folders && c != "General" {
                base.join(c).to_string_lossy().into_owned()
            } else {
                settings.download_dir.clone()
            }
        };
        let was_auto_dir = auto_dest || rec.info.dest_dir == auto_dir(&rec.info.category);
        let name = if auto_name { p.file_name.clone() } else { rec.info.file_name.clone().unwrap_or_else(|| p.file_name.clone()) };
        let mut category = if auto_name { category_for(&name).to_string() } else { rec.info.category.clone() };
        let referrer = rec.headers.iter().find(|(k, _)| k.eq_ignore_ascii_case("referer")).map(|(_, v)| v.clone());
        let applied = sdm_rules::evaluate(
            &rules,
            &sdm_rules::Input {
                url: &rec.info.url,
                name: Some(&name),
                size: p.total,
                mime: p.content_type.as_deref(),
                source: rec.info.source.as_deref(),
                referrer: referrer.as_deref(),
                kind: &rec.info.kind,
                category: &category,
                title: None,
            },
            &chrono::Local::now(),
        );
        if let Some(c) = &applied.category {
            category = c.clone();
        }
        if auto_name {
            match &applied.file_name {
                Some(n) => {
                    rec.requested_name = Some(n.clone());
                    rec.info.file_name = Some(n.clone());
                }
                None => rec.info.file_name = Some(name),
            }
        }
        if was_auto_dir {
            rec.info.dest_dir = match &applied.folder {
                Some(f) => resolve_folder(&settings.download_dir, f),
                None => auto_dir(&category),
            };
        }
        rec.info.category = category;
        merge_headers(&mut rec.headers, &applied.headers);
        rec.post = merge_post(std::mem::take(&mut rec.post), &applied.post);
        let _ = self.write_now(rec);
        let info = rec.info.clone();
        drop(entries);
        self.emit(Event::Updated { downloads: vec![info] });
        applied.start_paused
    }

    pub fn details(&self, id: DownloadId) -> Result<sdm_proto::Details> {
        let rec = match self.entries.lock().get(&id) {
            Some(e) if e.removed => return Err(ManagerError::NotFound(id)),
            Some(e) => e.rec.clone(),
            // A History entry.
            None => match self.store.get(id)? {
                Some((r, true)) => r,
                _ => return Err(ManagerError::NotFound(id)),
            },
        };
        Ok(sdm_proto::Details { info: rec.info, headers: rec.headers, checksum: rec.checksum, state_path: rec.state_path })
    }

    pub fn http_client(&self) -> reqwest::Client {
        if self.network_held() {
            return self.blocked.clone();
        }
        self.client.read().clone()
    }

    pub fn list(&self) -> Vec<DownloadInfo> {
        self.entries.lock().values().filter(|e| !e.removed).map(|e| e.rec.info.clone()).collect()
    }

    /// The downloads in the list that haven't completed.
    pub(crate) fn unfinished(&self) -> Vec<DownloadInfo> {
        self.entries.lock().values().filter(|e| !e.removed && e.rec.info.status != Status::Completed).map(|e| e.rec.info.clone()).collect()
    }

    /// A download in the list, or one moved to History.
    pub fn get(&self, id: DownloadId) -> Result<DownloadInfo> {
        if let Some(e) = self.entries.lock().get(&id) {
            return if e.removed { Err(ManagerError::NotFound(id)) } else { Ok(e.rec.info.clone()) };
        }
        match self.store.get(id)? {
            Some((r, true)) => Ok(r.info),
            _ => Err(ManagerError::NotFound(id)),
        }
    }

    pub fn segments(&self, id: DownloadId) -> Result<Vec<Segment>> {
        let entries = self.entries.lock();
        let e = entries.get(&id).ok_or(ManagerError::NotFound(id))?;
        let views = match &e.run {
            Some(r) => r.progress.borrow().segments.clone(),
            None => e
                .rec
                .state_path
                .as_deref()
                .and_then(|p| SavedState::load(Path::new(p)).ok())
                .map(|s| {
                    s.segments
                        .iter()
                        .map(|&(start, w, end)| sdm_engine::SegmentView { start, end, done: w, active: false })
                        .collect()
                })
                .unwrap_or_default(),
        };
        Ok(views
            .into_iter()
            .map(|v| Segment { start: v.start, end: v.end, done: v.done, active: v.active })
            .collect())
    }

    pub fn pause(&self, id: DownloadId) -> Result<()> {
        let mut entries = self.entries.lock();
        let e = entries.get_mut(&id).ok_or(ManagerError::NotFound(id))?;
        match e.rec.info.status {
            Status::Downloading => {
                if let Some(r) = &e.run {
                    r.cancel.cancel(); // `finish` records the paused state
                }
            }
            Status::Queued => {
                e.rec.info.status = Status::Paused;
                self.write_now(&e.rec)?;
                e.note(LogKind::Paused, "Paused while queued", false);
                let info = e.rec.info.clone();
                drop(entries);
                self.emit(Event::Updated { downloads: vec![info] });
            }
            _ => {}
        }
        Ok(())
    }

    pub fn resume(&self, id: DownloadId) -> Result<()> {
        let mut entries = self.entries.lock();
        let e = entries.get_mut(&id).ok_or(ManagerError::NotFound(id))?;
        if matches!(e.rec.info.status, Status::Paused | Status::Failed) && e.run.is_none() {
            if e.rec.info.status == Status::Failed {
                let why = e.rec.info.error.clone().unwrap_or_default();
                e.note(LogKind::Retried, format!("Trying again after: {why}"), false);
            }
            e.rec.info.status = Status::Queued;
            e.rec.info.error = None;
            self.write_now(&e.rec)?;
            let info = e.rec.info.clone();
            drop(entries);
            self.emit(Event::Updated { downloads: vec![info] });
            self.wake.notify_one();
        }
        Ok(())
    }

    pub fn pause_all(&self) {
        let ids: Vec<_> = self.entries.lock().keys().copied().collect();
        for id in ids {
            let _ = self.pause(id);
        }
    }

    /// Queue every paused or failed download in one pass, then wake the scheduler once:
    /// resuming them one by one let it start the first-added part of a set before the
    /// others were queued, breaking part order.
    pub fn resume_all(&self) {
        let mut infos = Vec::new();
        {
            let mut entries = self.entries.lock();
            for e in entries.values_mut() {
                if !matches!(e.rec.info.status, Status::Paused | Status::Failed) || e.run.is_some() || e.removed {
                    continue;
                }
                if e.rec.info.status == Status::Failed {
                    let why = e.rec.info.error.clone().unwrap_or_default();
                    e.note(LogKind::Retried, format!("Trying again after: {why}"), false);
                }
                e.rec.info.status = Status::Queued;
                e.rec.info.error = None;
                if self.write_now(&e.rec).is_err() {
                    continue;
                }
                infos.push(e.rec.info.clone());
            }
        }
        if !infos.is_empty() {
            self.emit(Event::Updated { downloads: infos });
            self.wake.notify_one();
        }
    }

    /// Remove from the list; optionally delete the downloaded/partial files.
    pub fn remove(&self, id: DownloadId, delete_files: bool) -> Result<()> {
        self.download_limiters.lock().remove(&id);
        self.pending.lock().remove(&id);
        let mut entries = self.entries.lock();
        let Some(e) = entries.get_mut(&id) else {
            drop(entries);
            // Not in the list: maybe a History entry.
            let Some((rec, true)) = self.store.get(id)? else { return Err(ManagerError::NotFound(id)) };
            self.store.delete_history(id)?;
            self.forget_unlisted_torrent(&rec, delete_files);
            if delete_files {
                let shared = self.file_in_use(&self.entries.lock(), &rec);
                delete_download_files(&rec, shared);
            }
            return Ok(());
        };
        e.removed = true;
        self.store.delete(id)?;
        let mut delete = None;
        if let Some(r) = &e.run {
            // `finish` forgets a torrent once its task stopped (only then may its id be known).
            r.cancel.cancel();
            e.delete_after_stop = delete_files;
        } else {
            let rec = e.rec.clone();
            entries.remove(&id);
            if rec.info.kind == "torrent" {
                self.forget_torrent(&rec, delete_files);
            }
            if delete_files {
                let shared = self.file_in_use(&entries, &rec);
                delete = Some((rec, shared));
            }
        }
        drop(entries);
        if let Some((rec, shared)) = delete {
            delete_download_files(&rec, shared);
        }
        self.emit(Event::Removed { id });
        self.pages_step();
        self.wake.notify_one();
        Ok(())
    }

    /// Whether another download than `rec`, in the list or in History, has its file
    /// (then deleting `rec`'s files must leave it). A failed lookup counts as "yes".
    fn file_in_use(&self, entries: &BTreeMap<DownloadId, Entry>, rec: &Record) -> bool {
        let Some(fp) = rec.info.file_path.as_deref() else { return false };
        let same = |p: &str| p.eq_ignore_ascii_case(fp) || Path::new(p) == Path::new(fp);
        entries.values().any(|e| !e.removed && e.rec.info.id != rec.info.id && e.rec.info.file_path.as_deref().is_some_and(same))
            || self.store.file_path_used(fp, rec.info.id).unwrap_or(true)
    }

    /// Start queued downloads while slots are free.
    fn schedule(self: &Arc<Self>) {
        if self.stopping.load(std::sync::atomic::Ordering::SeqCst) {
            return; // shutting down
        }
        if self.net_down.load(std::sync::atomic::Ordering::SeqCst) {
            return; // kill switch: nothing starts until the adapter is back
        }
        if self.quota_held() {
            return; // download quota used up until the next hour/day
        }
        if self.metered_blocks_new() {
            return; // metered connection: nothing new starts (Settings › Network)
        }
        // "auto" / "pac" proxy: look up the queued downloads' proxies now, outside the
        // downloads lock, so a slow first lookup doesn't stall the manager at launch (the
        // platform resolver caches the answer).
        let per_url = self.settings.read().proxy_per_url();
        if per_url && self.proxy_resolver.read().is_some() {
            let s = self.settings();
            let urls: Vec<String> = {
                let entries = self.entries.lock();
                let mut seen = std::collections::HashSet::new();
                entries
                    .values()
                    .filter(|e| e.rec.info.status == Status::Queued && e.run.is_none() && !e.removed)
                    .map(|e| e.rec.info.url.clone())
                    .filter(|u| seen.insert(host_of(u)))
                    .take(16)
                    .collect()
            };
            for u in urls {
                let _ = self.resolve_proxy(&s, &u);
            }
        }
        let settings = self.settings();
        let max = settings.max_active_downloads as usize;
        let queues = self.queues();
        let mut entries = self.entries.lock();
        // `shutdown` sets the flag before it takes this lock to stop what runs.
        if self.stopping.load(std::sync::atomic::Ordering::SeqCst) {
            return;
        }
        let mut running = entries.values().filter(|e| e.run.is_some()).count();
        // Running downloads per queue.
        let mut per_queue: std::collections::HashMap<String, usize> = std::collections::HashMap::new();
        for e in entries.values().filter(|e| e.run.is_some()) {
            *per_queue.entry(e.rec.info.queue.clone()).or_default() += 1;
        }
        let mut queued: Vec<(DownloadId, String, Option<SetPosition>)> = entries
            .values()
            .filter(|e| e.rec.info.status == Status::Queued && e.run.is_none() && !e.removed)
            // Its drive or share is gone: it waits (checked every 5 s), instead of
            // failing and being started again at once, over and over.
            .filter(|e| !self.drive_missing(&e.rec.info.dest_dir))
            .map(|e| (e.rec.info.id, e.rec.info.queue.clone(), set_position(&e.rec)))
            .collect();
        // Parts of a multi-part set start in part order (extraction starts from the first
        // part, and parts then finish in order), where the set's first-added part queued.
        let mut anchor: std::collections::HashMap<String, DownloadId> = std::collections::HashMap::new();
        for (id, _, s) in &queued {
            if let Some((k, _)) = s {
                let a = anchor.entry(k.clone()).or_insert(*id);
                *a = (*a).min(*id);
            }
        }
        queued.sort_by_key(|(id, _, s)| match s {
            Some((k, i)) => (anchor[k], *i, *id),
            None => (*id, 0, *id),
        });
        let mut launches = Vec::new();
        for (id, queue, _) in queued {
            if running >= max {
                break;
            }
            // Unknown queue ids behave like "main".
            let q = queues.iter().find(|q| q.id == queue).or_else(|| queues.iter().find(|q| q.id == sdm_proto::MAIN_QUEUE));
            if let Some(q) = q {
                let n = per_queue.get(&queue).copied().unwrap_or(0);
                if q.stopped || (q.max_active > 0 && n >= q.max_active as usize) {
                    continue;
                }
            }
            let e = entries.get_mut(&id).unwrap();
            launches.push(self.begin_launch(e, &settings));
            running += 1;
            *per_queue.entry(queue).or_default() += 1;
        }
        drop(entries);
        if launches.is_empty() {
            return;
        }
        self.flush_writes();
        self.emit(Event::Updated { downloads: launches.iter().map(|l| l.rec.info.clone()).collect() });
        for l in launches {
            self.start_launch(l, &settings);
        }
    }

    fn host_permits(&self, url: &str, per_server: u32, p: Option<&SiteProfile>) -> Option<Arc<tokio::sync::Semaphore>> {
        let per_server = p.and_then(|p| p.per_server).unwrap_or(per_server);
        let host = url::Url::parse(url).ok()?.host_str()?.to_ascii_lowercase();
        let mut hosts = self.hosts.lock();
        Some(hosts.entry(host).or_insert_with(|| Arc::new(tokio::sync::Semaphore::new(per_server.max(1) as usize))).clone())
    }

    /// First half of starting a download, with the entry list locked: mark it running (so
    /// nothing starts it twice; it counts against the limits from now on), note it, and
    /// take what the second half needs. The slow work (proxy / PAC lookups, saved logins,
    /// state files, the ffmpeg search, the database) happens in [`Manager::start_launch`]
    /// once the lock is released.
    fn begin_launch(&self, e: &mut Entry, settings: &Settings) -> Launch {
        // Looked up once per launch: connections, limits, client and permits all use it.
        let profile = self.profile_for(&e.rec.info.url);
        let max_conn = profile.as_ref().and_then(|p| p.max_connections).unwrap_or(settings.max_connections) as usize;
        let (tx, rx) = watch::channel(Progress::new(&e.rec.info.url));
        let cancel = CancellationToken::new();
        let rec = &mut e.rec;
        rec.info.status = Status::Downloading;
        rec.info.error = None;
        rec.info.needs_login = None;
        self.queue_write(rec);
        let seq = self.launch_seq.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        e.run = Some(Running { cancel: cancel.clone(), progress: rx, task: None, seq });
        e.live.connected = false;
        e.live.retries_logged = 0;
        e.live.retry_logged_at = None;
        e.live.started_at = now_ms();
        let what = match e.rec.info.downloaded {
            0 => "Started".to_string(),
            n => format!("Resumed at {}", live::size_text(n)),
        };
        let conns = if e.rec.info.kind == "http" { format!(" with up to {max_conn} connections") } else { String::new() };
        e.note(LogKind::Started, format!("{what}{conns}"), false);
        Launch { rec: e.rec.clone(), rules_probe: e.rules_probe, sequential: e.sequential, profile, max_conn, tx, cancel, seq }
    }

    /// Second half of starting a download, without the entry list locked: build its
    /// client, limits and job and spawn the task, then hand the task to the entry (unless
    /// the run already ended, or was replaced, meanwhile). A pause or removal in between
    /// cancels the token, so the task stops at once and `finish` records it.
    fn start_launch(self: &Arc<Self>, l: Launch, settings: &Settings) {
        let Launch { rec, rules_probe, sequential, profile, max_conn, tx, cancel, seq } = l;
        let rec = &rec;
        let profile = profile.as_ref();
        let id = rec.info.id;
        let client = self.client_with(&rec.info.url, profile);
        let mut limiters = self.limiters_with(profile);
        limiters.extend(self.queue_limiter(&rec.info.queue));
        // Its own limit: a limiter kept per download, so changing it applies at once. Kept
        // only while this run uses it (yt-dlp gets the rate instead, torrents neither), so
        // `set_download_limit` knows to restart a run without one.
        match rec.info.speed_limit.filter(|r| *r > 0) {
            Some(rate) if uses_limiters(&rec.info) => {
                let l = self.download_limiters.lock().entry(rec.info.id).or_insert_with(|| Arc::new(Limiter::new(rate))).clone();
                l.set_rate(rate);
                limiters.push(l);
            }
            _ => {
                self.download_limiters.lock().remove(&rec.info.id);
            }
        }
        let credentials = self.credentials_for(&rec.info.url);
        let request_body = rec.form.as_ref().and_then(|f| {
            use base64::Engine as _;
            let body = base64::engine::general_purpose::STANDARD.decode(&f.body).ok()?;
            Some(sdm_engine::RequestBody { method: f.method.clone(), body })
        });

        let me = self.clone();
        let c2 = cancel.clone();
        let task = match rec.info.kind.as_str() {
            _ if sdm_engine::ftp::is_ftp_url(&rec.info.url) => self.spawn_ftp(rec, profile, rules_probe, max_conn, limiters, tx, c2),
            "torrent" => self.spawn_torrent(rec, sequential, tx, c2),
            "hls" => {
                let req = sdm_media::hls::HlsRequest {
                    url: rec.info.url.clone(),
                    headers: rec.headers.clone(),
                    dest_dir: PathBuf::from(&rec.info.dest_dir),
                    file_name: rec.requested_name.clone(),
                    // Resume into the same output (its .sdmparts folder holds finished segments).
                    existing_path: rec.info.file_path.as_deref().map(PathBuf::from).filter(|p| {
                        sdm_engine::filename::with_suffix(p, sdm_media::hls::PARTS_SUFFIX).exists()
                    }),
                    max_height: sdm_media::quality::max_height(rec.quality.as_deref(), settings.media_max_height),
                };
                let opts = sdm_media::hls::HlsOptions {
                    concurrency: max_conn.min(8),
                    limiters: limiters.clone(),
                    ffmpeg: sdm_media::tools::find_ffmpeg(),
                };
                tokio::spawn(async move {
                    let r = sdm_media::hls::run(client, req, opts, tx, c2).await;
                    me.finish(id, r.into());
                })
            }
            "dash" => {
                let req = sdm_media::dash::DashRequest {
                    url: rec.info.url.clone(),
                    headers: rec.headers.clone(),
                    dest_dir: PathBuf::from(&rec.info.dest_dir),
                    file_name: rec.requested_name.clone(),
                    existing_path: rec.info.file_path.as_deref().map(PathBuf::from).filter(|p| {
                        sdm_engine::filename::with_suffix(p, sdm_media::hls::PARTS_SUFFIX).exists()
                    }),
                    max_height: sdm_media::quality::max_height(rec.quality.as_deref(), settings.media_max_height),
                    audio_only: sdm_media::quality::is_audio(rec.quality.as_deref()),
                    audio_lang: Some(settings.media_audio_lang.trim().to_string()).filter(|l| !l.is_empty()),
                };
                let opts = sdm_media::dash::DashOptions {
                    concurrency: max_conn.min(8),
                    limiters: limiters.clone(),
                    ffmpeg: sdm_media::tools::find_ffmpeg(),
                };
                tokio::spawn(async move {
                    let r = sdm_media::dash::run(client, req, opts, tx, c2).await;
                    me.finish(id, r.into());
                })
            }
            "media" => {
                let req = sdm_media::ytdlp::MediaRequest {
                    url: rec.info.url.clone(),
                    headers: rec.headers.clone(),
                    dest_dir: PathBuf::from(&rec.info.dest_dir),
                    file_name: rec.requested_name.clone(),
                    format: Some(sdm_media::quality::ytdlp_format(
                        rec.quality.as_deref(),
                        settings.media_max_height,
                        sdm_media::tools::find_ffmpeg().is_some(),
                    )),
                    extras: sdm_media::ytdlp::MediaExtras::from_settings(settings, rec.quality.as_deref()),
                    net: self.tool_net_with(&rec.info.url, profile),
                    rate_limit: rec.info.speed_limit,
                };
                tokio::spawn(async move {
                    let r = sdm_media::ytdlp::run(client, req, tx, c2).await;
                    me.finish(id, r.into());
                })
            }
            _ if rules_probe && rec.state_path.is_none() && rec.info.file_path.is_none() => {
                let (url, headers) = (rec.info.url.clone(), rec.headers.clone());
                let host_permits = self.host_permits(&rec.info.url, settings.max_connections_per_server, profile);
                let limiters = limiters.clone();
                let free_space = *self.free_space.read();
                let max_connections = max_conn;
                tokio::spawn(async move {
                    // Rules need the real name/size/type: ask the server first.
                    let probed = tokio::select! {
                        r = sdm_engine::probe_with(&client, &url, &headers, credentials.clone()) => r.ok(),
                        _ = c2.cancelled() => {
                            me.finish(id, Done::Paused { state: None });
                            return;
                        }
                    };
                    if let Some(p) = probed
                        && me.apply_probe(id, &p, true) == Some(true)
                    {
                        me.finish(id, Done::Paused { state: None });
                        return;
                    }
                    let Some(req) = me.request_for(id) else { return };
                    let opts = DownloadOptions { max_connections, limiters, host_permits, free_space, credentials, request_body, sequential, ..Default::default() };
                    let r = sdm_engine::run(client, Job::New(req), opts, tx, c2).await;
                    me.finish(id, r.into());
                })
            }
            _ => {
                let job = rec
                    .state_path
                    .as_deref()
                    .and_then(|p| SavedState::load(Path::new(p)).ok())
                    .filter(|s| s.part_path.exists())
                    .map(|mut s| {
                        // The state file has no cookies, sign-in headers or link passwords:
                        // they come from the record.
                        s.restore_secrets(&rec.info.url, &rec.headers);
                        Job::Resume(s)
                    })
                    .unwrap_or_else(|| {
                        Job::New(DownloadRequest {
                            url: rec.info.url.clone(),
                            headers: rec.headers.clone(),
                            dest_dir: PathBuf::from(&rec.info.dest_dir),
                            file_name: rec.requested_name.clone(),
                            checksum: rec.checksum.clone(),
                        })
                    });
                let opts = DownloadOptions {
                    max_connections: max_conn,
                    limiters,
                    host_permits: self.host_permits(&rec.info.url, settings.max_connections_per_server, profile),
                    free_space: *self.free_space.read(),
                    credentials,
                    request_body,
                    sequential,
                    ..Default::default()
                };
                tokio::spawn(async move {
                    let r = sdm_engine::run(client, job, opts, tx, c2).await;
                    me.finish(id, r.into());
                })
            }
        };
        if let Some(r) = self.entries.lock().get_mut(&id).and_then(|e| e.run.as_mut())
            && r.seq == seq
        {
            r.task = Some(task);
        }
    }

    /// A fresh engine request from the record's current fields.
    fn request_for(&self, id: DownloadId) -> Option<DownloadRequest> {
        let entries = self.entries.lock();
        let rec = &entries.get(&id)?.rec;
        Some(DownloadRequest {
            url: rec.info.url.clone(),
            headers: rec.headers.clone(),
            dest_dir: PathBuf::from(&rec.info.dest_dir),
            file_name: rec.requested_name.clone(),
            checksum: rec.checksum.clone(),
        })
    }

    fn finish(&self, id: DownloadId, result: Done) {
        // A missing path is only "wait for the drive" when the drive itself is gone.
        let result = match result {
            Done::NoDrive(err) => {
                let dir = self.entries.lock().get(&id).map(|e| e.rec.info.dest_dir.clone()).unwrap_or_default();
                match self.note_missing_drive(&dir) {
                    Some(drive) => Done::NoDrive(format!("Waiting for {drive} (it isn't available)")),
                    None => Done::Failed(err),
                }
            }
            r => r,
        };
        let mut entries = self.entries.lock();
        let Some(e) = entries.get_mut(&id) else { return };
        let progress = e.run.take().map(|r| r.progress.borrow().clone());
        if let Some(p) = &progress {
            apply_progress(&mut e.rec, p);
        }
        if e.removed {
            let rec = e.rec.clone();
            let del = e.delete_after_stop;
            entries.remove(&id);
            if rec.info.kind == "torrent" {
                self.forget_torrent(&rec, del);
            }
            let shared = del && self.file_in_use(&entries, &rec);
            drop(entries);
            if del {
                delete_download_files(&rec, shared);
            }
            self.wake.notify_one();
            return;
        }
        let rec = &mut e.rec;
        rec.info.speed = 0.0;
        rec.info.connections = 0;
        rec.info.eta_secs = None;
        let mut finished = false;
        let ran_ms = now_ms() - e.live.started_at;
        let note: Option<(LogKind, String, bool)> = match result {
            Done::Completed { path, size } => {
                rec.info.status = Status::Completed;
                rec.info.file_path = Some(path.to_string_lossy().into_owned());
                rec.info.file_name = path.file_name().map(|n| n.to_string_lossy().into_owned());
                rec.info.total = Some(size);
                rec.info.downloaded = size;
                rec.info.completed_at = Some(now_ms());
                // A finished torrent keeps seeding: keep its engine id (to remove it later).
                rec.state_path = rec.state_path.take().filter(|s| s.starts_with("torrent:"));
                finished = true;
                let avg = if ran_ms > 0 { format!(", {}/s on average", live::size_text(size.saturating_mul(1000) / ran_ms as u64)) } else { String::new() };
                Some((LogKind::Completed, format!("Completed: {} in {}{avg}", live::size_text(size), live::duration_text(ran_ms)), false))
            }
            Done::Paused { state } => {
                // A hold (kill switch, quota, playback order) was logged where it started.
                let held = std::mem::take(&mut e.hold_for_network);
                rec.info.status = if held { Status::Queued } else { Status::Paused };
                if let Some(state) = state {
                    rec.state_path = Some(state.state_path().to_string_lossy().into_owned());
                    rec.info.downloaded = state.downloaded();
                }
                (!held).then(|| (LogKind::Paused, format!("Paused at {}", live::size_text(rec.info.downloaded)), false))
            }
            Done::NoSpace(err) => {
                tracing::warn!(id, error = %err, "paused: disk full");
                rec.info.status = Status::Paused;
                let msg = format!("Paused: {err}");
                rec.info.error = Some(err);
                Some((LogKind::Waiting, msg, true))
            }
            Done::NoDrive(msg) => {
                tracing::info!(id, %msg, "waiting for the drive");
                // Back in the queue: it starts again by itself when the drive is back.
                rec.info.status = Status::Queued;
                rec.info.error = Some(msg.clone());
                Some((LogKind::Waiting, msg, false))
            }
            Done::NeedsLogin(err, realm) => {
                tracing::info!(id, error = %err, "waiting for a sign-in");
                rec.info.status = Status::Paused;
                let msg = format!("Waiting for a sign-in: {err}");
                rec.info.error = Some(err);
                rec.info.needs_login = Some(realm.filter(|r| !r.trim().is_empty()).unwrap_or_else(|| host_of(&rec.info.url)));
                Some((LogKind::Waiting, msg, true))
            }
            Done::NeedsLink(err) => {
                tracing::info!(id, error = %err, "waiting for a link from the browser");
                rec.info.status = Status::Paused;
                let msg = format!("Waiting for a new link from the browser: {err}");
                rec.info.error = Some(err);
                rec.info.needs_link = true;
                if rec.info.page_url.is_none() {
                    rec.info.page_url = Some(rec.info.url.clone());
                }
                Some((LogKind::Waiting, msg, true))
            }
            Done::Failed(err) => {
                rec.info.status = Status::Failed;
                let msg = format!("Failed: {err}");
                rec.info.error = Some(err);
                finished = true;
                Some((LogKind::Failed, msg, true))
            }
        };
        self.queue_write(rec);
        let info = rec.info.clone();
        if let Some((kind, msg, error)) = note {
            e.note(kind, msg, error);
        }
        drop(entries);
        self.flush_writes();
        self.emit(Event::Updated { downloads: vec![info.clone()] });
        if finished {
            self.emit_finished(info);
        }
        self.wake.notify_one();
    }

    /// Publish a batched progress update for running downloads.
    fn tick(&self) {
        let mut changed = Vec::new();
        let mut learned = Vec::new();
        self.sample_speeds();
        let mut entries = self.entries.lock();
        for e in entries.values_mut() {
            let Some(run) = &mut e.run else { continue };
            if !run.progress.has_changed().unwrap_or(false) {
                continue;
            }
            let p = run.progress.borrow_and_update().clone();
            if let Some(n) = p.server_limit
                && e.learned_limit != Some(n)
            {
                e.learned_limit = Some(n);
                learned.push((e.rec.info.id, e.rec.info.url.clone(), n));
            }
            let had_state = e.rec.state_path.is_some();
            apply_progress(&mut e.rec, &p);
            if !e.live.connected && p.phase == Phase::Downloading {
                e.live.connected = true;
                let msg = live::connected_text(&e.rec.info, &p);
                e.note(LogKind::Connected, msg, false);
            }
            if let Some(msg) = live::retry_note(&mut e.live, p.retries, p.last_retry_error.as_deref(), Instant::now()) {
                e.note(LogKind::Retried, msg, true);
            }
            // Persist the state path immediately so a crash can still resume; otherwise
            // write progress to the DB every few seconds.
            if (!had_state && e.rec.state_path.is_some()) || e.last_persist.elapsed() > Duration::from_secs(5) {
                e.last_persist = Instant::now();
                self.queue_write(&e.rec);
            }
            if !e.removed {
                changed.push(e.rec.info.clone());
            }
        }
        drop(entries);
        // One transaction for all of them, without the list locked.
        self.flush_writes();
        if !changed.is_empty() {
            self.emit(Event::Updated { downloads: changed });
        }
        for (id, url, n) in learned {
            self.note(id, LogKind::ServerLimit, format!("The server accepts only {n} connection(s)"), false);
            if let Some(site) = self.learn_limit(&url, n) {
                // Not `activity`: the log line above says it already.
                let message = format!("{site} accepts only {n} connection(s); SDM will remember that (Settings › Sites)");
                self.emit(Event::Activity { id, message, error: false });
            }
        }
    }

    /// Replace the address of a paused/failed download (e.g. an expired signed link) and
    /// continue the same file. The server's size must still match.
    pub fn refresh_url(&self, id: DownloadId, url: String, headers: Option<Vec<(String, String)>>) -> Result<()> {
        let parsed = url::Url::parse(url.trim()).map_err(|e| ManagerError::InvalidUrl(e.to_string()))?;
        if !matches!(parsed.scheme(), "http" | "https" | "ftp" | "ftps") {
            return Err(ManagerError::InvalidUrl(format!("unsupported scheme {}", parsed.scheme())));
        }
        let mut entries = self.entries.lock();
        let e = entries.get_mut(&id).ok_or(ManagerError::NotFound(id))?;
        if e.run.is_some() || e.rec.info.status == Status::Completed {
            return Err(ManagerError::Other("pause the download before changing its address".into()));
        }
        if e.rec.info.needs_link && e.rec.info.page_url.is_none() {
            e.rec.info.page_url = Some(e.rec.info.url.clone());
        }
        e.rec.info.needs_link = false;
        e.rec.info.url = parsed.to_string();
        e.note(LogKind::LinkRefreshed, format!("New address on {}", host_of(&e.rec.info.url)), false);
        if let Some(h) = headers {
            e.rec.headers = h;
        }
        if let Some(sp) = &e.rec.state_path
            && let Ok(mut s) = SavedState::load(Path::new(sp)) {
                s.url = e.rec.info.url.clone();
                s.final_url = e.rec.info.url.clone();
                s.headers = e.rec.headers.clone();
                // A different CDN node may use different validators; size is still checked.
                s.etag = None;
                s.last_modified = None;
                s.save().map_err(|err| ManagerError::Other(err.to_string()))?;
            }
        e.rec.info.status = Status::Queued;
        e.rec.info.error = None;
        self.write_now(&e.rec)?;
        let info = e.rec.info.clone();
        drop(entries);
        self.emit(Event::Updated { downloads: vec![info] });
        self.pages_step();
        self.wake.notify_one();
        Ok(())
    }

    /// The qualities a stream or video page offers (runs yt-dlp or reads the playlist).
    pub async fn media_choices(&self, id: DownloadId) -> Result<sdm_proto::MediaChoices> {
        let (url, headers, kind, current) = {
            let entries = self.entries.lock();
            let e = entries.get(&id).ok_or(ManagerError::NotFound(id))?;
            (e.rec.info.url.clone(), e.rec.headers.clone(), e.rec.info.kind.clone(), e.rec.quality.clone())
        };
        sources::network_check(self)?;
        let client = self.client_for_url(&url);
        let r = match kind.as_str() {
            "media" => sdm_media::quality::ytdlp_choices(&client, &url, &headers, &self.tool_net(&url)).await,
            "hls" => sdm_media::quality::hls_choices(&client, &url, &headers).await,
            "dash" => sdm_media::quality::dash_choices(&client, &url, &headers).await,
            _ => return Ok(sdm_proto::MediaChoices::default()),
        };
        // The quality picked when it was added (the browser's button) stays the pick.
        r.map(|c| sdm_proto::MediaChoices { current, ..c }).map_err(|e| ManagerError::Other(e.to_string()))
    }

    /// Multi-part sets an Extract was waiting on when SDM last stopped.
    pub fn saved_waiting_sets(&self) -> Vec<crate::postproc::WaitingSet> {
        self.store.load_value("waiting_sets").unwrap_or_default()
    }

    pub fn save_waiting_sets(&self, list: &[crate::postproc::WaitingSet]) {
        if let Err(e) = self.store.save_value("waiting_sets", &list) {
            tracing::warn!(error = %e, "could not save waiting sets");
        }
    }

    /// Saved-login storage (Windows Credential Manager); set by the service.
    pub fn set_login_store(&self, s: LoginStore) {
        *self.login_store.write() = Some(s);
    }

    /// Credentials for a link: in the link itself, signed in this session, or saved.
    pub fn credentials_for(&self, url: &str) -> Option<sdm_engine::Credentials> {
        let u = url::Url::parse(url).ok()?;
        if !u.username().is_empty() {
            let dec = |s: &str| percent_encoding::percent_decode_str(s).decode_utf8_lossy().into_owned();
            return Some(sdm_engine::Credentials { user: dec(u.username()), password: dec(u.password().unwrap_or("")) });
        }
        let host = host_of(url);
        if let Some(c) = self.logins.lock().get(&host) {
            return Some(c.clone());
        }
        let (user, password) = (self.login_store.read().as_ref()?.load)(&host)?;
        Some(sdm_engine::Credentials { user, password })
    }

    /// Sign in to a site: keep the login for this session (and in Windows if `remember`)
    /// and restart the downloads that were waiting for it. Returns how many restarted.
    pub fn sign_in(&self, host: &str, user: &str, password: &str, remember: bool) -> Result<usize> {
        let host = host.trim().to_ascii_lowercase();
        if host.is_empty() || user.is_empty() {
            return Err(ManagerError::Other("enter the site and a user name".into()));
        }
        self.logins.lock().insert(host.clone(), sdm_engine::Credentials { user: user.into(), password: password.into() });
        if let Some(store) = self.login_store.read().as_ref() {
            if remember {
                (store.save)(&host, user, password).map_err(|e| ManagerError::Other(format!("could not save the login: {e}")))?;
            } else {
                (store.delete)(&host);
            }
        }
        let mut restarted = Vec::new();
        {
            let mut entries = self.entries.lock();
            for e in entries.values_mut() {
                if e.run.is_none() && !e.removed && e.rec.info.needs_login.is_some() && host_of(&e.rec.info.url) == host {
                    e.rec.info.needs_login = None;
                    e.rec.info.error = None;
                    e.rec.info.status = Status::Queued;
                    self.queue_write(&e.rec);
                    restarted.push(e.rec.info.clone());
                }
            }
        }
        self.flush_writes();
        let n = restarted.len();
        if n > 0 {
            self.emit(Event::Updated { downloads: restarted });
            self.wake.notify_one();
        }
        Ok(n)
    }

    /// Forget a site's login (this session and the saved one).
    pub fn forget_login(&self, host: &str) {
        let host = host.trim().to_ascii_lowercase();
        self.logins.lock().remove(&host);
        if let Some(store) = self.login_store.read().as_ref() {
            (store.delete)(&host);
        }
    }

    /// Probe a download for the download-info dialog (signed in; forms aren't probed).
    pub async fn probe_download(&self, id: DownloadId) -> Result<Option<sdm_engine::ProbeInfo>> {
        let (url, headers, form) = {
            let entries = self.entries.lock();
            let e = entries.get(&id).ok_or(ManagerError::NotFound(id))?;
            (e.rec.info.url.clone(), e.rec.headers.clone(), e.rec.form.is_some())
        };
        if form {
            return Ok(None);
        }
        self.probe_url(&url, &headers).await.map(Some).map_err(|e| ManagerError::Other(e.to_string()))
    }

    /// The one row waiting for a browser link whose file has this name, if exactly one.
    pub fn waiting_for(&self, name: Option<&str>) -> Option<DownloadId> {
        let name = name.filter(|n| !n.trim().is_empty())?;
        let entries = self.entries.lock();
        let mut hits = entries.values().filter(|e| {
            !e.removed
                && e.run.is_none()
                && e.rec.info.needs_link
                && e.rec.info.status != Status::Completed
                && [e.rec.info.file_name.as_deref(), e.rec.requested_name.as_deref()]
                    .into_iter()
                    .flatten()
                    .any(|n| n.eq_ignore_ascii_case(name))
        });
        let first = hits.next()?.rec.info.id;
        hits.next().is_none().then_some(first)
    }

    /// The page to open in the browser for a row: the page it came from, else the page
    /// that linked to it (Referer), else its own address.
    pub fn page_for(&self, id: DownloadId) -> Result<String> {
        let entries = self.entries.lock();
        let e = entries.get(&id).ok_or(ManagerError::NotFound(id))?;
        let referer = e.rec.headers.iter().find(|(k, _)| k.eq_ignore_ascii_case("referer")).map(|(_, v)| v.clone());
        Ok(e.rec.info.page_url.clone().or(referer).unwrap_or_else(|| e.rec.info.url.clone()))
    }

    pub fn tools_status(&self) -> sdm_proto::ToolsStatus {
        let y = sdm_media::tools::ytdlp_path();
        sdm_proto::ToolsStatus {
            ytdlp: y.is_file().then(|| y.to_string_lossy().into_owned()),
            ffmpeg: sdm_media::tools::find_ffmpeg().map(|p| p.to_string_lossy().into_owned()),
            deno: sdm_media::tools::find_deno().map(|p| p.to_string_lossy().into_owned()),
        }
    }

    pub async fn install_ytdlp(&self) -> Result<String> {
        sources::network_check(self)?;
        // yt-dlp comes from GitHub: that link's client, and the same proxy / adapter for
        // `yt-dlp -U`.
        const RELEASES: &str = "https://github.com/yt-dlp/yt-dlp/releases/latest";
        let client = self.client_for_url(RELEASES);
        sdm_media::tools::ensure_ytdlp_with(&client, &self.tool_net(RELEASES))
            .await
            .map(|p| p.to_string_lossy().into_owned())
            .map_err(|e| ManagerError::Other(e.to_string()))
    }

    /// Push an event to all subscribers (e.g. `ShowWindow`).
    pub fn broadcast(&self, e: Event) {
        self.emit(e);
    }

    /// Mark a completed download as failed after the fact (e.g. blocked by antivirus).
    /// Actions to run now that `id` finished: its own (request + rules), with the global
    /// "extract archives" setting first.
    pub fn post_actions(&self, id: DownloadId) -> Vec<sdm_proto::PostAction> {
        let own = match self.entries.lock().get(&id) {
            Some(e) => e.rec.post.clone(),
            None => return Vec::new(),
        };
        let s = self.settings.read();
        let mut out = Vec::new();
        if s.extract_archives && !own.iter().any(|a| matches!(a, sdm_proto::PostAction::Extract { .. })) {
            out.push(sdm_proto::PostAction::Extract { delete_archive: s.delete_archive_after_extract });
        }
        out.extend(own);
        out
    }

    /// The file was moved by a post-download action.
    pub fn set_file_path(&self, id: DownloadId, path: &Path) {
        let mut entries = self.entries.lock();
        let Some(e) = entries.get_mut(&id) else { return };
        e.rec.info.file_path = Some(path.to_string_lossy().into_owned());
        if let Some(dir) = path.parent() {
            e.rec.info.dest_dir = dir.to_string_lossy().into_owned();
        }
        let _ = self.write_now(&e.rec);
        let info = e.rec.info.clone();
        drop(entries);
        self.emit(Event::Updated { downloads: vec![info] });
    }

    /// "Download again" for a finished download whose file is gone (moved or deleted,
    /// docs/FEATURE_PLAN.md F-6.5): fetched again from its address, into its folder. A
    /// torrent checks its files instead: what is missing is downloaded, the rest kept.
    /// Refused while the file is still there, so nothing is overwritten.
    pub async fn download_again(&self, id: DownloadId) -> Result<()> {
        let kind = self.entries.lock().get(&id).filter(|e| !e.removed).map(|e| e.rec.info.kind.clone()).ok_or(ManagerError::NotFound(id))?;
        if kind == "torrent" {
            return self.recheck_torrent(id).await;
        }
        let info = {
            let mut entries = self.entries.lock();
            let e = entries.get_mut(&id).ok_or(ManagerError::NotFound(id))?;
            if e.run.is_some() {
                return Ok(());
            }
            if e.rec.info.status != Status::Completed {
                return Err(ManagerError::InvalidParams("only a finished download can be downloaded again".into()));
            }
            if let Some(p) = e.rec.info.file_path.as_deref().filter(|p| Path::new(p).exists()) {
                return Err(ManagerError::InvalidParams(format!("{p} is still there")));
            }
            e.rec.info.file_path = None;
            e.rec.state_path = None;
            e.rec.info.downloaded = 0;
            e.rec.info.completed_at = None;
            e.rec.info.error = None;
            e.rec.info.status = Status::Queued;
            self.write_now(&e.rec)?;
            e.rec.info.clone()
        };
        self.emit(Event::Updated { downloads: vec![info] });
        self.activity(id, "Downloading again: the file was moved or deleted".into(), false);
        self.wake.notify_one();
        Ok(())
    }

    /// "Locate files…": the user moved this download's file (or a torrent's files) to
    /// `folder`. The row is linked up to the new place and carries on from there:
    /// - a finished file: the row points at it (Open, Show in folder, seeding);
    /// - an unfinished download: its partial file and resume state are taken from
    ///   `folder` and it is queued to continue where it stopped;
    /// - a torrent: the engine uses the new folder, checks what is there and downloads
    ///   only the pieces that are missing or damaged.
    ///
    /// Returns the folder the row now uses.
    pub async fn locate_files(&self, id: DownloadId, folder: &Path) -> Result<PathBuf> {
        if !folder.is_dir() {
            return Err(ManagerError::Other(format!("{} isn't a folder", folder.display())));
        }
        let rec = {
            let entries = self.entries.lock();
            let e = entries.get(&id).filter(|e| !e.removed).ok_or(ManagerError::NotFound(id))?;
            if e.run.is_some() && e.rec.info.kind != "torrent" {
                return Err(ManagerError::Other("pause it first".into()));
            }
            e.rec.clone()
        };
        let name = rec.info.file_name.clone().filter(|n| !n.is_empty());
        let (dir, state_path) = if rec.info.kind == "torrent" {
            (self.locate_torrent_files(id, folder).await?, rec.state_path.clone())
        } else {
            let name = name.as_deref().ok_or_else(|| ManagerError::Other("this download has no file yet".into()))?;
            let file = folder.join(name);
            if rec.info.status == Status::Completed {
                if !file.is_file() {
                    return Err(ManagerError::Other(format!("“{name}” isn't in {}", folder.display())));
                }
                (folder.to_path_buf(), rec.state_path.clone())
            } else {
                // Its partial file and resume state, moved along with it.
                let sp = sdm_engine::filename::with_suffix(&file, sdm_engine::state::STATE_SUFFIX);
                let mut st = SavedState::load(&sp).map_err(|_| ManagerError::Other(format!("the unfinished download of “{name}” isn't in {}", folder.display())))?;
                let part = folder.join(st.part_path.file_name().ok_or_else(|| ManagerError::Other("the resume state is damaged".into()))?);
                if !part.is_file() {
                    return Err(ManagerError::Other(format!("{} isn't in {}", part.file_name().unwrap_or_default().to_string_lossy(), folder.display())));
                }
                st.file_path = file;
                st.part_path = part;
                st.save().map_err(|e| ManagerError::Other(format!("couldn't update the resume state: {e}")))?;
                (folder.to_path_buf(), Some(sp.to_string_lossy().into_owned()))
            }
        };
        {
            let mut entries = self.entries.lock();
            let e = entries.get_mut(&id).ok_or(ManagerError::NotFound(id))?;
            e.rec.info.dest_dir = dir.to_string_lossy().into_owned();
            if let Some(n) = &name {
                e.rec.info.file_path = Some(dir.join(n).to_string_lossy().into_owned());
            }
            e.rec.state_path = state_path;
            // Chosen by the user now: rules no longer move it.
            e.auto_dest = false;
            self.write_now(&e.rec)?;
            let info = e.rec.info.clone();
            drop(entries);
            self.emit(Event::Updated { downloads: vec![info] });
        }
        let what = if rec.info.kind == "torrent" { "; checking them, missing or damaged pieces are downloaded again" } else { "" };
        self.activity(id, format!("Files found in {}{what}", dir.display()), false);
        if rec.info.kind == "torrent" || rec.info.status != Status::Completed {
            self.queue_again(id)?;
        }
        Ok(dir)
    }

    /// Queue a finished, paused or failed row (not running) to run again.
    fn queue_again(&self, id: DownloadId) -> Result<()> {
        let mut entries = self.entries.lock();
        let e = entries.get_mut(&id).ok_or(ManagerError::NotFound(id))?;
        if e.run.is_some() || e.removed || !matches!(e.rec.info.status, Status::Completed | Status::Paused | Status::Failed) {
            return Ok(());
        }
        e.rec.info.status = Status::Queued;
        e.rec.info.error = None;
        self.write_now(&e.rec)?;
        let info = e.rec.info.clone();
        drop(entries);
        self.emit(Event::Updated { downloads: vec![info] });
        self.wake.notify_one();
        Ok(())
    }

    /// Tell clients about something SDM did for a download, and add it to its log.
    pub fn activity(&self, id: DownloadId, message: String, error: bool) {
        self.note(id, LogKind::Info, message.clone(), error);
        self.emit(Event::Activity { id, message, error });
    }

    /// [`Manager::activity`] for the result of a post-download action.
    pub fn post_activity(&self, id: DownloadId, message: String, error: bool) {
        self.note(id, LogKind::PostProcessing, message.clone(), error);
        self.emit(Event::Activity { id, message, error });
    }

    pub fn mark_failed(&self, id: DownloadId, message: String) {
        let mut entries = self.entries.lock();
        let Some(e) = entries.get_mut(&id) else { return };
        e.rec.info.status = Status::Failed;
        e.note(LogKind::Failed, message.clone(), true);
        e.rec.info.error = Some(message);
        let _ = self.write_now(&e.rec);
        let info = e.rec.info.clone();
        drop(entries);
        self.emit(Event::Updated { downloads: vec![info] });
    }

    /// Number of downloads currently transferring (for sleep prevention, tray tooltip).
    pub fn active_count(&self) -> usize {
        self.entries.lock().values().filter(|e| e.run.is_some()).count()
    }

    pub fn total_speed(&self) -> f64 {
        self.entries.lock().values().filter(|e| e.run.is_some()).map(|e| e.rec.info.speed).sum()
    }

    /// Pause everything and wait for state to be saved (service shutdown). Downloads that
    /// were running are stored as queued, so the next start carries on with them (see
    /// `new`); stopping them for the shutdown leaves them paused, like a user's pause.
    pub async fn shutdown(&self) {
        self.stopping.store(true, std::sync::atomic::Ordering::SeqCst);
        let (tasks, interrupted): (Vec<Option<JoinHandle<()>>>, Vec<i64>) = {
            let mut entries = self.entries.lock();
            entries
                .iter_mut()
                .filter_map(|(id, e)| {
                    let r = e.run.as_mut()?;
                    r.cancel.cancel();
                    Some((r.task.take(), *id))
                })
                .unzip()
        };
        // Five seconds for all of them together, not each.
        let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        for t in tasks.into_iter().flatten() {
            let _ = tokio::time::timeout_at(deadline, t).await;
        }
        // A run that was still being started had no task to wait for: wait until it ended.
        while tokio::time::Instant::now() < deadline {
            let starting = {
                let entries = self.entries.lock();
                interrupted.iter().any(|id| entries.get(id).is_some_and(|e| e.run.is_some()))
            };
            if !starting {
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        self.flush_writes();
        {
            // Only the stored copy: in memory they stay paused, so nothing restarts them
            // while the service is going down.
            let entries = self.entries.lock();
            for id in interrupted {
                if let Some(e) = entries.get(&id)
                    && e.rec.info.status == Status::Paused
                {
                    let mut rec = e.rec.clone();
                    rec.info.status = Status::Queued;
                    let _ = self.write_now(&rec);
                }
            }
        }
        // The torrent engine saves its resume data and stops.
        self.shutdown_torrents().await;
    }
}

/// Whether a download's run takes SDM's speed limiters (yt-dlp gets a rate, torrents
/// have their own engine).
fn uses_limiters(info: &DownloadInfo) -> bool {
    sdm_engine::ftp::is_ftp_url(&info.url) || !matches!(info.kind.as_str(), "torrent" | "media")
}

/// A folder given with a download: an absolute one as it is, a relative one inside the
/// download folder (never above it: no "..").
fn explicit_folder(download_dir: &str, dir: &str) -> String {
    let dir = dir.trim();
    if Path::new(dir).is_absolute() || dir.starts_with("\\\\") {
        dir.to_string()
    } else {
        resolve_folder(download_dir, &sdm_rules::clean_folder(dir))
    }
}

/// A rule folder: absolute (`D:\x`, `\\server\share`) or inside the download folder.
fn resolve_folder(download_dir: &str, folder: &str) -> String {
    let p = Path::new(folder);
    if p.is_absolute() || folder.starts_with("\\\\") || folder.get(1..2) == Some(":") {
        folder.to_string()
    } else {
        Path::new(download_dir).join(folder).to_string_lossy().into_owned()
    }
}

/// Add/replace headers by name (case-insensitive).
/// A link's site for logins: host name only (no user, port or IPv6 brackets).
fn host_of(url: &str) -> String {
    url::Url::parse(url).ok().and_then(|u| u.host_str().map(|h| h.trim_start_matches('[').trim_end_matches(']').to_ascii_lowercase())).unwrap_or_default()
}

/// A multi-part set (folder + set key) and a part's place in it.
type SetPosition = (String, u32);

/// A download's multi-part set and its place in it.
fn set_position(rec: &Record) -> Option<SetPosition> {
    let name = rec.info.file_name.as_deref().or(rec.requested_name.as_deref())?;
    let v = sdm_proto::volumes::parse(name)?;
    Some((format!("{}|{}", rec.info.dest_dir.to_lowercase(), v.key()), v.index.unwrap_or(u32::MAX)))
}

/// The request's own headers plus its Referer, Cookie and User-Agent.
fn request_headers(req: &AddRequest) -> Vec<(String, String)> {
    let mut headers = req.headers.clone();
    for (k, v) in [("Referer", &req.referer), ("Cookie", &req.cookies), ("User-Agent", &req.user_agent)] {
        if let Some(v) = v.as_ref().filter(|s| !s.is_empty()) {
            headers.push((k.into(), v.clone()));
        }
    }
    headers
}

fn merge_headers(into: &mut Vec<(String, String)>, add: &[(String, String)]) {
    for (k, v) in add {
        into.retain(|(x, _)| !x.eq_ignore_ascii_case(k));
        into.push((k.clone(), v.clone()));
    }
}

fn apply_progress(rec: &mut Record, p: &Progress) {
    if p.phase == Phase::Probing {
        return;
    }
    if let Some(n) = &p.file_name {
        rec.info.file_name = Some(n.clone());
        if rec.info.kind == "http" || rec.info.kind == "torrent" {
            rec.info.category = category_for(n).to_string();
        }
    }
    if let Some(fp) = &p.file_path {
        rec.info.file_path = Some(fp.to_string_lossy().into_owned());
    }
    if let Some(sp) = &p.state_path {
        rec.state_path = Some(sp.to_string_lossy().into_owned());
    }
    rec.info.total = p.total.or(rec.info.total);
    rec.info.downloaded = p.downloaded;
    rec.info.speed = p.speed;
    rec.info.eta_secs = p.eta_secs;
    rec.info.connections = p.connections as u32;
    rec.info.resumable = p.resumable;
}

/// Delete a download's partial data, and its file once complete. `shared`: another download
/// (in the list or History) has the same file, so the file stays.
fn delete_download_files(rec: &Record, shared: bool) {
    if rec.info.kind == "torrent" {
        if !shared {
            delete_torrent_content(rec);
        }
        return;
    }
    if let Some(sp) = &rec.state_path {
        if let Ok(s) = SavedState::load(Path::new(sp)) {
            let _ = std::fs::remove_file(&s.part_path);
        }
        let _ = std::fs::remove_file(sp);
    }
    if shared {
        return;
    }
    if let Some(fp) = &rec.info.file_path {
        let p = Path::new(fp);
        let part = sdm_engine::filename::with_suffix(p, sdm_engine::state::PART_SUFFIX);
        let _ = std::fs::remove_file(part);
        if rec.info.status == Status::Completed {
            let _ = std::fs::remove_file(p);
        }
    }
}

/// A torrent's content: its file or folder, `save path\name`, and nothing else (the engine
/// deletes it too when it still has the torrent).
fn delete_torrent_content(rec: &Record) {
    let Some(fp) = rec.info.file_path.as_deref() else { return };
    let p = Path::new(fp);
    let named = p.file_name().is_some_and(|n| !n.to_string_lossy().trim().is_empty());
    let inside = p.parent().is_some_and(|d| same_dir(&d.to_string_lossy(), &rec.info.dest_dir));
    if !named || !inside || same_dir(fp, &rec.info.dest_dir) {
        return;
    }
    let r = match std::fs::symlink_metadata(p) {
        Ok(m) if m.file_type().is_symlink() => return,
        // A folder only if this torrent made it: one that existed before the download was
        // added (a folder of the user's that happens to share the torrent's name) may hold
        // other files. The engine, when it still has the torrent, deletes exactly its own.
        Ok(m) if m.is_dir() => {
            let made_by_us = m.created().ok().and_then(|c| c.duration_since(std::time::UNIX_EPOCH).ok()).is_some_and(|c| c.as_millis() as i64 + 60_000 >= rec.info.created_at);
            if !made_by_us {
                tracing::info!(path = %p.display(), "torrent folder kept: it existed before the download");
                return;
            }
            std::fs::remove_dir_all(p)
        }
        Ok(_) => std::fs::remove_file(p),
        Err(_) => return,
    };
    if let Err(e) = r {
        tracing::debug!(path = %p.display(), error = %e, "torrent content not deleted");
    }
}

#[cfg(test)]
mod tool_net_tests {
    #[test]
    fn ytdlp_gets_the_same_route_as_the_downloads() {
        let ip: std::net::IpAddr = "10.2.0.2".parse().unwrap();
        let t = super::tool_net(Some("http://proxy:3128".into()), false, Some(ip));
        assert_eq!((t.proxy.as_deref(), t.source_address), (Some("http://proxy:3128"), Some(ip)));
        // "No proxy" (or a PAC "DIRECT") must not fall back to the Windows proxy.
        assert_eq!(super::tool_net(None, true, None).proxy.as_deref(), Some(""));
        // Following Windows: yt-dlp's default, which reads the Windows proxy settings.
        assert_eq!(super::tool_net(None, false, None), sdm_media::ytdlp::ToolNet::default());
    }

    #[test]
    fn only_global_ipv6_is_used_for_torrents() {
        let g = |s: &str| super::is_global_v6(&s.parse().unwrap());
        assert!(g("2401:4900:1c2a::17"));
        assert!(!g("fe80::1") && !g("fd12::1") && !g("::1") && !g("10.0.0.2"));
    }
}
