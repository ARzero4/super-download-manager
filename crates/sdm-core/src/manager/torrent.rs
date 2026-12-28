//! Torrents (magnet links and `.torrent` files) through the libtorrent sidecar,
//! `sdm-torrent.exe`, which SDM starts the first time a torrent runs. A torrent row works
//! like any other download: queues, limits, pause, resume, remove, post-actions. Its
//! torrent id is kept as `state_path = "torrent:<id>"`, so a restart picks it up again.

use super::{Done, Manager, ManagerError, Result};
use crate::store::Record;
use sdm_engine::{Phase, Progress};
use sdm_torrent::client::{SidecarClient, SidecarConfig};
use sdm_torrent::{AddTorrent, SessionSettings, TorrentBackend, TorrentId, TorrentSource, TorrentState};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::watch;
use tokio_util::sync::CancellationToken;

mod webseed;

const PREFIX: &str = "torrent:";

/// Torrents to remove from the engine when it next starts: (torrent id, delete files).
const PENDING_REMOVALS: &str = "torrent_removals";

/// What the app shows for one torrent.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct TorrentDetails {
    pub status: sdm_torrent::TorrentStatus,
    /// Why it may be slow, most important first, each with an optional one-click fix.
    pub slow: Vec<sdm_torrent::boost::SlowReason>,
    /// Peers outside can connect to us (port mapped, or someone connected in).
    pub reachable: Option<bool>,
    /// This torrent's seeding choice: "settings", "always" or "never".
    #[serde(default)]
    pub seeding: String,
}

fn session_reachable(s: &sdm_torrent::SessionStatus) -> Option<bool> {
    use sdm_torrent::Reachability as R;
    match s.reachability {
        R::Reachable | R::PortMapped { .. } => Some(true),
        R::NotReachable | R::MappedUnreached { .. } => Some(false),
        R::Unknown => None,
    }
}

/// The engine's peer as the wire type clients see (they don't link the torrent crate).
fn peer_to_proto(p: sdm_torrent::PeerInfo) -> sdm_proto::live::TorrentPeer {
    sdm_proto::live::TorrentPeer {
        addr: p.addr,
        client: p.client,
        utp: p.utp,
        encrypted: p.encrypted,
        incoming: p.incoming,
        seed: p.seed,
        web_seed: p.web_seed,
        download_rate: p.download_rate,
        upload_rate: p.upload_rate,
        progress: p.progress,
    }
}

/// A running torrent's progress is read from the engine's status events (about once a
/// second for torrents that changed); it is asked for directly this often as well, and at
/// once when the engine reports a state change, so nothing is missed.
const STATUS_POLL: Duration = Duration::from_secs(5);
/// The engine is started again at most this often after it stopped by itself...
const RESTART_EVERY: Duration = Duration::from_secs(10);
/// ...and SDM gives up after this many stops, each within this long of the previous start,
/// until the settings change.
const RAPID_STOPS: u32 = 5;
const RAPID_WINDOW: Duration = Duration::from_secs(60);

#[derive(Default)]
pub(super) struct Torrents {
    config: parking_lot::RwLock<Option<SidecarConfig>>,
    /// The running engine: none before first use, and none again once it has stopped by
    /// itself (crashed or killed), so the next use starts a new one.
    engine: parking_lot::RwLock<Option<Engine>>,
    /// One start at a time.
    starting: tokio::sync::Mutex<()>,
    restarts: parking_lot::Mutex<Restarts>,
    /// Rows whose files the user asked to check (Recheck, Locate): their run says what
    /// the check found once it ends.
    checks: parking_lot::Mutex<std::collections::HashSet<super::DownloadId>>,
}

/// A running engine and its status events, fanned out per torrent.
#[derive(Clone)]
struct Engine {
    client: Arc<SidecarClient>,
    hub: Arc<StatusHub>,
}

/// When the engine was started and how often it stopped by itself soon after.
#[derive(Default)]
struct Restarts {
    last_start: Option<std::time::Instant>,
    rapid_stops: u32,
    gave_up: bool,
}

impl Torrents {
    fn current(&self) -> Option<Arc<SidecarClient>> {
        self.engine.read().as_ref().map(|e| e.client.clone())
    }

    /// The engine `client` stopped by itself (a request found it gone): forget it, so the
    /// next use starts a new one, and count the stop for the back-off.
    fn engine_died(&self, client: &Arc<SidecarClient>) {
        let mut engine = self.engine.write();
        if !engine.as_ref().is_some_and(|e| Arc::ptr_eq(&e.client, client)) {
            return; // already replaced
        }
        *engine = None;
        drop(engine);
        let mut r = self.restarts.lock();
        let rapid = r.last_start.is_some_and(|t| t.elapsed() < RAPID_WINDOW);
        r.rapid_stops = if rapid { r.rapid_stops + 1 } else { 1 };
        if r.rapid_stops >= RAPID_STOPS {
            r.gave_up = true;
        }
        tracing::warn!(stops = r.rapid_stops, gave_up = r.gave_up, "the torrent engine stopped by itself");
    }

    /// Settings changed: a engine that kept stopping may be tried again.
    pub(super) fn reset_restarts(&self) {
        let mut r = self.restarts.lock();
        r.rapid_stops = 0;
        r.gave_up = false;
    }
}

/// The latest status of each running torrent, from the engine's events.
#[derive(Default)]
struct StatusHub {
    rows: parking_lot::Mutex<std::collections::HashMap<TorrentId, HubRow>>,
}

struct HubRow {
    status: watch::Sender<Option<sdm_torrent::TorrentStatus>>,
    /// The engine reported a change for this torrent (state, metadata, error, finished):
    /// ask for its status now.
    nudge: Arc<tokio::sync::Notify>,
    users: usize,
}

impl StatusHub {
    fn watch(&self, id: &TorrentId) -> (watch::Receiver<Option<sdm_torrent::TorrentStatus>>, Arc<tokio::sync::Notify>) {
        let mut rows = self.rows.lock();
        let row = rows.entry(id.clone()).or_insert_with(|| HubRow { status: watch::channel(None).0, nudge: Default::default(), users: 0 });
        row.users += 1;
        (row.status.subscribe(), row.nudge.clone())
    }

    fn unwatch(&self, id: &TorrentId) {
        let mut rows = self.rows.lock();
        if let Some(row) = rows.get_mut(id) {
            row.users -= 1;
            if row.users == 0 {
                rows.remove(id);
            }
        }
    }

    fn handle(&self, e: sdm_torrent::protocol::Event) {
        use sdm_torrent::protocol::Event as E;
        let rows = self.rows.lock();
        match e {
            E::Status { torrents } => {
                for st in torrents {
                    if let Some(row) = rows.get(&st.id) {
                        row.status.send_replace(Some(st));
                    }
                }
            }
            E::StateChanged { id, .. } | E::Finished { id } | E::TorrentError { id, .. } | E::MetadataReceived { id, .. } | E::Removed { id } => {
                if let Some(row) = rows.get(&id) {
                    row.nudge.notify_one();
                }
            }
            _ => {}
        }
    }
}

/// Pass an engine's events to its hub until the engine is gone.
async fn fan_out(mut rx: tokio::sync::broadcast::Receiver<sdm_torrent::protocol::Event>, hub: std::sync::Weak<StatusHub>) {
    use tokio::sync::broadcast::error::RecvError;
    loop {
        match rx.recv().await {
            Ok(e) => match hub.upgrade() {
                Some(h) => h.handle(e),
                None => return,
            },
            // Missed some: the next poll catches up.
            Err(RecvError::Lagged(_)) => continue,
            Err(RecvError::Closed) => return,
        }
    }
}

/// Unregisters a torrent from the hub when its run ends.
struct HubGuard(Arc<StatusHub>, TorrentId);

impl Drop for HubGuard {
    fn drop(&mut self) {
        self.0.unwatch(&self.1);
    }
}

fn is_gone(e: &sdm_torrent::TorrentError) -> bool {
    matches!(e, sdm_torrent::TorrentError::Gone(_))
}

/// Whether a link is a torrent: a magnet link, or an http(s) or local `file:` link to a
/// `.torrent` file.
pub fn is_torrent_link(url: &str) -> bool {
    let l = url.trim().to_ascii_lowercase();
    l.starts_with("magnet:?")
        || ((l.starts_with("http://") || l.starts_with("https://") || l.starts_with("file:///")) && l.split(['?', '#']).next().is_some_and(|p| p.ends_with(".torrent")))
}

