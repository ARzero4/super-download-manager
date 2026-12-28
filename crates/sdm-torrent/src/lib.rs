//! BitTorrent for SDM.
//!
//! - [`TorrentBackend`]: what SDM needs from a torrent engine. It knows nothing about
//!   libtorrent, so another engine (for example librqbit) could be added later.
//! - [`types`]: plain data (add requests, status snapshots, settings).
//! - [`protocol`]: the newline-delimited JSON spoken with `sdm-torrent.exe`.
//! - [`client::SidecarClient`]: spawns `sdm-torrent.exe` and implements the trait over
//!   that protocol. The sidecar owns the libtorrent session in its own process, so a
//!   crash there can't take the HTTP downloads with it.
//! - [`boost`], [`seeding`], [`ipfilter`]: engine-independent policy (Speed Boost,
//!   seeding rules, IP filter lists).

pub mod boost;
pub mod client;
pub mod export;
pub mod ipfilter;
pub mod protocol;
pub mod seeding;
pub mod types;

pub use client::SidecarClient;
pub use protocol::{ErrorCode, Event, StartInfo, WireError};
pub use types::*;

use std::future::Future;
use std::net::SocketAddr;
use std::pin::Pin;

pub type BoxFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;
pub type Result<T, E = TorrentError> = std::result::Result<T, E>;

#[derive(Debug, thiserror::Error)]
pub enum TorrentError {
    /// The engine refused the request.
    #[error("{}", .0.message)]
    Engine(WireError),
    /// The engine process isn't running (it exited, crashed or was never started).
    #[error("torrent engine not running: {0}")]
    Gone(String),
    #[error("torrent engine I/O: {0}")]
    Io(#[from] std::io::Error),
    #[error("torrent engine protocol: {0}")]
    Protocol(String),
    /// The engine didn't answer a request in time (it may still be busy with it).
    #[error("torrent engine did not answer in time: {0}")]
    Timeout(String),
}

impl TorrentError {
    pub fn code(&self) -> Option<ErrorCode> {
        match self {
            TorrentError::Engine(e) => Some(e.code),
            _ => None,
        }
    }

    /// For an add refused because the torrent is already there: which torrent it is, and
    /// how many of the new link's trackers the engine merged into it (`None` from an
    /// older engine that doesn't say).
    pub fn duplicate_of(&self) -> Option<(Option<TorrentId>, usize)> {
        let TorrentError::Engine(e) = self else { return None };
        if e.code != ErrorCode::Duplicate {
            return None;
        }
        let field = |k: &str| e.message.split_whitespace().find_map(|w| w.strip_prefix(k)).map(str::to_string);
        let id = field("id=").filter(|i| !i.is_empty()).map(TorrentId);
        let added = field("new_trackers=").and_then(|n| n.parse().ok()).unwrap_or(0);
        Some((id, added))
    }
}

/// A torrent engine. All methods are cheap to call from async code; events (state
/// changes, periodic status, errors) arrive through [`TorrentBackend::subscribe`].
pub trait TorrentBackend: Send + Sync {
    fn apply_settings(&self, settings: SessionSettings) -> BoxFuture<'_, Result<()>>;
    fn add(&self, torrent: AddTorrent) -> BoxFuture<'_, Result<AddedTorrent>>;
    /// Remove a torrent; with `delete_files` its downloaded files go too.
    fn remove(&self, id: TorrentId, delete_files: bool) -> BoxFuture<'_, Result<()>>;
    fn pause(&self, id: TorrentId) -> BoxFuture<'_, Result<()>>;
    fn resume(&self, id: TorrentId) -> BoxFuture<'_, Result<()>>;
    fn set_file_priorities(
        &self,
        id: TorrentId,
        priorities: Vec<FilePriority>,
    ) -> BoxFuture<'_, Result<()>>;
    /// Sequential download and first/last-piece priority, for playing while downloading.
    fn set_streaming(
        &self,
        id: TorrentId,
        sequential: bool,
        first_last_pieces_first: bool,
    ) -> BoxFuture<'_, Result<()>>;
    /// This torrent's own seeding rules (`None`: follow the session's).
    fn set_seeding(&self, id: TorrentId, seeding: Option<SeedingRules>) -> BoxFuture<'_, Result<()>>;
    /// Add trackers (the user's own; also to private torrents).
    fn add_trackers(&self, id: TorrentId, urls: Vec<String>) -> BoxFuture<'_, Result<()>>;
    /// Add HTTP mirrors of the content as web seeds.
    fn add_web_seeds(&self, id: TorrentId, urls: Vec<String>) -> BoxFuture<'_, Result<()>>;
    fn connect_peer(&self, id: TorrentId, addr: SocketAddr) -> BoxFuture<'_, Result<()>>;
    fn force_recheck(&self, id: TorrentId) -> BoxFuture<'_, Result<()>>;
    /// The files were moved to `path`: use that folder (moves nothing).
    fn set_save_path(&self, id: TorrentId, path: std::path::PathBuf) -> BoxFuture<'_, Result<()>>;
    fn force_reannounce(&self, id: TorrentId) -> BoxFuture<'_, Result<()>>;
    /// One torrent, or all when `id` is `None`; `detail` adds files, trackers and peers.
    fn status(
        &self,
        id: Option<TorrentId>,
        detail: bool,
    ) -> BoxFuture<'_, Result<Vec<TorrentStatus>>>;
    fn peers(&self, id: TorrentId) -> BoxFuture<'_, Result<Vec<PeerInfo>>>;
    /// Byte ranges of one file that are on disk and checked.
    fn readable_ranges(&self, id: TorrentId, file: u32) -> BoxFuture<'_, Result<Vec<(u64, u64)>>>;
    fn session_status(&self) -> BoxFuture<'_, Result<SessionStatus>>;
    fn create_torrent(&self, spec: CreateTorrent) -> BoxFuture<'_, Result<CreatedTorrent>>;
    /// Write resume data for every torrent that changed.
    fn save_resume(&self) -> BoxFuture<'_, Result<()>>;
    fn subscribe(&self) -> tokio::sync::broadcast::Receiver<Event>;
    /// Save everything and stop the engine.
    fn shutdown(&self) -> BoxFuture<'_, Result<()>>;
}

/// Base64 for byte fields on the wire.
pub(crate) mod b64 {
    use base64::Engine as _;
    use serde::{Deserialize, Deserializer, Serializer};

    pub fn serialize<S: Serializer>(v: &[u8], s: S) -> Result<S::Ok, S::Error> {
        s.serialize_str(&base64::engine::general_purpose::STANDARD.encode(v))
    }

    pub fn deserialize<'de, D: Deserializer<'de>>(d: D) -> Result<Vec<u8>, D::Error> {
        let s = String::deserialize(d)?;
        base64::engine::general_purpose::STANDARD
            .decode(s.as_bytes())
            .map_err(serde::de::Error::custom)
    }
}
