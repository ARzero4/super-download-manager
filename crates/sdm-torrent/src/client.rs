//! [`SidecarClient`]: runs `sdm-torrent.exe` as a child process and implements
//! [`TorrentBackend`] over the JSON protocol in [`crate::protocol`].

use crate::protocol::*;
use crate::types::*;
use crate::{BoxFuture, Result, TorrentBackend, TorrentError};
use serde::de::DeserializeOwned;
use std::collections::HashMap;
use std::net::SocketAddr;
use std::path::PathBuf;
use std::process::Stdio;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::process::{Child, ChildStdin, Command};
use tokio::sync::{broadcast, oneshot};

type Pending = Arc<Mutex<HashMap<u64, oneshot::Sender<Result<serde_json::Value>>>>>;

/// How long the events from start-up are kept for a first subscriber. A receiver nobody
/// reads holds every event sent (up to the channel's capacity), so it can't stay forever.
const FIRST_RX_GRACE: Duration = Duration::from_secs(30);
/// How long a request may take before the caller gets [`TorrentError::Timeout`], so a
/// hung engine can't hang its callers. Creating a torrent (hashing a folder can take
/// minutes) and shutting down (which has its own limit) wait without one; starting (which
/// restores every torrent) and saving resume data for all of them get longer.
const CALL_TIMEOUT: Duration = Duration::from_secs(60);
const LONG_TIMEOUT: Duration = Duration::from_secs(600);

fn timeout_for(req: &Request) -> Option<Duration> {
    match req {
        Request::CreateTorrent(_) | Request::Shutdown => None,
        Request::Start(_) | Request::SaveResume => Some(LONG_TIMEOUT),
        _ => Some(CALL_TIMEOUT),
    }
}

/// How the sidecar is started.
#[derive(Debug, Clone)]
pub struct SidecarConfig {
    /// Path to `sdm-torrent.exe`.
    pub exe: PathBuf,
    /// Where resume data and the session state live.
    pub data_dir: PathBuf,
    /// How long `shutdown` waits for the sidecar to save and exit before killing it.
    pub shutdown_timeout: Duration,
}

impl SidecarConfig {
    pub fn new(exe: impl Into<PathBuf>, data_dir: impl Into<PathBuf>) -> Self {
        SidecarConfig {
            exe: exe.into(),
            data_dir: data_dir.into(),
            shutdown_timeout: Duration::from_secs(20),
        }
    }
}

pub struct SidecarClient {
    stdin: tokio::sync::Mutex<Option<ChildStdin>>,
    child: tokio::sync::Mutex<Option<Child>>,
    pending: Pending,
    next_id: AtomicU64,
    events: broadcast::Sender<Event>,
    /// Created before the sidecar starts, so the first subscriber misses nothing; dropped
    /// after [`FIRST_RX_GRACE`] if nobody subscribed.
    first_rx: Arc<Mutex<Option<broadcast::Receiver<Event>>>>,
    pid: Option<u32>,
    shutdown_timeout: Duration,
}