/// A local `.torrent` file's path, from its `file:///` link.
pub(crate) fn local_torrent(url: &str) -> Option<PathBuf> {
    let u = url::Url::parse(url.trim()).ok()?;
    (u.scheme() == "file" && u.path().to_ascii_lowercase().ends_with(".torrent")).then(|| u.to_file_path().ok()).flatten()
}

/// The info-hashes a magnet link names, as lowercase hex: `btih` (v1, hex or base32) and
/// `btmh` (v2, cut to the 20 bytes libtorrent uses as the torrent's id).
pub(crate) fn magnet_hashes(url: &str) -> Vec<String> {
    let Ok(u) = url::Url::parse(url.trim()) else { return Vec::new() };
    if u.scheme() != "magnet" {
        return Vec::new();
    }
    u.query_pairs()
        .filter(|(k, _)| k == "xt")
        .filter_map(|(_, v)| {
            let v = v.to_ascii_lowercase();
            if let Some(h) = v.strip_prefix("urn:btih:") {
                match h.len() {
                    40 if h.bytes().all(|b| b.is_ascii_hexdigit()) => Some(h.to_string()),
                    32 => base32_hex(h),
                    _ => None,
                }
            } else {
                // multihash: 0x12 (sha2-256), 0x20 (32 bytes), then the hash.
                v.strip_prefix("urn:btmh:1220").filter(|h| h.len() == 64 && h.bytes().all(|b| b.is_ascii_hexdigit())).map(|h| h[..40].to_string())
            }
        })
        .collect()
}

/// RFC 4648 base32 (no padding) as lowercase hex.
fn base32_hex(s: &str) -> Option<String> {
    let (mut bits, mut acc, mut out) = (0u32, 0u64, String::new());
    for c in s.bytes() {
        let v = match c {
            b'a'..=b'z' => c - b'a',
            b'2'..=b'7' => c - b'2' + 26,
            _ => return None,
        };
        acc = (acc << 5) | v as u64;
        bits += 5;
        if bits >= 8 {
            bits -= 8;
            out.push_str(&format!("{:02x}", (acc >> bits) & 0xff));
        }
    }
    (out.len() == 40).then_some(out)
}

/// The tracker (`tr`) and web seed (`ws`) links of a magnet.
pub(crate) fn magnet_sources(url: &str) -> Vec<String> {
    url::Url::parse(url.trim())
        .map(|u| u.query_pairs().filter(|(k, _)| k == "tr" || k == "ws").map(|(_, v)| v.into_owned()).collect())
        .unwrap_or_default()
}

/// The torrent id kept in a record, if it has been added to the sidecar.
pub(super) fn torrent_id(rec: &Record) -> Option<TorrentId> {
    rec.state_path.as_deref().and_then(|s| s.strip_prefix(PREFIX)).map(|t| TorrentId(t.to_string()))
}

impl Manager {
    /// Where `sdm-torrent.exe` is and where it keeps its data; set by the service.
    pub fn set_torrent_sidecar(&self, exe: PathBuf, data_dir: PathBuf) {
        *self.torrents.config.write() = Some(SidecarConfig::new(exe, data_dir));
    }

    /// The torrent session's settings, from SDM's.
    fn torrent_settings(&self) -> SessionSettings {
        // Tests run offline: no DHT, port mapping or local discovery.
        let local = std::env::var_os("SDM_TORRENT_LOCAL_ONLY").is_some();
        let mut t = session_settings(&self.settings(), local);
        // Same network rules as every other download: the VPN adapter and its kill switch.
        if !local {
            t.bind_ip = *self.bound_ip.read();
            // The adapter's IPv6 addresses too, so a bound session still has IPv6 peers.
            if t.bind_ip.is_some() {
                t.bind_extra = self.bound_v6.read().clone();
            }
        }
        t.network_blocked = self.network_held();
        // Seeding stops on a metered connection (SeedingRules.stop_on_metered).
        t.metered = self.is_metered();
        t
    }

    /// The running torrent engine's process id (tests kill it to check the restart).
    #[doc(hidden)]
    pub fn torrent_engine_pid(&self) -> Option<u32> {
        self.torrents.current().and_then(|c| c.pid())
    }

    /// `sdm-torrent.exe`, if this build has torrents (the service checks the firewall for it).
    pub fn torrent_engine_exe(&self) -> Option<PathBuf> {
        self.torrents.config.read().as_ref().map(|c| c.exe.clone())
    }

    /// Whether peers can reach the torrent port. `firewall` is left "unknown": the service
    /// fills it in.
    pub async fn torrent_network(&self) -> sdm_proto::live::TorrentNetwork {
        use sdm_torrent::Reachability as R;
        let mut n = sdm_proto::live::TorrentNetwork { firewall: "unknown".into(), reachability: "unknown".into(), ..Default::default() };
        let Some(c) = self.torrents.current() else { return n };
        let Ok(st) = c.session_status().await else { return n };
        n.running = true;
        n.listen_port = st.listen_port;
        n.listen_error = st.listen_error;
        n.dht_nodes = st.dht_nodes;
        n.reachability = match st.reachability {
            R::Unknown => "unknown",
            R::Reachable => "reachable",
            R::PortMapped { external_port } => {
                n.external_port = Some(external_port);
                n.mapped_by = st.port_mapper;
                "mapped"
            }
            R::MappedUnreached { external_port } => {
                n.external_port = Some(external_port);
                n.mapped_by = st.port_mapper;
                "mapped_unreached"
            }
            R::NotReachable => "not_reachable",
        }
        .into();
        n
    }

    /// The running engine, started if it isn't running. After it stopped by itself it is
    /// started again at most every [`RESTART_EVERY`] (this waits for that), and not at
    /// all after [`RAPID_STOPS`] quick stops in a row, until the settings change.
    async fn torrent_engine(&self) -> Result<Engine> {
        if let Some(e) = self.torrents.engine.read().clone() {
            return Ok(e);
        }
        let cfg = self.torrents.config.read().clone().ok_or_else(|| ManagerError::Other("torrents aren't available in this build".into()))?;
        if !cfg.exe.is_file() {
            return Err(ManagerError::Other(format!("torrents need {} next to SDM", cfg.exe.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default())));
        }
        let _one = self.torrents.starting.lock().await;
        if let Some(e) = self.torrents.engine.read().clone() {
            return Ok(e); // started meanwhile
        }
        let wait = {
            let r = self.torrents.restarts.lock();
            if r.gave_up {
                return Err(ManagerError::Other("the torrent engine keeps stopping; change a torrent setting or restart SDM to try again".into()));
            }
            r.last_start.map(|t| RESTART_EVERY.saturating_sub(t.elapsed())).unwrap_or_default()
        };
        if !wait.is_zero() {
            tokio::time::sleep(wait).await;
        }
        if self.stopping.load(std::sync::atomic::Ordering::SeqCst) {
            return Err(ManagerError::Other("SDM is shutting down".into()));
        }
        self.torrents.restarts.lock().last_start = Some(std::time::Instant::now());
        let settings = self.torrent_settings();
        let c = match SidecarClient::spawn(&cfg, &settings).await {
            Ok((c, _start)) => Arc::new(c),
            Err(e) => {
                // A start that fails counts like a quick stop.
                let mut r = self.torrents.restarts.lock();
                r.rapid_stops += 1;
                if r.rapid_stops >= RAPID_STOPS {
                    r.gave_up = true;
                }
                return Err(ManagerError::Other(format!("could not start the torrent engine: {e}")));
            }
        };
        let hub = Arc::new(StatusHub::default());
        tokio::spawn(fan_out(c.subscribe(), Arc::downgrade(&hub)));
        let engine = Engine { client: c.clone(), hub };
        *self.torrents.engine.write() = Some(engine.clone());
        drop(_one);
        self.apply_pending_removals(&c).await;
        Ok(engine)
    }

    /// Send changed limits / network state to a running torrent engine.
    pub(super) fn push_torrent_settings(&self) {
        if let Some(c) = self.torrents.current() {
            let s = self.torrent_settings();
            tokio::spawn(async move {
                if let Err(e) = c.apply_settings(s).await {
                    tracing::warn!(error = %e, "torrent settings not applied");
                }
            });
        }
    }

