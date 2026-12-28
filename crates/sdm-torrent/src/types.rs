//! Plain data types shared by every backend. Nothing here knows about libtorrent.

use serde::{Deserialize, Serialize};
use std::net::{IpAddr, SocketAddr};
use std::path::PathBuf;

/// A torrent's identity: the hex info-hash (40 hex chars; for v2-only torrents the
/// SHA-256 hash truncated to 20 bytes, as libtorrent and BEP 52 do).
#[derive(Debug, Clone, Default, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(transparent)]
pub struct TorrentId(pub String);

impl TorrentId {
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl std::fmt::Display for TorrentId {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

/// Where a torrent comes from.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TorrentSource {
    /// A `magnet:?xt=urn:btih:…` link.
    Magnet(String),
    /// The bytes of a `.torrent` file (base64 on the wire).
    File(#[serde(with = "crate::b64")] Vec<u8>),
}

/// Per-file download priority. `Skip` means "don't download".
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FilePriority {
    Skip,
    Low,
    #[default]
    Normal,
    High,
}

/// Everything needed to add a torrent.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct AddTorrent {
    pub source: TorrentSource,
    pub save_path: PathBuf,
    /// Add in the paused state ("start later").
    pub paused: bool,
    /// One entry per file; empty means "all Normal". Ignored for magnets until the
    /// metadata arrives, then applied.
    pub file_priorities: Vec<FilePriority>,
    /// Download pieces in order (for "watch while it downloads").
    pub sequential: bool,
    /// Fetch the first and last pieces of each file first (players need the header/index).
    pub first_last_pieces_first: bool,
    /// Speed Boost for this torrent. Ignored for private torrents beyond what is safe
    /// (no extra trackers, no DHT/PEX/LSD).
    pub boost: bool,
    /// HTTP(S) mirrors of the same content, added as BEP 19 web seeds.
    pub web_seeds: Vec<String>,
    /// Peers to connect to right away (used by tests and by `x.pe` magnet hints).
    pub peers: Vec<SocketAddr>,
    /// Override the session's seeding rules for this torrent.
    pub seeding: Option<SeedingRules>,
}

impl Default for AddTorrent {
    fn default() -> Self {
        AddTorrent {
            source: TorrentSource::Magnet(String::new()),
            save_path: PathBuf::new(),
            paused: false,
            file_priorities: Vec::new(),
            sequential: false,
            first_last_pieces_first: false,
            boost: true,
            web_seeds: Vec::new(),
            peers: Vec::new(),
            seeding: None,
        }
    }
}

/// What `add` returns.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AddedTorrent {
    pub id: TorrentId,
    pub name: String,
    /// `None` until the metadata is known (magnet links).
    pub private: Option<bool>,
    /// Empty until the metadata is known.
    pub files: Vec<FileEntry>,
}

/// A file inside a torrent.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FileEntry {
    /// Path relative to the save folder, `/`-separated.
    pub path: String,
    pub size: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TorrentState {
    /// Checking the resume data (fast) on load.
    CheckingResume,
    /// Hashing the files on disk (slow; a full recheck).
    CheckingFiles,
    DownloadingMetadata,
    Downloading,
    /// Every wanted piece is done (some files may be skipped).
    Finished,
    Seeding,
    Paused,
    /// Stopped because of an error; see `TorrentStatus::error`.
    Error,
    #[default]
    Unknown,
}