impl SidecarClient {
    /// Start the sidecar, create its session with `settings`, and restore the torrents
    /// saved in `data_dir`.
    pub async fn spawn(
        cfg: &SidecarConfig,
        settings: &SessionSettings,
    ) -> Result<(SidecarClient, StartInfo)> {
        std::fs::create_dir_all(&cfg.data_dir)?;
        let mut cmd = Command::new(&cfg.exe);
        cmd.arg("--data-dir")
            .arg(&cfg.data_dir)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(false);
        #[cfg(windows)]
        {
            const CREATE_NO_WINDOW: u32 = 0x0800_0000;
            cmd.creation_flags(CREATE_NO_WINDOW);
        }
        let mut child = cmd.spawn()?;
        let stdin = child.stdin.take().expect("piped stdin");
        let stdout = child.stdout.take().expect("piped stdout");
        let stderr = child.stderr.take().expect("piped stderr");
        let pid = child.id();
        let pending: Pending = Arc::default();
        let (events, first_rx) = broadcast::channel(4096);

        tokio::spawn(read_messages(stdout, pending.clone(), events.clone()));
        tokio::spawn(async move {
            let mut lines = BufReader::new(stderr).lines();
            while let Ok(Some(l)) = lines.next_line().await {
                tracing::debug!(target: "sdm_torrent::sidecar", "{l}");
            }
        });

        let client = SidecarClient {
            stdin: tokio::sync::Mutex::new(Some(stdin)),
            child: tokio::sync::Mutex::new(Some(child)),
            pending,
            next_id: AtomicU64::new(1),
            events,
            first_rx: Arc::new(Mutex::new(Some(first_rx))),
            pid,
            shutdown_timeout: cfg.shutdown_timeout,
        };
        let unclaimed = Arc::downgrade(&client.first_rx);
        tokio::spawn(async move {
            tokio::time::sleep(FIRST_RX_GRACE).await;
            if let Some(rx) = unclaimed.upgrade() {
                rx.lock().unwrap().take();
            }
        });
        let info: StartInfo = client.call(Request::Start(settings.clone())).await?;
        if info.protocol != PROTOCOL_VERSION {
            return Err(TorrentError::Protocol(format!(
                "sidecar speaks protocol {}, expected {PROTOCOL_VERSION}",
                info.protocol
            )));
        }
        Ok((client, info))
    }

    /// The sidecar's process id.
    pub fn pid(&self) -> Option<u32> {
        self.pid
    }

    /// Kill the sidecar at once, without saving (used when it hangs, and by tests).
    pub async fn kill(&self) -> Result<()> {
        self.stdin.lock().await.take();
        if let Some(mut c) = self.child.lock().await.take() {
            c.kill().await?;
        }
        Ok(())
    }

    /// Send a request and wait for its typed answer.
    pub async fn call<T: DeserializeOwned>(&self, req: Request) -> Result<T> {
        let limit = timeout_for(&req);
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let (tx, rx) = oneshot::channel();
        self.pending.lock().unwrap().insert(id, tx);
        let mut line = serde_json::to_string(&RequestEnvelope { id, request: req })
            .map_err(|e| TorrentError::Protocol(e.to_string()))?;
        line.push('\n');
        {
            let mut guard = self.stdin.lock().await;
            let Some(stdin) = guard.as_mut() else {
                self.pending.lock().unwrap().remove(&id);
                return Err(TorrentError::Gone("stdin closed".into()));
            };
            let sent = async {
                stdin.write_all(line.as_bytes()).await?;
                stdin.flush().await
            }
            .await;
            if let Err(e) = sent {
                self.pending.lock().unwrap().remove(&id);
                return Err(TorrentError::Gone(e.to_string()));
            }
        }
        let answer = match limit {
            Some(limit) => match tokio::time::timeout(limit, rx).await {
                Ok(a) => a,
                Err(_) => {
                    self.pending.lock().unwrap().remove(&id);
                    return Err(TorrentError::Timeout(format!("no answer after {}s", limit.as_secs())));
                }
            },
            None => rx.await,
        };
        let v = answer.map_err(|_| TorrentError::Gone("sidecar exited".into()))??;
        serde_json::from_value(v).map_err(|e| TorrentError::Protocol(e.to_string()))
    }

    async fn call_unit(&self, req: Request) -> Result<()> {
        self.call::<serde_json::Value>(req).await.map(|_| ())
    }

    async fn shutdown_inner(&self) -> Result<()> {
        // Ask politely; closing stdin has the same effect if the request can't be sent.
        let _ =
            tokio::time::timeout(self.shutdown_timeout, self.call_unit(Request::Shutdown)).await;
        self.stdin.lock().await.take();
        let child = self.child.lock().await.take();
        if let Some(mut c) = child {
            match tokio::time::timeout(self.shutdown_timeout, c.wait()).await {
                Ok(r) => {
                    r?;
                }
                Err(_) => {
                    tracing::warn!("sdm-torrent did not exit in time; killing it");
                    c.kill().await?;
                }
            }
        }
        Ok(())
    }
}