    fn torrent_of(&self, id: super::DownloadId) -> Result<TorrentId> {
        let entries = self.entries.lock();
        let e = entries.get(&id).ok_or(ManagerError::NotFound(id))?;
        if e.rec.info.kind != "torrent" {
            return Err(ManagerError::Other("not a torrent".into()));
        }
        torrent_id(&e.rec).ok_or_else(|| ManagerError::Other("this torrent hasn't started yet".into()))
    }

    /// A torrent's files, trackers, swarm, and the reasons it may be slow (with fixes).
    pub async fn torrent_details(&self, id: super::DownloadId) -> Result<TorrentDetails> {
        let tid = self.torrent_of(id)?;
        let c = self.torrents.current().ok_or_else(|| ManagerError::Other("the torrent engine isn't running".into()))?;
        let status = c.status(Some(tid), true).await.map_err(|e| ManagerError::Other(e.to_string()))?.into_iter().next().ok_or_else(|| ManagerError::Other("the engine doesn't know this torrent".into()))?;
        let session = c.session_status().await.map_err(|e| ManagerError::Other(e.to_string()))?;
        let slow = sdm_torrent::boost::diagnose(&status, &session, &self.torrent_settings());
        let seeding = seeding_mode(status.seeding.as_ref()).to_string();
        Ok(TorrentDetails { status, slow, reachable: session_reachable(&session), seeding })
    }

    /// "Recheck files": hash every piece on disk again; pieces that fail (corrupted or
    /// missing data) are downloaded again, nothing else is. A finished, paused or failed
    /// row is queued again: libtorrent doesn't check a paused torrent, and the row brings
    /// it back to Completed once the check (and any repair) is done.
    pub async fn recheck_torrent(&self, id: super::DownloadId) -> Result<()> {
        let tid = self.torrent_of(id)?;
        let c = self.torrents.current().ok_or_else(|| ManagerError::Other("the torrent engine isn't running".into()))?;
        c.force_recheck(tid).await.map_err(|e| ManagerError::Other(e.to_string()))?;
        self.torrents.checks.lock().insert(id);
        self.activity(id, "Checking the files again: pieces that fail the check are downloaded again".into(), false);
        self.queue_again(id)
    }

    /// "Ask trackers for peers now": announce to every tracker (and DHT) at once instead of
    /// at their next turn, for a torrent that has too few peers.
    pub async fn reannounce_torrent(&self, id: super::DownloadId) -> Result<()> {
        let tid = self.torrent_of(id)?;
        let c = self.torrents.current().ok_or_else(|| ManagerError::Other("the torrent engine isn't running".into()))?;
        c.force_reannounce(tid).await.map_err(|e| ManagerError::Other(e.to_string()))?;
        self.activity(id, "Asked the trackers for more peers".into(), false);
        Ok(())
    }

    /// The engine's resume data for a torrent (it holds the `info` dictionary and the
    /// trackers). A running engine saves it first, so it is current.
    async fn torrent_resume_data(&self, tid: &TorrentId) -> Option<Vec<u8>> {
        if let Some(c) = self.torrents.current() {
            let _ = c.save_resume().await;
        }
        let dir = self.torrents.config.read().as_ref()?.data_dir.join("torrents");
        std::fs::read(dir.join(format!("{}.resume", tid.as_str().to_ascii_lowercase()))).ok()
    }

    /// "Copy magnet link": the torrent's info-hash, name and trackers (the engine's, or the
    /// saved ones while it isn't running).
    pub async fn torrent_magnet(&self, id: super::DownloadId) -> Result<String> {
        let rec = self.entries.lock().get(&id).filter(|e| !e.removed).map(|e| e.rec.clone()).ok_or(ManagerError::NotFound(id))?;
        if rec.info.kind != "torrent" {
            return Err(ManagerError::Other("not a torrent".into()));
        }
        let Some(tid) = torrent_id(&rec) else {
            // Not started yet: the link it was added with is the best there is.
            return if rec.info.url.starts_with("magnet:") { Ok(rec.info.url) } else { Err(ManagerError::Other("this torrent hasn't started yet".into())) };
        };
        let live = match self.torrents.current() {
            Some(c) => c.status(Some(tid.clone()), true).await.ok().and_then(|v| v.into_iter().next()),
            None => None,
        };
        let (name, trackers) = match live {
            Some(s) => (s.name, s.trackers.into_iter().map(|t| t.url).collect::<Vec<_>>()),
            None => {
                let trackers = self.torrent_resume_data(&tid).await.map(|r| sdm_torrent::export::resume_trackers(&r)).unwrap_or_default();
                (rec.info.display_name(), trackers)
            }
        };
        Ok(sdm_torrent::export::magnet_uri(tid.as_str(), &name, &trackers))
    }

    /// "Save .torrent file": written to `path` from the engine's resume data (its `info`
    /// dictionary as is, so the file has the same info-hash, and its trackers).
    pub async fn export_torrent(&self, id: super::DownloadId, path: &std::path::Path) -> Result<()> {
        let tid = self.torrent_of(id)?;
        let resume = self.torrent_resume_data(&tid).await.ok_or_else(|| ManagerError::Other("the torrent engine has nothing saved for this torrent yet".into()))?;
        let bytes = sdm_torrent::export::torrent_file_from_resume(&resume).ok_or_else(|| ManagerError::Other("this torrent's details (its file list) aren't known yet".into()))?;
        std::fs::write(path, bytes).map_err(|e| ManagerError::Other(format!("cannot write {}: {e}", path.display())))?;
        Ok(())
    }

    /// "Locate files…" for a torrent: its files were moved to `folder` (the folder that
    /// holds the torrent's file or folder, or that folder itself). The engine uses the new
    /// place (nothing is moved), checks what is there, and the row carries on: pieces that
    /// are missing or damaged are downloaded, the rest is kept.
    pub(super) async fn locate_torrent_files(&self, id: super::DownloadId, folder: &std::path::Path) -> Result<PathBuf> {
        let rec = self.entries.lock().get(&id).filter(|e| !e.removed).map(|e| e.rec.clone()).ok_or(ManagerError::NotFound(id))?;
        let save = match rec.info.file_name.as_deref().filter(|n| !n.is_empty()) {
            // Not known yet (no metadata): the files go there when they come.
            None => folder.to_path_buf(),
            Some(name) if folder.join(name).exists() => folder.to_path_buf(),
            // The torrent's own folder was picked.
            Some(name) if folder.file_name().is_some_and(|f| f.to_string_lossy().eq_ignore_ascii_case(name)) && folder.parent().is_some() => folder.parent().unwrap_or(folder).to_path_buf(),
            Some(name) => return Err(ManagerError::Other(format!("“{name}” isn't in {}", folder.display()))),
        };
        // The engine keeps the folder in its resume data: tell it (starting it if need be),
        // else the row would resume in the old folder. A torrent the engine doesn't have is
        // added in the row's folder and checked then.
        if let Some(tid) = torrent_id(&rec) {
            let engine = self.torrent_engine().await?;
            match engine.client.set_save_path(tid.clone(), save.clone()).await {
                Ok(()) => {
                    engine.client.force_recheck(tid).await.map_err(|e| ManagerError::Other(e.to_string()))?;
                    self.torrents.checks.lock().insert(id);
                }
                Err(e) if e.code() == Some(sdm_torrent::ErrorCode::NotFound) => {}
                Err(e) => return Err(ManagerError::Other(e.to_string())),
            }
        }
        Ok(save)
    }

    /// "Remove trackers that don't work": those failing for a reason that doesn't heal by
    /// itself (the name is gone, parked, refused, or not a tracker), after a few tries.
    /// Trackers that only time out stay: they may be back. Never for a private torrent.
    pub async fn remove_dead_trackers(&self, id: super::DownloadId) -> Result<usize> {
        let tid = self.torrent_of(id)?;
        let c = self.torrents.current().ok_or_else(|| ManagerError::Other("the torrent engine isn't running".into()))?;
        let err = |e: sdm_torrent::TorrentError| ManagerError::Other(e.to_string());
        let st = c.status(Some(tid.clone()), true).await.map_err(err)?.into_iter().next().ok_or_else(|| ManagerError::Other("the engine doesn't know this torrent".into()))?;
        if st.private {
            return Err(ManagerError::Other("this is a private torrent: its trackers are its tracker's to choose".into()));
        }
        let dead = dead_trackers(&st.trackers);
        if dead.is_empty() {
            return Ok(0);
        }
        let n = c.remove_trackers(tid, dead).await.map_err(err)? as usize;
        self.activity(id, format!("Removed {n} trackers that don't work"), false);
        Ok(n)
    }