#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct TorrentStatus {
    pub id: TorrentId,
    pub name: String,
    pub state: TorrentState,
    pub paused: bool,
    pub has_metadata: bool,
    pub private: bool,
    pub save_path: String,
    /// 0.0..=1.0 of the wanted bytes.
    pub progress: f32,
    /// Wanted bytes (skipped files excluded).
    pub total_wanted: u64,
    pub total_wanted_done: u64,
    /// Payload bytes ever downloaded / uploaded (survives restarts through resume data).
    pub all_time_download: u64,
    pub all_time_upload: u64,
    /// Payload rates, bytes/s.
    pub download_rate: u64,
    pub upload_rate: u64,
    /// Connected peers / of which seeds.
    pub peers: u32,
    pub seeds: u32,
    /// Swarm size as reported by trackers (scrape); `None` if unknown.
    pub swarm_seeds: Option<u32>,
    pub swarm_peers: Option<u32>,
    /// Peers known but not connected.
    pub connect_candidates: u32,
    pub eta_secs: Option<u64>,
    /// all_time_upload / max(total_wanted_done, all_time_download).
    pub ratio: f32,
    pub seeding_secs: u64,
    pub active_secs: u64,
    pub sequential: bool,
    /// At least one peer connected to us from outside (proof we are reachable).
    pub has_incoming: bool,
    pub error: Option<String>,
    /// Filled only for detailed status requests.
    pub files: Vec<FileStatus>,
    pub trackers: Vec<TrackerStatus>,
    pub web_seeds: Vec<String>,
    pub peer_summary: Option<PeerSummary>,
    /// Why seeding stopped, if the seeding rules stopped this torrent.
    pub seeding_stopped: Option<SeedingStopReason>,
    /// This torrent's own seeding rules; `None` follows the session's.
    pub seeding: Option<SeedingRules>,
    /// Finished, and the data is written and the files closed: safe to post-process.
    pub complete_on_disk: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct FileStatus {
    pub path: String,
    pub size: u64,
    pub done: u64,
    pub priority: FilePriority,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TrackerSource {
    /// Listed in the .torrent / magnet.
    #[default]
    Torrent,
    /// Added by Speed Boost (public tracker list).
    Extra,
    /// Added by the user or from elsewhere.
    Other,
}

#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct TrackerStatus {
    pub url: String,
    pub tier: u8,
    pub source: TrackerSource,
    /// The last announce worked.
    pub working: bool,
    /// Announce in progress.
    pub updating: bool,
    pub fails: u32,
    pub message: String,
    pub seeds: Option<u32>,
    pub peers: Option<u32>,
    /// Why the last announce failed, by error code (`message` is the OS's words).
    #[serde(default)]
    pub problem: TrackerProblem,
}

/// Why a tracker fails. `Gone`, `Parked`, `Refused` and `NotTracker` don't heal by
/// themselves; `NoAnswer` may be temporary.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TrackerProblem {
    #[default]
    None,
    /// The name doesn't exist any more (DNS: no such host).
    Gone,
    /// The name points at no usable address (0.0.0.0, this PC, a private network).
    Parked,
    /// Timed out, refused or unreachable.
    NoAnswer,
    /// HTTP 403, 404 or 410.
    Refused,
    /// The reply isn't a tracker's (a web page, garbage).
    NotTracker,
    Other,
}

impl TrackerProblem {
    /// From the engine's code (see `tracker_problem` in lt_bridge.cpp).
    pub fn from_code(c: u8) -> Self {
        match c {
            0 => Self::None,
            1 => Self::Gone,
            2 => Self::Parked,
            3 => Self::NoAnswer,
            4 => Self::Refused,
            5 => Self::NotTracker,
            _ => Self::Other,
        }
    }

    /// Won't work again by itself: worth removing, not worth announcing to.
    pub fn is_permanent(self) -> bool {
        matches!(self, Self::Gone | Self::Parked | Self::Refused | Self::NotTracker)
    }
}

/// Aggregates over the connected peers, used by the "why is it slow" diagnosis.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct PeerSummary {
    pub tcp: u32,
    pub utp: u32,
    pub web_seeds: u32,
    pub encrypted: u32,
    pub plain: u32,
    /// Incoming connections (the peer connected to us).
    pub incoming: u32,
    /// Download rates by kind, bytes/s.
    pub encrypted_rate: u64,
    pub plain_rate: u64,
    pub web_seed_rate: u64,
    /// Peers whose transfer is waiting for the disk.
    pub waiting_disk: u32,
    /// Peers that are choking us while we want their data.
    pub choked_by_peer: u32,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PeerInfo {
    pub addr: String,
    pub client: String,
    pub utp: bool,
    pub encrypted: bool,
    pub incoming: bool,
    pub seed: bool,
    pub web_seed: bool,
    pub download_rate: u64,
    pub upload_rate: u64,
    pub progress: f32,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", tag = "kind")]
pub enum Reachability {
    /// Nothing known yet.
    #[default]
    Unknown,
    /// A peer connected to us from outside, so the port is open.
    Reachable,
    /// UPnP / NAT-PMP mapped the port on the router (likely reachable).
    PortMapped { external_port: u16 },
    /// The router mapped the port, yet in 10 minutes with peers connected none connected
    /// in: the provider likely shares one address among customers (CGNAT), so the
    /// router's mapping doesn't reach the internet.
    MappedUnreached { external_port: u16 },
    /// Port mapping failed and nobody has connected in.
    NotReachable,
}

#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct SessionStatus {
    /// The torrent engine and its version.
    pub engine: String,
    pub listen_port: Option<u16>,
    pub listen_error: Option<String>,
    pub reachability: Reachability,
    /// What mapped the port on the router: "UPnP" or "NAT-PMP".
    pub port_mapper: Option<String>,
    pub dht_nodes: u32,
    pub download_rate: u64,
    pub upload_rate: u64,
    /// The upload limit in force (after the auto cap), 0 = unlimited.
    pub effective_upload_limit: u64,
    /// The uplink the engine learned from its own upload rate (bytes/s), if any.
    pub measured_uplink: Option<u64>,
    pub torrents: u32,
    /// The sidecar's own memory use (Windows: working set / private bytes).
    pub working_set: u64,
    pub private_bytes: u64,
    /// The network is blocked (kill switch).
    pub network_blocked: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EncryptionMode {
    /// Encrypt when the peer supports it, accept plain peers too (Speed Boost default).
    #[default]
    Prefer,
    /// Encrypted peers only (fewer peers, usually slower).
    Require,
    Disabled,
}

/// When to stop seeding a finished torrent. Seeding only happens while the sidecar
/// runs, i.e. while SDM runs.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct SeedingRules {
    /// Stop at this upload/download ratio (`None` = no ratio limit).
    pub ratio_limit: Option<f64>,
    /// Stop after seeding this long (`None` = no time limit).
    pub time_limit_secs: Option<u64>,
    /// Stop as soon as the connection is metered.
    pub stop_on_metered: bool,
    /// Never seed (stop when the download finishes).
    pub disabled: bool,
}