async fn read_messages(
    stdout: tokio::process::ChildStdout,
    pending: Pending,
    events: broadcast::Sender<Event>,
) {
    let mut lines = BufReader::new(stdout).lines();
    while let Ok(Some(l)) = lines.next_line().await {
        if l.trim().is_empty() {
            continue;
        }
        match serde_json::from_str::<Message>(&l) {
            Ok(Message::Response(r)) => {
                let tx = pending.lock().unwrap().remove(&r.id);
                if let Some(tx) = tx {
                    let v = match r.error {
                        Some(e) => Err(TorrentError::Engine(e)),
                        None => Ok(r.result.unwrap_or(serde_json::Value::Null)),
                    };
                    let _ = tx.send(v);
                }
            }
            Ok(Message::Event(e)) => {
                let _ = events.send(e);
            }
            Err(e) => tracing::warn!("sdm-torrent sent an unreadable line ({e}): {l}"),
        }
    }
    // The sidecar is gone: fail everything still waiting.
    for (_, tx) in pending.lock().unwrap().drain() {
        let _ = tx.send(Err(TorrentError::Gone("sidecar exited".into())));
    }
}

impl SidecarClient {
    /// Remove trackers from a torrent (not a private one); returns how many went.
    pub async fn remove_trackers(&self, id: TorrentId, urls: Vec<String>) -> Result<u32> {
        self.call(Request::RemoveTrackers { id, urls }).await
    }

    /// The engine's counters (see [`EngineStats`]); for measuring, not for the app.
    pub async fn stats(&self, prefixes: Vec<String>) -> Result<EngineStats> {
        self.call(Request::Stats { prefixes }).await
    }

    /// Change libtorrent settings by name until the engine restarts (for A/B tests).
    pub async fn tune(&self, set: Vec<RawSetting>, reset: Vec<String>) -> Result<Vec<RawSetting>> {
        self.call(Request::Tune { set, reset }).await
    }

    /// A torrent's pieces, files and HTTP mirrors; `None` until its metadata is known.
    pub async fn piece_info(&self, id: TorrentId) -> Result<Option<PieceLayout>> {
        self.call(Request::PieceInfo { id }).await
    }

    /// Pieces to fetch from an HTTP mirror now (at most `max` of each kind).
    pub async fn wanted_pieces(&self, id: TorrentId, max: u32) -> Result<WantedPieces> {
        self.call(Request::WantedPieces { id, max }).await
    }

    /// Hand a whole piece fetched elsewhere (an HTTP mirror) to the engine, which
    /// hash-checks it like one from a peer; answers once it has.
    pub async fn add_piece(&self, id: TorrentId, piece: u32, data: Vec<u8>) -> Result<PieceVerdict> {
        self.call(Request::AddPiece { id, piece, data }).await
    }
}