    /// "Get a fresh list": the community's current best public trackers (ngosang/trackerslist),
    /// fetched once when the user asks, without those SDM already adds and those whose
    /// name doesn't resolve to a public address (gone, parked at 0.0.0.0 or this PC).
    pub async fn fresh_trackers(&self) -> Result<Vec<String>> {
        const LIST: &str = "https://raw.githubusercontent.com/ngosang/trackerslist/master/trackers_best.txt";
        // The name lookups below would go out on the real network too.
        super::sources::network_check(self)?;
        let resp = self.client_for_url(LIST).get(LIST).timeout(Duration::from_secs(20)).send().await.map_err(|e| ManagerError::Other(format!("couldn't get the list: {e}")))?;
        if !resp.status().is_success() {
            return Err(ManagerError::Other(format!("couldn't get the list: HTTP {}", resp.status().as_u16())));
        }
        let text = resp.text().await.map_err(|e| ManagerError::Other(format!("couldn't get the list: {e}")))?;
        let builtin = sdm_torrent::boost::parse_tracker_list(&sdm_torrent::boost::BUILTIN_TRACKERS.join("
"));
        let list: Vec<String> = sdm_torrent::boost::parse_tracker_list(&text).into_iter().filter(|t| !builtin.contains(t)).take(40).collect();
        let mut checks = tokio::task::JoinSet::new();
        for (i, t) in list.into_iter().enumerate() {
            checks.spawn(async move { tracker_resolves_publicly(&t).await.then_some((i, t)) });
        }
        let mut good: Vec<(usize, String)> = checks.join_all().await.into_iter().flatten().collect();
        good.sort();
        Ok(good.into_iter().map(|(_, t)| t).collect())
    }

    /// The torrent engine's counters (libtorrent session stats), for measuring.
    pub async fn torrent_stats(&self, prefixes: Vec<String>) -> Result<sdm_torrent::EngineStats> {
        let c = self.torrents.current().ok_or_else(|| ManagerError::Other("the torrent engine isn't running".into()))?;
        c.stats(prefixes).await.map_err(|e| ManagerError::Other(e.to_string()))
    }

    /// Change libtorrent settings by name until the engine restarts (A/B tests).
    pub async fn torrent_tune(&self, set: Vec<sdm_torrent::RawSetting>, reset: Vec<String>) -> Result<Vec<sdm_torrent::RawSetting>> {
        let c = self.torrents.current().ok_or_else(|| ManagerError::Other("the torrent engine isn't running".into()))?;
        c.tune(set, reset).await.map_err(|e| ManagerError::Other(e.to_string()))
    }

    /// A torrent's connected peers, fastest first (the Peers tab). Asks the engine each
    /// time; nothing is kept.
    pub async fn torrent_peers(&self, id: super::DownloadId) -> Result<Vec<sdm_proto::live::TorrentPeer>> {
        let tid = self.torrent_of(id)?;
        let c = self.torrents.current().ok_or_else(|| ManagerError::Other("the torrent engine isn't running".into()))?;
        let mut peers: Vec<_> = c.peers(tid).await.map_err(|e| ManagerError::Other(e.to_string()))?.into_iter().map(peer_to_proto).collect();
        peers.sort_by_key(|p| std::cmp::Reverse(p.download_rate));
        Ok(peers)
    }

    /// Choose which files of a torrent to download (one flag per file, in order).
    pub async fn set_torrent_files(&self, id: super::DownloadId, wanted: Vec<bool>) -> Result<()> {
        let tid = self.torrent_of(id)?;
        let c = self.torrents.current().ok_or_else(|| ManagerError::Other("the torrent engine isn't running".into()))?;
        if !wanted.iter().any(|w| *w) {
            return Err(ManagerError::Other("choose at least one file".into()));
        }
        let p = wanted.into_iter().map(|w| if w { sdm_torrent::FilePriority::Normal } else { sdm_torrent::FilePriority::Skip }).collect();
        c.set_file_priorities(tid, p).await.map_err(|e| ManagerError::Other(e.to_string()))
    }

    /// Add the user's trackers and HTTP mirrors (web seeds) to a torrent. Links are told
    /// apart by their address: `udp://…` or one ending in `/announce` is a tracker, any
    /// other http(s) link a mirror of the content. Returns (trackers, mirrors) added.
    pub async fn add_torrent_sources(&self, id: super::DownloadId, links: &[String]) -> Result<(usize, usize)> {
        let (trackers, mirrors) = split_sources(links);
        if trackers.is_empty() && mirrors.is_empty() {
            return Err(ManagerError::Other("no tracker or http(s) mirror link found".into()));
        }
        let tid = self.torrent_of(id)?;
        let c = self.torrents.current().ok_or_else(|| ManagerError::Other("the torrent engine isn't running".into()))?;
        let err = |e: sdm_torrent::TorrentError| ManagerError::Other(e.to_string());
        if !trackers.is_empty() {
            c.add_trackers(tid.clone(), trackers.clone()).await.map_err(err)?;
        }
        if !mirrors.is_empty() {
            c.add_web_seeds(tid, mirrors.clone()).await.map_err(err)?;
        }
        Ok((trackers.len(), mirrors.len()))
    }

    /// A torrent already in the list that a magnet link names (same info-hash, whatever
    /// its name or trackers).
    pub(super) fn same_torrent(&self, url: &str) -> Option<super::DownloadInfo> {
        let hashes = magnet_hashes(url);
        if hashes.is_empty() {
            return None;
        }
        let entries = self.entries.lock();
        entries
            .values()
            .filter(|e| !e.removed && e.rec.info.kind == "torrent")
            .find(|e| {
                torrent_id(&e.rec).is_some_and(|t| hashes.contains(&t.0.to_ascii_lowercase()))
                    || magnet_hashes(&e.rec.info.url).iter().any(|h| hashes.contains(h))
            })
            .map(|e| e.rec.info.clone())
    }

    /// The same torrent added again (like qBittorrent): no second row; the new link's
    /// trackers and web seeds join the one in the list (the engine skips those it has, and
    /// all of them for a private torrent).
    pub(super) fn merge_torrent_link(&self, existing: &super::DownloadInfo, url: &str) {
        let id = existing.id;
        let sources = magnet_sources(url);
        let (trackers, mirrors) = split_sources(&sources);
        let tid = self.entries.lock().get(&id).and_then(|e| torrent_id(&e.rec));
        let client = self.torrents.current();
        let msg = match (&tid, &client) {
            (Some(tid), Some(c)) if !trackers.is_empty() || !mirrors.is_empty() => {
                let (c, tid) = (c.clone(), tid.clone());
                tokio::spawn(async move {
                    // A private torrent's trackers are the tracker's to choose (BEP 27).
                    if c.status(Some(tid.clone()), false).await.ok().and_then(|v| v.into_iter().next()).is_none_or(|s| s.private) {
                        return;
                    }
                    if !trackers.is_empty()
                        && let Err(e) = c.add_trackers(tid.clone(), trackers).await
                    {
                        tracing::warn!(error = %e, "trackers of the link added again not merged");
                    }
                    if !mirrors.is_empty()
                        && let Err(e) = c.add_web_seeds(tid, mirrors).await
                    {
                        tracing::warn!(error = %e, "web seeds of the link added again not merged");
                    }
                });
                "Added again: its trackers that weren't here yet were added"
            }
            _ if trackers.is_empty() && mirrors.is_empty() => "Added again: already in the list",
            _ => "Added again: already in the list. To merge the new link's trackers, add it again once this torrent has started",
        };
        self.activity(id, msg.into(), false);
    }

    /// "Watch while downloading" for a torrent: download in order (first and last pieces
    /// first, where many videos keep their index) and say which file plays. Returns the
    /// file's name.
    pub async fn watch_torrent(&self, id: super::DownloadId) -> Result<String> {
        let tid = self.torrent_of(id)?;
        let c = self.torrents.current().ok_or_else(|| ManagerError::Other("start the torrent first".into()))?;
        c.set_streaming(tid.clone(), true, true).await.map_err(|e| ManagerError::Other(e.to_string()))?;
        if let Some(e) = self.entries.lock().get_mut(&id) {
            e.sequential = true;
        }
        let (_, path, _) = self.torrent_play_file(&c, &tid).await?;
        Ok(path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default())
    }

    /// The file a torrent plays: its largest video or audio file (else its largest file),
    /// as (index, full path, size).
    async fn torrent_play_file(&self, c: &SidecarClient, tid: &TorrentId) -> Result<(u32, PathBuf, u64)> {
        let st = c
            .status(Some(tid.clone()), true)
            .await
            .map_err(|e| ManagerError::Other(e.to_string()))?
            .into_iter()
            .next()
            .ok_or_else(|| ManagerError::Other("the engine doesn't know this torrent".into()))?;
        if !st.has_metadata {
            return Err(ManagerError::Other("not started yet: waiting for the torrent's file list".into()));
        }
        let (i, f) = pick_play_file(&st.files).ok_or_else(|| ManagerError::Other("this torrent has no files".into()))?;
        Ok((i as u32, PathBuf::from(&st.save_path).join(&f.path), f.size))
    }

    /// What of a torrent's play file is on disk (for the preview server).
    pub async fn torrent_preview_source(&self, id: super::DownloadId) -> Result<super::PreviewSource> {
        let tid = self.torrent_of(id)?;
        let c = self.torrents.current().ok_or_else(|| ManagerError::Other("the download isn't running".into()))?;
        let (i, path, size) = self.torrent_play_file(&c, &tid).await?;
        let readable = c.readable_ranges(tid, i).await.map_err(|e| ManagerError::Other(e.to_string()))?;
        let complete = readable.first().is_some_and(|&(a, b)| a == 0 && b >= size);
        let name = path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
        Ok(super::PreviewSource { path, name, total: Some(size), readable, complete })
    }

    /// One torrent's seeding: "settings" (follow Settings › Torrents), "always" (keep seeding,
    /// no ratio or time limit; still not on a metered connection) or "never".
    pub async fn set_torrent_seeding(&self, id: super::DownloadId, mode: &str) -> Result<()> {
        let rules = seeding_mode_rules(mode).ok_or_else(|| ManagerError::Other(format!("unknown seeding choice {mode:?}")))?;
        let tid = self.torrent_of(id)?;
        let c = self.torrents.current().ok_or_else(|| ManagerError::Other("the torrent engine isn't running".into()))?;
        c.set_seeding(tid, rules).await.map_err(|e| ManagerError::Other(e.to_string()))
    }

    /// Stop the torrent engine (it saves resume data first).
    pub(super) async fn shutdown_torrents(&self) {
        if let Some(c) = self.torrents.current() {
            let _ = tokio::time::timeout(Duration::from_secs(10), c.shutdown()).await;
        }
    }

    /// Remove a list row's torrent from the engine (with its files if asked).
    pub(super) fn forget_torrent(&self, rec: &Record, delete_files: bool) {
        if let Some(tid) = torrent_id(rec) {
            self.forget_torrent_id(tid, delete_files);
        }
    }

    /// [`Manager::forget_torrent`] for a row that isn't in the list (History): unless a row
    /// in the list is the same torrent, added again.
    pub(super) fn forget_unlisted_torrent(&self, rec: &Record, delete_files: bool) {
        if rec.info.kind == "torrent"
            && let Some(tid) = torrent_id(rec)
        {
            self.forget_unlisted_id(tid, delete_files);
        }
    }

    pub(super) fn forget_unlisted_id(&self, tid: TorrentId, delete_files: bool) {
        if !self.torrent_listed(&tid) {
            self.forget_torrent_id(tid, delete_files);
        }
    }

    /// Whether a row in the list has this torrent.
    fn torrent_listed(&self, tid: &TorrentId) -> bool {
        self.entries.lock().values().any(|e| !e.removed && torrent_id(&e.rec).is_some_and(|t| t == *tid))
    }

    /// Remove a torrent from the running engine, or, when it isn't running, note it so it
    /// is removed the next time the engine starts (it would otherwise go on seeding a
    /// torrent no row stands for).
    fn forget_torrent_id(&self, tid: TorrentId, delete_files: bool) {
        if let Some(c) = self.torrents.current() {
            tokio::spawn(async move {
                if let Err(e) = c.remove(tid, delete_files).await {
                    tracing::debug!(error = %e, "torrent not removed from the engine");
                }
            });
            return;
        }
        let mut list: Vec<(String, bool)> = self.store.load_value(PENDING_REMOVALS).unwrap_or_default();
        match list.iter_mut().find(|(t, _)| *t == tid.0) {
            Some((_, d)) => *d |= delete_files,
            None => list.push((tid.0, delete_files)),
        }
        if let Err(e) = self.store.save_value(PENDING_REMOVALS, &list) {
            tracing::warn!(error = %e, "could not note a torrent to remove");
        }
    }

    /// Removals noted while the engine wasn't running (see [`Manager::forget_torrent_id`]).
    async fn apply_pending_removals(&self, c: &SidecarClient) {
        let list: Vec<(String, bool)> = self.store.load_value(PENDING_REMOVALS).unwrap_or_default();
        if list.is_empty() {
            return;
        }
        for (t, delete_files) in &list {
            let tid = TorrentId(t.clone());
            // Added again since: it stays.
            if self.torrent_listed(&tid) {
                continue;
            }
            if let Err(e) = c.remove(tid, *delete_files).await {
                tracing::debug!(error = %e, "torrent not removed from the engine");
            }
        }
        // Keep any noted meanwhile.
        let mut now: Vec<(String, bool)> = self.store.load_value(PENDING_REMOVALS).unwrap_or_default();
        now.retain(|x| !list.contains(x));
        if let Err(e) = self.store.save_value(PENDING_REMOVALS, &now) {
            tracing::warn!(error = %e, "could not save the torrents left to remove");
        }
    }

    /// Run a torrent row: add or resume it in the engine and mirror its progress until it
    /// finishes, fails or the user pauses it.
    pub(super) fn spawn_torrent(
        self: &Arc<Self>,
        rec: &Record,
        sequential: bool,
        tx: watch::Sender<Progress>,
        cancel: CancellationToken,
    ) -> tokio::task::JoinHandle<()> {
        let me = self.clone();
        let (id, rec) = (rec.info.id, rec.clone());
        tokio::spawn(async move {
            let r = me.run_torrent(&rec, sequential, &tx, &cancel).await;
            me.finish(id, r);
        })
    }

    async fn run_torrent(self: &Arc<Self>, rec: &Record, sequential: bool, tx: &watch::Sender<Progress>, cancel: &CancellationToken) -> Done {
        let mut p = Progress::new(&rec.info.url);
        p.phase = Phase::Probing;
        tx.send_replace(p.clone());
        // The torrent's id once the engine has it (kept across engine restarts).
        let mut known = torrent_id(rec);
        // Each pass runs on one engine; when that engine stops by itself the row goes on
        // with a new one (started with back-off by `torrent_engine`).
        loop {
            let engine = tokio::select! {
                e = self.torrent_engine() => match e {
                    Ok(e) => e,
                    Err(e) => return Done::Failed(e.to_string()),
                },
                _ = cancel.cancelled() => return Done::Paused { state: None },
            };
            match self.run_on_engine(&engine, rec, &mut known, sequential, tx, &mut p, cancel).await {
                Ok(done) => return done,
                Err(e) => {
                    tracing::warn!(id = rec.info.id, error = %e, "the torrent engine stopped; starting it again");
                    self.torrents.engine_died(&engine.client);
                    self.activity(rec.info.id, "The torrent engine stopped; continuing with a new one".into(), true);
                    p.speed = 0.0;
                    p.connections = 0;
                    tx.send_replace(p.clone());
                }
            }
        }
    }

    /// Add or resume the torrent in `engine` and mirror its progress until it finishes,
    /// fails or is paused. `Err` = the engine stopped by itself (the caller starts another).
    #[allow(clippy::too_many_arguments)]
    async fn run_on_engine(
        self: &Arc<Self>,
        engine: &Engine,
        rec: &Record,
        known: &mut Option<TorrentId>,
        sequential: bool,
        tx: &watch::Sender<Progress>,
        p: &mut Progress,
        cancel: &CancellationToken,
    ) -> std::result::Result<Done, sdm_torrent::TorrentError> {
        let client = &engine.client;
        // Resume the torrent the engine already has, else add it.
        let resumed = match known.clone() {
            Some(t) => match client.resume(t.clone()).await {
                Ok(()) => Some(t),
                Err(e) if is_gone(&e) => return Err(e),
                Err(_) => None,
            },
            None => None,
        };
        let tid = match resumed {
            Some(t) => t,
            None => {
                let source = tokio::select! {
                    s = self.torrent_source(rec) => match s {
                        Ok(s) => s,
                        Err(e) => return Ok(Done::Failed(e)),
                    },
                    _ = cancel.cancelled() => return Ok(Done::Paused { state: None }),
                };
                let add = AddTorrent {
                    source,
                    save_path: PathBuf::from(&rec.info.dest_dir),
                    sequential,
                    first_last_pieces_first: sequential,
                    boost: self.settings().torrent_boost,
                    ..AddTorrent::default()
                };
                match client.add(add).await {
                    Ok(a) => a.id,
                    Err(e) if is_gone(&e) => return Err(e),
                    // A .torrent file for a torrent already here: the engine merged its
                    // trackers into that one; say which it is.
                    Err(e) if e.duplicate_of().is_some() => {
                        let (other, added) = e.duplicate_of().unwrap_or_default();
                        let name = other.and_then(|t| {
                            self.entries
                                .lock()
                                .values()
                                .find(|o| !o.removed && o.rec.info.id != rec.info.id && torrent_id(&o.rec).is_some_and(|x| x == t))
                                .map(|o| o.rec.info.display_name())
                        });
                        let what = name.map_or_else(|| "this torrent is already in your list".to_string(), |n| format!("“{n}” is already in your list"));
                        return Ok(Done::Failed(match added {
                            0 => format!("{what}; remove this row"),
                            1 => format!("{what}: 1 new tracker was added to it; remove this row"),
                            n => format!("{what}: {n} new trackers were added to it; remove this row"),
                        }));
                    }
                    Err(e) => return Ok(Done::Failed(format!("the torrent couldn't be added: {e}"))),
                }
            }
        };
        *known = Some(tid.clone());
        p.state_path = Some(PathBuf::from(format!("{PREFIX}{tid}")));
        p.resumable = true;
        // Progress comes from the engine's status events; the engine is asked directly at
        // first, every STATUS_POLL, and when it reports a change for this torrent.
        let (mut events, nudge) = engine.hub.watch(&tid);
        let _registered = HubGuard(engine.hub.clone(), tid.clone());
        // Speed Boost: SDM's own HTTP engine fetches pieces from the torrent's HTTP mirrors
        // alongside the swarm (stops when this run ends).
        // Not while a global (or alternative) speed limit is in force: the swarm is limited
        // inside libtorrent and the fetcher by SDM's limiter, so together they'd reach twice
        // the limit. libtorrent's own single web-seed connection, which it limits, remains.
        let limited = self.settings().speed_limit().effective > 0;
        let mirrors = (self.settings().torrent_boost && !limited).then(|| self.start_mirror_fetch(client.clone(), tid.clone(), rec.info.id, rec.info.speed_limit, &rec.info.queue));
        let mut mirror_rate = webseed::RateMeter::default();
        // Queued again after a check the user asked for: the check is still to come.
        let mut checking = self.torrents.checks.lock().contains(&rec.info.id);
        let mut ask = true;
        loop {
            let st = if ask {
                match client.status(Some(tid.clone()), false).await {
                    Ok(list) => list.into_iter().next(),
                    Err(e) if is_gone(&e) => return Err(e),
                    Err(e) => return Ok(Done::Failed(format!("the torrent engine stopped: {e}"))),
                }
            } else {
                events.borrow_and_update().clone()
            };
            if let Some(st) = st {
                p.phase = Phase::Downloading;
                if !st.name.is_empty() {
                    p.file_name = Some(st.name.clone());
                    p.file_path = Some(PathBuf::from(&st.save_path).join(&st.name));
                }
                p.total = st.has_metadata.then_some(st.total_wanted);
                p.downloaded = st.total_wanted_done;
                // libtorrent's rate leaves out the pieces from SDM's mirror fetcher.
                let (http, conns) = mirrors.as_ref().map_or((0.0, 0), |f| {
                    (mirror_rate.update(f.stats.bytes.load(std::sync::atomic::Ordering::Relaxed)), f.stats.active.load(std::sync::atomic::Ordering::Relaxed))
                });
                p.speed = st.download_rate as f64 + http;
                p.connections = st.peers as usize + conns;
                p.eta_secs = (p.speed >= 1.0 && st.has_metadata).then(|| st.total_wanted.saturating_sub(st.total_wanted_done) as f64 / p.speed);
                tx.send_replace(p.clone());
                // A check the user asked for (Recheck, Locate) has ended: say what it found.
                let complete = st.total_wanted > 0 && st.total_wanted_done >= st.total_wanted;
                if matches!(st.state, TorrentState::CheckingFiles | TorrentState::CheckingResume) {
                    checking = true;
                } else if checking && st.has_metadata && st.state != TorrentState::Unknown && (st.state != TorrentState::Paused || complete) {
                    checking = false;
                    if self.torrents.checks.lock().remove(&rec.info.id) {
                        self.activity(rec.info.id, check_summary(st.total_wanted_done, st.total_wanted), false);
                    }
                }
                match st.state {
                    TorrentState::Finished | TorrentState::Seeding if st.has_metadata => {
                        // The engine goes on seeding by its rules; the row is done.
                        let path = PathBuf::from(&st.save_path).join(&st.name);
                        return Ok(Done::Completed { path, size: st.total_wanted });
                    }
                    // Paused with every wanted piece: it finished and its seeding rules
                    // ("Don't seed") stopped it before this loop saw it finish (a user's
                    // pause ends this loop before it reaches the engine).
                    TorrentState::Paused if st.has_metadata && st.total_wanted > 0 && st.total_wanted_done >= st.total_wanted => {
                        let path = PathBuf::from(&st.save_path).join(&st.name);
                        return Ok(Done::Completed { path, size: st.total_wanted });
                    }
                    TorrentState::Error => return Ok(Done::Failed(st.error.unwrap_or_else(|| "the torrent stopped with an error".into()))),
                    _ => {}
                }
            }
            ask = tokio::select! {
                _ = cancel.cancelled() => {
                    let _ = client.pause(tid).await;
                    return Ok(Done::Paused { state: None });
                }
                r = events.changed() => r.is_err(),
                _ = nudge.notified() => true,
                _ = tokio::time::sleep(STATUS_POLL) => true,
            };
        }
    }

    /// A magnet link as it is, or the `.torrent` file fetched with the row's headers.
    async fn torrent_source(&self, rec: &Record) -> std::result::Result<TorrentSource, String> {
        let url = rec.info.url.trim();
        if url.to_ascii_lowercase().starts_with("magnet:") {
            return Ok(TorrentSource::Magnet(url.to_string()));
        }
        if let Some(path) = local_torrent(url) {
            if std::fs::metadata(&path).is_ok_and(|m| m.len() > 16 << 20) {
                return Err(format!("{} isn't a .torrent file", path.display()));
            }
            let bytes = std::fs::read(&path).map_err(|e| format!("couldn't read {}: {e}", path.display()))?;
            if bytes.len() > 16 << 20 || !bytes.starts_with(b"d") {
                return Err(format!("{} isn't a .torrent file", path.display()));
            }
            return Ok(TorrentSource::File(bytes));
        }
        const MAX: usize = 16 << 20;
        let not_torrent = || "that link didn't return a .torrent file".to_string();
        let client = self.client_for_url(url);
        let mut resp = client
            .get(url)
            .headers(sdm_engine::http::header_map(&rec.headers))
            .send()
            .await
            .map_err(|e| format!("couldn't fetch the .torrent file: {e}"))?;
        if !resp.status().is_success() {
            return Err(sdm_engine::http::response_error(resp.status(), resp.headers()).to_string());
        }
        if resp.content_length().is_some_and(|n| n > MAX as u64) {
            return Err(not_torrent());
        }
        // Read at most 16 MB, whatever the server says (or doesn't) about the size.
        let mut bytes = Vec::new();
        while let Some(chunk) = resp.chunk().await.map_err(|e| format!("couldn't fetch the .torrent file: {e}"))? {
            if bytes.len() + chunk.len() > MAX {
                return Err(not_torrent());
            }
            bytes.extend_from_slice(&chunk);
        }
        if !bytes.starts_with(b"d") {
            return Err(not_torrent());
        }
        Ok(TorrentSource::File(bytes))
    }
}

/// What a check of a torrent's files found, for its log.
fn check_summary(good: u64, wanted: u64) -> String {
    use super::live::size_text;
    let missing = wanted.saturating_sub(good);
    if missing == 0 {
        return format!("Check finished: all {} matches the torrent; nothing to download", size_text(wanted));
    }
    let mut s = format!(
        "Check finished: {} of {} matches the torrent and is kept; the other {} is downloaded into the same files (no second copy)",
        size_text(good),
        size_text(wanted),
        size_text(missing)
    );
    if good.saturating_mul(10) < wanted {
        s.push_str(". Most of what is in the folder isn't this torrent's data: files from a copy or move that didn't finish (full size but empty), or from another version of the torrent");
    }
    s
}

/// A torrent's file to play: the largest video or audio file, else the largest file.
pub(crate) fn pick_play_file(files: &[sdm_torrent::FileStatus]) -> Option<(usize, &sdm_torrent::FileStatus)> {
    const MEDIA: [&str; 14] = ["mp4", "m4v", "mkv", "webm", "avi", "mov", "ts", "wmv", "mp3", "m4a", "flac", "ogg", "opus", "wav"];
    let is_media = |p: &str| p.rsplit_once('.').is_some_and(|(_, e)| MEDIA.contains(&e.to_ascii_lowercase().as_str()));
    let largest = |media: bool| files.iter().enumerate().filter(|(_, f)| !media || is_media(&f.path)).max_by_key(|(_, f)| f.size);
    largest(true).or_else(|| largest(false))
}

/// Whether a tracker's name resolves (within 4 s) to at least one public address.
async fn tracker_resolves_publicly(url: &str) -> bool {
    let Some((host, port)) = url::Url::parse(url).ok().and_then(|u| Some((u.host_str()?.trim_matches(['[', ']']).to_string(), u.port_or_known_default()?))) else {
        return false;
    };
    match tokio::time::timeout(Duration::from_secs(4), tokio::net::lookup_host((host.as_str(), port))).await {
        Ok(Ok(addrs)) => addrs.map(|a| a.ip()).any(is_public_ip),
        _ => false,
    }
}

/// Not loopback, unspecified, private, link-local, CGNAT or multicast.
pub(crate) fn is_public_ip(ip: std::net::IpAddr) -> bool {
    match ip {
        std::net::IpAddr::V4(a) => {
            let o = a.octets();
            !(a.is_loopback() || a.is_unspecified() || a.is_private() || a.is_link_local() || a.is_multicast() || a.is_broadcast() || (o[0] == 100 && (o[1] & 0xc0) == 64) || o[0] == 0)
        }
        std::net::IpAddr::V6(a) => {
            let s = a.segments();
            !(a.is_loopback() || a.is_unspecified() || a.is_multicast() || (s[0] & 0xfe00) == 0xfc00 || (s[0] & 0xffc0) == 0xfe80)
        }
    }
}

/// Trackers that won't work again by themselves (see `TrackerProblem::is_permanent`),
/// after at least two failures so one bad moment isn't enough.
pub(crate) fn dead_trackers(trackers: &[sdm_torrent::TrackerStatus]) -> Vec<String> {
    trackers.iter().filter(|t| !t.working && t.fails >= 2 && t.problem.is_permanent()).map(|t| t.url.clone()).collect()
}

/// Links pasted for a torrent, as (trackers, HTTP mirrors). Anything else is ignored.
pub(crate) fn split_sources(links: &[String]) -> (Vec<String>, Vec<String>) {
    let (mut trackers, mut mirrors) = (Vec::new(), Vec::new());
    for l in links.iter().flat_map(|l| l.split(|c: char| c.is_whitespace() || c == ',')).map(str::trim).filter(|l| !l.is_empty()) {
        let low = l.to_ascii_lowercase();
        let path = low.split(['?', '#']).next().unwrap_or("");
        if low.starts_with("udp://") || ((low.starts_with("http://") || low.starts_with("https://")) && (path.ends_with("/announce") || path.ends_with("/announce.php"))) {
            trackers.push(l.to_string());
        } else if low.starts_with("http://") || low.starts_with("https://") {
            mirrors.push(l.to_string());
        }
    }
    (trackers, mirrors)
}

/// A per-torrent seeding choice as engine rules: `Some(None)` follows the settings.
pub(crate) fn seeding_mode_rules(mode: &str) -> Option<Option<sdm_torrent::SeedingRules>> {
    use sdm_torrent::SeedingRules;
    match mode {
        "settings" => Some(None),
        "always" => Some(Some(SeedingRules { ratio_limit: None, time_limit_secs: None, stop_on_metered: true, disabled: false })),
        "never" => Some(Some(SeedingRules { disabled: true, ..SeedingRules::default() })),
        _ => None,
    }
}

/// The choice an engine's per-torrent rules stand for ("settings", "always", "never").
pub(crate) fn seeding_mode(rules: Option<&sdm_torrent::SeedingRules>) -> &'static str {
    match rules {
        None => "settings",
        Some(r) if r.disabled => "never",
        Some(_) => "always",
    }
}

/// SDM's torrent settings as the engine's (the bound adapter and kill switch are added by
/// the caller). `local`: tests, offline and on loopback only.
pub(crate) fn session_settings(s: &sdm_proto::Settings, local: bool) -> SessionSettings {
    use sdm_torrent::{EncryptionMode, SeedingRules};
    let base = if local { SessionSettings::local_only() } else { SessionSettings::default() };
    let positive = |v: f64| (v.is_finite() && v > 0.0).then_some(v);
    SessionSettings {
        download_limit: s.speed_limit().effective,
        upload_limit: s.torrent_upload_limit,
        upload_auto_cap: s.torrent_upload_auto && !local,
        listen_port: s.torrent_port,
        upnp: s.torrent_upnp && !local,
        natpmp: s.torrent_natpmp && !local,
        dht: s.torrent_dht && !local,
        pex: s.torrent_pex,
        lsd: s.torrent_lsd && !local,
        encryption: match s.torrent_encryption.as_str() {
            "require" => EncryptionMode::Require,
            "off" => EncryptionMode::Disabled,
            _ => EncryptionMode::Prefer,
        },
        utp: s.torrent_utp,
        max_connections: (s.torrent_max_connections > 0).then_some(s.torrent_max_connections),
        seeding: SeedingRules {
            ratio_limit: positive(s.torrent_seed_ratio),
            time_limit_secs: (s.torrent_seed_minutes > 0).then_some(u64::from(s.torrent_seed_minutes) * 60),
            disabled: !s.torrent_seed,
            ..SeedingRules::default()
        },
        anonymous: s.torrent_anonymous,
        ip_filter_file: s.torrent_ip_filter.as_deref().map(str::trim).filter(|p| !p.is_empty()).map(PathBuf::from),
        // The user's own first, then SDM's list (not in offline tests).
        extra_trackers: {
            let mut list = s.torrent_extra_trackers.join("\n");
            if !local {
                list.push('\n');
                list.push_str(&sdm_torrent::boost::BUILTIN_TRACKERS.join("\n"));
            }
            sdm_torrent::boost::parse_tracker_list(&list)
        },
        ..base
    }
}

#[cfg(test)]
mod tests {
    use sdm_proto::Settings;
    use sdm_torrent::{EncryptionMode, SessionSettings};