impl Default for SeedingRules {
    /// The approved default: until ratio 1.0 or 1 hour, never on a metered connection.
    fn default() -> Self {
        SeedingRules {
            ratio_limit: Some(1.0),
            time_limit_secs: Some(3600),
            stop_on_metered: true,
            disabled: false,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SeedingStopReason {
    RatioReached,
    TimeReached,
    Metered,
    Disabled,
}

/// Session-wide settings. Applying them again is cheap; only changed values matter.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct SessionSettings {
    /// Bytes/s, 0 = unlimited.
    pub download_limit: u64,
    pub upload_limit: u64,
    /// Cap upload at ~80% of `measured_uplink` (see [`crate::boost::auto_upload_cap`]).
    pub upload_auto_cap: bool,
    /// The line's measured upload capacity in bytes/s, if known.
    pub measured_uplink: Option<u64>,
    /// Apply the limits to peers on the local network too.
    pub limit_lan_peers: bool,
    /// 0 = let the OS pick.
    pub listen_port: u16,
    pub upnp: bool,
    pub natpmp: bool,
    pub dht: bool,
    pub pex: bool,
    pub lsd: bool,
    pub encryption: EncryptionMode,
    pub utp: bool,
    pub tcp: bool,
    /// Global connection limit (`None` = libtorrent default).
    pub max_connections: Option<u32>,
    pub seeding: SeedingRules,
    /// The current connection is metered (the parent watches the OS and updates this).
    pub metered: bool,
    /// Bind every torrent socket to this local address (VPN adapter binding).
    pub bind_ip: Option<IpAddr>,
    /// The bound adapter's other addresses (its global IPv6 ones), used too, so a bound
    /// session still reaches IPv6 peers and can be reached over IPv6.
    pub bind_extra: Vec<IpAddr>,
    /// Kill switch engaged: the bound adapter is gone, so no torrent traffic at all.
    pub network_blocked: bool,
    /// Hide the client name/version; implies no local peer discovery.
    pub anonymous: bool,
    /// eMule `.dat` or PeerGuardian `.p2p` IP filter list.
    pub ip_filter_file: Option<PathBuf>,
    /// Public trackers Speed Boost adds to public torrents.
    pub extra_trackers: Vec<String>,
    /// How often to save resume data for changed torrents.
    pub resume_save_interval_secs: u64,
    /// How often to push `status` events, ms.
    pub status_interval_ms: u64,
}

impl Default for SessionSettings {
    fn default() -> Self {
        SessionSettings {
            download_limit: 0,
            upload_limit: 0,
            upload_auto_cap: true,
            measured_uplink: None,
            limit_lan_peers: false,
            listen_port: 0,
            upnp: true,
            natpmp: true,
            dht: true,
            pex: true,
            lsd: true,
            encryption: EncryptionMode::Prefer,
            utp: true,
            tcp: true,
            max_connections: None,
            seeding: SeedingRules::default(),
            metered: false,
            bind_ip: None,
            bind_extra: Vec::new(),
            network_blocked: false,
            anonymous: false,
            ip_filter_file: None,
            extra_trackers: Vec::new(),
            resume_save_interval_secs: 60,
            status_interval_ms: 1000,
        }
    }
}

impl SessionSettings {
    /// Settings for tests and local swarms: no discovery, no port mapping, and loopback
    /// only. Listening on every interface would make Windows show a firewall prompt for
    /// each new build of the engine (every test binary path is a new "program").
    pub fn local_only() -> Self {
        SessionSettings {
            bind_ip: Some(std::net::IpAddr::V4(std::net::Ipv4Addr::LOCALHOST)),
            upnp: false,
            natpmp: false,
            dht: false,
            lsd: false,
            limit_lan_peers: true,
            upload_auto_cap: false,
            listen_port: 0,
            ..Default::default()
        }
    }
}

/// Make a `.torrent` from files on disk (the torrent creator, and tests).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct CreateTorrent {
    /// A file or a folder.
    pub path: PathBuf,
    /// 0 = automatic.
    pub piece_size: u32,
    pub trackers: Vec<String>,
    pub web_seeds: Vec<String>,
    pub private: bool,
    pub comment: Option<String>,
    /// v1-only torrents (the default makes hybrid v1+v2 torrents).
    pub v1_only: bool,
}

impl Default for CreateTorrent {
    fn default() -> Self {
        CreateTorrent {
            path: PathBuf::new(),
            piece_size: 0,
            trackers: Vec::new(),
            web_seeds: Vec::new(),
            private: false,
            comment: None,
            v1_only: false,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CreatedTorrent {
    pub id: TorrentId,
    #[serde(with = "crate::b64")]
    pub bytes: Vec<u8>,
}

/// A libtorrent setting by its `settings_pack` name, set for measuring.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RawSetting {
    pub name: String,
    pub value: RawValue,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum RawValue {
    Bool(bool),
    Int(i64),
    Str(String),
}

/// The engine's counters (libtorrent `session_stats_metrics()` names, e.g.
/// `net.recv_payload_bytes`, `peer.num_peers_connected`, `utp.num_utp_connected`).
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct EngineStats {
    pub counters: std::collections::BTreeMap<String, i64>,
    /// Settings changed with `Tune` and not reset.
    pub tuned: Vec<RawSetting>,
}

/// How a torrent's content is cut into pieces and laid out in files, and its HTTP mirrors
/// (web seeds): what SDM's own HTTP engine needs to fetch whole pieces from a mirror and
/// hand them to the engine (docs/SPEED_PLAN.md S-1).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct PieceLayout {
    pub piece_length: u64,
    pub num_pieces: u32,
    pub total_size: u64,
    /// The torrent's name (the folder of a multi-file torrent, the file of a single one).
    pub name: String,
    /// Every file in torrent order, padding files (BEP 47) included: offsets are into the
    /// torrent's content as one stream.
    pub files: Vec<PieceFile>,
    /// HTTP(S) mirrors: the torrent's `url-list` (BEP 19) and any added since.
    pub web_seeds: Vec<String>,
}

impl PieceLayout {
    /// Size of piece `p` (the last one may be short).
    pub fn piece_size(&self, p: u32) -> u64 {
        let start = u64::from(p) * self.piece_length;
        self.total_size.saturating_sub(start).min(self.piece_length)
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct PieceFile {
    /// Path inside the torrent, `/`-separated; a multi-file torrent's paths start with
    /// its name, as BEP 19 builds mirror links from them.
    pub path: String,
    pub offset: u64,
    pub size: u64,
    /// A padding file: zeros, never on a mirror.
    pub pad: bool,
}

/// Pieces worth fetching from an HTTP mirror now.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct WantedPieces {
    /// Missing, wanted, and nothing of them has arrived from peers yet: highest priority
    /// first, then those not even requested from a peer, then (unless downloading in
    /// order) those fewest peers have, then by index.
    pub free: Vec<u32>,
    /// Missing and wanted, and part of them has arrived from peers (for the end of the
    /// download).
    pub busy: Vec<u32>,
    /// Every wanted piece is here.
    pub finished: bool,
    /// The engine is checking files: no pieces can be added now.
    pub checking: bool,
}

/// What became of a piece handed to the engine with `add_piece`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PieceVerdict {
    /// Hash-checked and written.
    Passed,
    /// The hash didn't match: the data was thrown away.
    Failed,
    /// The torrent already had it (or doesn't want it any more).
    NotNeeded,
    /// No verdict in time (the engine is busy); it may still pass.
    Unknown,
}