impl TorrentBackend for SidecarClient {
    fn apply_settings(&self, settings: SessionSettings) -> BoxFuture<'_, Result<()>> {
        Box::pin(self.call_unit(Request::ApplySettings(settings)))
    }
    fn add(&self, torrent: AddTorrent) -> BoxFuture<'_, Result<AddedTorrent>> {
        Box::pin(self.call(Request::AddTorrent(torrent)))
    }
    fn remove(&self, id: TorrentId, delete_files: bool) -> BoxFuture<'_, Result<()>> {
        Box::pin(self.call_unit(Request::Remove { id, delete_files }))
    }
    fn pause(&self, id: TorrentId) -> BoxFuture<'_, Result<()>> {
        Box::pin(self.call_unit(Request::Pause { id }))
    }
    fn resume(&self, id: TorrentId) -> BoxFuture<'_, Result<()>> {
        Box::pin(self.call_unit(Request::Resume { id }))
    }
    fn set_file_priorities(
        &self,
        id: TorrentId,
        priorities: Vec<FilePriority>,
    ) -> BoxFuture<'_, Result<()>> {
        Box::pin(self.call_unit(Request::SetFilePriorities { id, priorities }))
    }
    fn set_streaming(
        &self,
        id: TorrentId,
        sequential: bool,
        first_last_pieces_first: bool,
    ) -> BoxFuture<'_, Result<()>> {
        Box::pin(self.call_unit(Request::SetStreaming {
            id,
            sequential,
            first_last_pieces_first,
        }))
    }
    fn set_seeding(&self, id: TorrentId, seeding: Option<SeedingRules>) -> BoxFuture<'_, Result<()>> {
        Box::pin(self.call_unit(Request::SetSeeding { id, seeding }))
    }
    fn add_trackers(&self, id: TorrentId, urls: Vec<String>) -> BoxFuture<'_, Result<()>> {
        Box::pin(self.call_unit(Request::AddTrackers { id, urls }))
    }
    fn add_web_seeds(&self, id: TorrentId, urls: Vec<String>) -> BoxFuture<'_, Result<()>> {
        Box::pin(self.call_unit(Request::AddWebSeeds { id, urls }))
    }
    fn connect_peer(&self, id: TorrentId, addr: SocketAddr) -> BoxFuture<'_, Result<()>> {
        Box::pin(self.call_unit(Request::ConnectPeer { id, addr }))
    }
    fn force_recheck(&self, id: TorrentId) -> BoxFuture<'_, Result<()>> {
        Box::pin(self.call_unit(Request::ForceRecheck { id }))
    }
    fn set_save_path(&self, id: TorrentId, path: std::path::PathBuf) -> BoxFuture<'_, Result<()>> {
        Box::pin(self.call_unit(Request::SetSavePath { id, path }))
    }
    fn force_reannounce(&self, id: TorrentId) -> BoxFuture<'_, Result<()>> {
        Box::pin(self.call_unit(Request::ForceReannounce { id }))
    }
    fn status(
        &self,
        id: Option<TorrentId>,
        detail: bool,
    ) -> BoxFuture<'_, Result<Vec<TorrentStatus>>> {
        Box::pin(self.call(Request::Status { id, detail }))
    }
    fn peers(&self, id: TorrentId) -> BoxFuture<'_, Result<Vec<PeerInfo>>> {
        Box::pin(self.call(Request::Peers { id }))
    }
    fn readable_ranges(&self, id: TorrentId, file: u32) -> BoxFuture<'_, Result<Vec<(u64, u64)>>> {
        Box::pin(self.call(Request::ReadableRanges { id, file }))
    }
    fn session_status(&self) -> BoxFuture<'_, Result<SessionStatus>> {
        Box::pin(self.call(Request::SessionStatus))
    }
    fn create_torrent(&self, spec: CreateTorrent) -> BoxFuture<'_, Result<CreatedTorrent>> {
        Box::pin(self.call(Request::CreateTorrent(spec)))
    }
    fn save_resume(&self) -> BoxFuture<'_, Result<()>> {
        Box::pin(self.call_unit(Request::SaveResume))
    }
    /// The first call gets every event since the sidecar started; later calls get
    /// events from now on.
    fn subscribe(&self) -> broadcast::Receiver<Event> {
        self.first_rx
            .lock()
            .unwrap()
            .take()
            .unwrap_or_else(|| self.events.subscribe())
    }
    fn shutdown(&self) -> BoxFuture<'_, Result<()>> {
        Box::pin(self.shutdown_inner())
    }
}

/// Default location of the sidecar: next to the current executable.
pub fn default_exe() -> Option<PathBuf> {
    let me = std::env::current_exe().ok()?;
    let p = me.parent()?.join(if cfg!(windows) {
        "sdm-torrent.exe"
    } else {
        "sdm-torrent"
    });
    p.exists().then_some(p)
}