    #[test]
    fn check_summary_says_what_is_kept_and_what_comes() {
        const GB: u64 = 1 << 30;
        let all = super::check_summary(4 * GB, 4 * GB);
        assert!(all.contains("all 4.0 GB matches") && all.contains("nothing to download"), "{all}");
        let some = super::check_summary(3 * GB, 4 * GB);
        assert!(some.contains("3.0 GB of 4.0 GB") && some.contains("same files") && !some.contains("isn't this torrent's data"), "{some}");
        // Hardly anything matched: say why that usually is.
        let empty = super::check_summary(GB / 2, 147 * GB);
        assert!(empty.contains("isn't this torrent's data") && empty.contains("didn't finish"), "{empty}");
    }

    #[test]
    fn default_settings_match_the_engine_defaults() {
        let t = super::session_settings(&Settings::default(), false);
        let d = SessionSettings::default();
        assert_eq!((t.upnp, t.natpmp, t.dht, t.pex, t.lsd, t.utp, t.tcp), (d.upnp, d.natpmp, d.dht, d.pex, d.lsd, d.utp, d.tcp));
        assert_eq!((t.listen_port, t.encryption, t.max_connections, t.anonymous), (0, EncryptionMode::Prefer, None, false));
        assert_eq!(t.seeding, d.seeding);
        assert!(t.upload_auto_cap && t.ip_filter_file.is_none());
        assert_eq!(t.extra_trackers.len(), sdm_torrent::boost::BUILTIN_TRACKERS.len(), "SDM's own list");
        assert!(super::session_settings(&Settings::default(), true).extra_trackers.is_empty(), "none offline");
    }

    #[test]
    fn every_torrent_setting_reaches_the_engine() {
        let s = Settings {
            global_speed_limit: 500 * 1024,
            torrent_port: 51413,
            torrent_upnp: false,
            torrent_natpmp: false,
            torrent_dht: false,
            torrent_pex: false,
            torrent_lsd: false,
            torrent_encryption: "require".into(),
            torrent_utp: false,
            torrent_max_connections: 300,
            torrent_upload_limit: 64 * 1024,
            torrent_upload_auto: false,
            torrent_seed: true,
            torrent_seed_ratio: 2.5,
            torrent_seed_minutes: 0,
            torrent_ip_filter: Some("  C:\\lists\\level1.p2p ".into()),
            torrent_anonymous: true,
            torrent_extra_trackers: vec!["udp://t.example:1337/announce".into(), "# comment".into(), "".into(), "not a tracker".into()],
            ..Settings::default()
        };
        let t = super::session_settings(&s, true);
        assert_eq!((t.download_limit, t.upload_limit, t.upload_auto_cap), (500 * 1024, 64 * 1024, false));
        assert_eq!(t.listen_port, 51413);
        assert!(!t.upnp && !t.natpmp && !t.dht && !t.pex && !t.lsd && !t.utp && t.tcp);
        assert_eq!(t.encryption, EncryptionMode::Require);
        assert_eq!(t.max_connections, Some(300));
        assert_eq!((t.seeding.ratio_limit, t.seeding.time_limit_secs, t.seeding.disabled), (Some(2.5), None, false));
        assert_eq!(t.ip_filter_file.as_deref(), Some(std::path::Path::new("C:\\lists\\level1.p2p")));
        assert!(t.anonymous);
        assert_eq!(t.extra_trackers, vec!["udp://t.example:1337/announce".to_string()]);

        let off = super::session_settings(&Settings { torrent_seed: false, torrent_encryption: "off".into(), torrent_seed_ratio: f64::NAN, ..Settings::default() }, false);
        assert!(off.seeding.disabled);
        assert_eq!(off.seeding.ratio_limit, None);
        assert_eq!(off.encryption, EncryptionMode::Disabled);
    }

    #[test]
    fn tests_stay_offline_whatever_the_settings() {
        let t = super::session_settings(&Settings::default(), true);
        assert!(!t.upnp && !t.natpmp && !t.dht && !t.lsd);
        assert!(t.bind_ip.is_some_and(|ip| ip.is_loopback()));
    }

    #[test]
    fn pasted_sources_are_told_apart() {
        let (t, m) = super::split_sources(&[
            "udp://tracker.example:1337/announce https://t.example/announce?passkey=1,".into(),
            "https://mirror.example/debian.iso\nmagnet:?xt=urn:btih:x ftp://x/y".into(),
        ]);
        assert_eq!(t, ["udp://tracker.example:1337/announce", "https://t.example/announce?passkey=1"]);
        assert_eq!(m, ["https://mirror.example/debian.iso"]);
    }

    #[test]
    fn the_play_file_is_the_largest_video() {
        let f = |path: &str, size: u64| sdm_torrent::FileStatus { path: path.into(), size, ..Default::default() };
        let files = [f("x/sample.mkv", 10), f("x/movie.MKV", 900), f("x/extras.zip", 5000), f("x/readme.txt", 1)];
        assert_eq!(super::pick_play_file(&files).map(|(i, _)| i), Some(1));
        assert_eq!(super::pick_play_file(&files[2..]).map(|(i, _)| i), Some(0), "no media: the largest file");
        assert!(super::pick_play_file(&[]).is_none());
    }

    #[test]
    fn seeding_choices() {
        for mode in ["settings", "always", "never"] {
            let r = super::seeding_mode_rules(mode).unwrap();
            assert_eq!(super::seeding_mode(r.as_ref()), mode);
        }
        assert!(super::seeding_mode_rules("sometimes").is_none());
        let always = super::seeding_mode_rules("always").unwrap().unwrap();
        assert!(always.ratio_limit.is_none() && always.time_limit_secs.is_none() && !always.disabled);
    }

    #[test]
    #[cfg(windows)]
    fn local_torrent_files() {
        assert!(super::is_torrent_link("file:///C:/Users/me/Downloads/ubuntu.iso.torrent"));
        assert_eq!(super::local_torrent("file:///C:/My%20Files/a.torrent"), Some(std::path::PathBuf::from(r"C:\My Files\a.torrent")));
        assert_eq!(super::local_torrent("file:///C:/a.iso"), None);
        assert_eq!(super::local_torrent("https://h/a.torrent"), None);
    }

    #[test]
    fn magnet_hashes_hex_base32_and_v2() {
        let bytes: Vec<u8> = (0..20u8).map(|i| i.wrapping_mul(37).wrapping_add(11)).collect();
        let hex: String = bytes.iter().map(|b| format!("{b:02x}")).collect();
        // RFC 4648 base32 of the same 20 bytes (160 bits = 32 characters, no padding).
        let mut b32 = String::new();
        let (mut acc, mut bits) = (0u32, 0);
        for b in &bytes {
            acc = (acc << 8) | *b as u32;
            bits += 8;
            while bits >= 5 {
                bits -= 5;
                b32.push(b"ABCDEFGHIJKLMNOPQRSTUVWXYZ234567"[((acc >> bits) & 31) as usize] as char);
            }
        }
        let n = super::magnet_hashes;
        assert_eq!(n(&format!("magnet:?xt=urn:btih:{}", hex.to_uppercase())), vec![hex.clone()]);
        assert_eq!(n(&format!("magnet:?xt=urn:btih:{b32}&dn=x")), vec![hex.clone()]);
        let v2 = "1220".to_string() + &"ab".repeat(32);
        assert_eq!(n(&format!("magnet:?xt=urn:btmh:{v2}")), vec!["ab".repeat(20)]);
        assert!(n("https://example.com/a.torrent").is_empty());
        assert!(n("magnet:?xt=urn:btih:xyz").is_empty());
        assert_eq!(
            super::magnet_sources("magnet:?xt=urn:btih:00&tr=udp%3A%2F%2Ft.example%3A80%2Fannounce&ws=https%3A%2F%2Fm.example%2Fa"),
            vec!["udp://t.example:80/announce".to_string(), "https://m.example/a".to_string()]
        );
    }

    #[test]
    fn public_addresses() {
        for ip in ["93.158.213.92", "2001:4860::8888"] {
            assert!(super::is_public_ip(ip.parse().unwrap()), "{ip}");
        }
        for ip in ["127.0.0.1", "0.0.0.0", "10.1.2.3", "192.168.1.1", "172.16.0.1", "100.64.0.1", "169.254.1.1", "::1", "fd00::1", "fe80::1", "::"] {
            assert!(!super::is_public_ip(ip.parse().unwrap()), "{ip}");
        }
    }

    #[test]
    fn only_trackers_that_wont_heal_are_dead() {
        use sdm_torrent::{TrackerProblem as P, TrackerStatus};
        let t = |url: &str, working: bool, fails: u32, problem: P| TrackerStatus { url: url.into(), working, fails, problem, ..Default::default() };
        let list = [
            t("udp://ok", true, 0, P::None),
            t("udp://gone", false, 11, P::Gone),
            t("udp://parked", false, 3, P::Parked),
            t("http://refused", false, 5, P::Refused),
            t("https://page", false, 4, P::NotTracker),
            t("udp://slow", false, 11, P::NoAnswer),
            t("udp://once", false, 1, P::Gone),
            t("udp://other", false, 9, P::Other),
        ];
        assert_eq!(super::dead_trackers(&list), ["udp://gone", "udp://parked", "http://refused", "https://page"]);
    }

    #[test]
    fn torrent_links() {
        assert!(super::is_torrent_link("magnet:?xt=urn:btih:abc"));
        assert!(super::is_torrent_link("https://h/ubuntu.iso.torrent?x=1"));
        assert!(!super::is_torrent_link("https://h/ubuntu.iso"));
        assert!(!super::is_torrent_link("ftp://h/x.torrent"));
    }
}
