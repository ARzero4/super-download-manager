//! The sidecar's main loop: owns the libtorrent session, answers requests, turns
//! alerts into events, saves resume data, and enforces the seeding rules.

use crate::ffi::bridge as ffi;
use crate::settings::{Value, lt_settings};
use crate::{Input, Out, wire_error};
use cxx::UniquePtr;
use sdm_torrent::boost::trackers_to_add;
use sdm_torrent::protocol::*;
use sdm_torrent::seeding::should_stop_seeding;
use sdm_torrent::*;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::mpsc::{Receiver, RecvTimeoutError, TryRecvError};
use std::time::{Duration, Instant};

// Alert kinds; keep in sync with cpp/lt_bridge.cpp.
const ALERT_ADD_FAILED: u8 = 2;
const ALERT_METADATA: u8 = 3;
const ALERT_STATE: u8 = 4;
const ALERT_FINISHED: u8 = 5;
const ALERT_RESUME_DATA: u8 = 6;
const ALERT_RESUME_FAILED: u8 = 7;
const ALERT_DELETED: u8 = 9;
const ALERT_TORRENT_ERROR: u8 = 10;
const ALERT_FILE_ERROR: u8 = 11;
const ALERT_HASH_FAILED: u8 = 12;
const ALERT_LISTEN_OK: u8 = 13;
const ALERT_LISTEN_FAILED: u8 = 14;
const ALERT_PORTMAP: u8 = 15;
const ALERT_PORTMAP_FAILED: u8 = 16;
const ALERT_TRACKER_ERROR: u8 = 19;
const ALERT_DELETE_FAILED: u8 = 20;
const ALERT_FLUSHED: u8 = 21;
const ALERT_PIECE_PASSED: u8 = 22;

/// How long an `add_piece` request waits for libtorrent's hash check before it is
/// answered `unknown`.
const PIECE_VERDICT_WAIT: Duration = Duration::from_secs(30);

const VERSION: &str = env!("CARGO_PKG_VERSION");

/// SDM's own per-torrent data, kept next to libtorrent's resume file.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
struct Meta {
    boost: bool,
    /// Trackers Speed Boost added (shown as "extra" in the tracker list).
    extra_trackers: Vec<String>,
    /// A magnet whose privacy is unknown: add extra trackers once metadata arrives.
    extra_trackers_pending: bool,
    /// Trackers the user removed ("Remove trackers that don't work"): Speed Boost doesn't
    /// add them back when its list is applied to existing torrents.
    removed_trackers: Vec<String>,
    first_last_pieces_first: bool,
    /// File priorities asked for before the metadata was known.
    pending_priorities: Vec<FilePriority>,
    seeding: Option<SeedingRules>,
    seeding_stopped: Option<SeedingStopReason>,
    /// The user resumed seeding by hand: the ratio/time rules no longer apply.
    seed_by_hand: bool,
}

struct Reach {
    started: Instant,
    incoming: bool,
    mapped_port: Option<u16>,
    mapped_by: Option<String>,
    map_failed: bool,
    /// When the router mapped the port (the CGNAT check counts from here).
    mapped_at: Option<Instant>,
    /// Seconds with at least one peer connected since `mapped_at`: someone could have
    /// connected in.
    busy_secs: u64,
}

impl Reach {
    fn new() -> Self {
        Reach {
            started: Instant::now(),
            incoming: false,
            mapped_port: None,
            mapped_by: None,
            map_failed: false,
            mapped_at: None,
            busy_secs: 0,
        }
    }
}

pub struct Engine {
    ses: UniquePtr<ffi::Session>,
    out: Out,
    data_dir: PathBuf,
    settings: SessionSettings,
    meta: HashMap<String, Meta>,
    /// Each torrent's latest status: from libtorrent's state updates (which carry only
    /// the torrents that changed), and fresh from `status()` at every seeding check. The
    /// once-a-second work reads these: each `status()` call blocks on libtorrent's network
    /// thread.
    statuses: HashMap<String, ffi::StatusFfi>,
    last_state: HashMap<String, TorrentState>,
    /// Finished torrents whose files have been flushed to disk and closed.
    on_disk: std::collections::HashSet<String>,
    /// The port picked at start for `listen_port: 0`.
    chosen_port: u16,
    listen_error: Option<String>,
    /// A TCP listen socket opened since the port or adapter last changed.
    listen_ok: bool,
    reach: Reach,
    resume_outstanding: usize,
    resume_waiters: Vec<u64>,
    last_resume_save: Instant,
    last_status: Instant,
    last_seed_check: Instant,
    shutdown_requested: Option<u64>,
    /// Learns the uplink for the upload auto cap (see `UplinkMeter`).
    uplink: sdm_torrent::boost::UplinkMeter,
    download_first: sdm_torrent::boost::DownloadFirst,
    started: Instant,
    last_uplink_sample: Instant,
    /// libtorrent settings changed by `Tune` (for measuring); applied again after every
    /// settings change so they hold until reset or the engine restarts.
    tuned: std::collections::BTreeMap<String, ffi::SettingKV>,
    /// `add_piece` requests waiting for libtorrent's hash check: (torrent, piece) → the
    /// request ids and when each was asked.
    piece_waiters: HashMap<(String, u32), Vec<(u64, Instant)>>,
}

/// Can we listen on `port` for TCP and UDP, IPv4 and IPv6? With a bound address, only
/// that address is probed: probing every interface would make Windows show a firewall
/// prompt even for a session that never listens there (tests bind to loopback).
fn port_usable(port: u16, bind: Option<std::net::IpAddr>) -> bool {
    use std::net::{Ipv4Addr, Ipv6Addr, TcpListener, UdpSocket};
    if let Some(ip) = bind {
        return TcpListener::bind((ip, port)).is_ok() && UdpSocket::bind((ip, port)).is_ok();
    }
    TcpListener::bind((Ipv4Addr::UNSPECIFIED, port)).is_ok()
        && UdpSocket::bind((Ipv4Addr::UNSPECIFIED, port)).is_ok()
        && (TcpListener::bind((Ipv6Addr::UNSPECIFIED, port)).is_ok()
            || TcpListener::bind((Ipv6Addr::LOCALHOST, port)).is_err())
}

fn torrents_dir(data: &Path) -> PathBuf {
    data.join("torrents")
}

fn write_atomic(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    let tmp = path.with_extension("tmp");
    std::fs::write(&tmp, bytes)?;
    std::fs::rename(&tmp, path)
}

fn raw_setting(kv: &ffi::SettingKV) -> RawSetting {
    let value = match kv.kind {
        1 => RawValue::Bool(kv.int_value != 0),
        2 => RawValue::Str(kv.str_value.clone()),
        _ => RawValue::Int(kv.int_value),
    };
    RawSetting { name: kv.name.clone(), value }
}

fn to_kv(v: Vec<(&'static str, Value)>) -> Vec<ffi::SettingKV> {
    v.into_iter()
        .map(|(name, val)| {
            let (kind, int_value, str_value) = match val {
                Value::Int(i) => (0, i, String::new()),
                Value::Bool(b) => (1, b as i64, String::new()),
                Value::Str(s) => (2, 0, s),
            };
            ffi::SettingKV {
                name: name.to_string(),
                kind,
                int_value,
                str_value,
            }
        })
        .collect()
}

fn state_from(code: u8, paused: bool, error: bool) -> TorrentState {
    if error {
        return TorrentState::Error;
    }
    if paused && code != 0 && code != 1 {
        return TorrentState::Paused;
    }
    match code {
        0 => TorrentState::CheckingResume,
        1 => TorrentState::CheckingFiles,
        2 => TorrentState::DownloadingMetadata,
        3 => TorrentState::Downloading,
        4 => TorrentState::Finished,
        5 => TorrentState::Seeding,
        _ => TorrentState::Unknown,
    }
}

fn prio_code(p: FilePriority) -> u8 {
    match p {
        FilePriority::Skip => 0,
        FilePriority::Low => 1,
        FilePriority::Normal => 2,
        FilePriority::High => 3,
    }
}

fn prio_from(c: u8) -> FilePriority {
    match c {
        0 => FilePriority::Skip,
        1 => FilePriority::Low,
        3 => FilePriority::High,
        _ => FilePriority::Normal,
    }
}

fn opt_count(v: i32) -> Option<u32> {
    (v >= 0).then_some(v as u32)
}

fn ratio_of(s: &ffi::StatusFfi) -> f64 {
    let downloaded = (s.all_time_download.max(0) as u64).max(s.total_wanted_done.max(0) as u64);
    if downloaded > 0 {
        s.all_time_upload.max(0) as f64 / downloaded as f64
    } else {
        0.0
    }
}

/// Streaming: how many pieces ahead of the first missing one get a deadline, and how far
/// apart the deadlines are (ms). About 8 s of download at `rate`, 4 to 64 pieces; each
/// piece is due when it would arrive at that rate (one a second while the rate is unknown).
fn stream_window(rate: u64, piece_len: u64) -> (u32, i32) {
    const AHEAD_SECS: u64 = 8;
    let piece_len = piece_len.max(1);
    let count = (rate * AHEAD_SECS / piece_len).clamp(4, 64) as u32;
    let step_ms = if rate > 0 {
        (piece_len * 1000 / rate).clamp(20, 30_000)
    } else {
        1000
    };
    (count, step_ms as i32)
}

fn convert_status(s: &ffi::StatusFfi, meta: Option<&Meta>) -> TorrentStatus {
    let done = s.total_wanted_done.max(0) as u64;
    let wanted = s.total_wanted.max(0) as u64;
    let rate = s.download_rate.max(0) as u64;
    let eta = (rate > 0 && wanted > done).then(|| (wanted - done).div_ceil(rate));
    let ratio = ratio_of(s);
    TorrentStatus {
        id: TorrentId(s.id.clone()),
        name: s.name.clone(),
        state: state_from(s.state, s.paused, !s.error.is_empty()),
        paused: s.paused,
        has_metadata: s.has_metadata,
        private: s.is_private,
        save_path: s.save_path.clone(),
        progress: s.progress,
        total_wanted: wanted,
        total_wanted_done: done,
        all_time_download: s.all_time_download.max(0) as u64,
        all_time_upload: s.all_time_upload.max(0) as u64,
        download_rate: rate,
        upload_rate: s.upload_rate.max(0) as u64,
        peers: s.peers.max(0) as u32,
        seeds: s.seeds.max(0) as u32,
        swarm_seeds: opt_count(s.swarm_seeds),
        swarm_peers: opt_count(s.swarm_peers),
        connect_candidates: s.connect_candidates.max(0) as u32,
        eta_secs: eta,
        ratio: ratio as f32,
        seeding_secs: s.seeding_secs.max(0) as u64,
        active_secs: s.active_secs.max(0) as u64,
        sequential: s.sequential,
        has_incoming: s.has_incoming,
        error: (!s.error.is_empty()).then(|| s.error.clone()),
        files: s
            .files
            .iter()
            .map(|f| FileStatus {
                path: f.path.clone(),
                size: f.size.max(0) as u64,
                done: f.done.max(0) as u64,
                priority: prio_from(f.priority),
            })
            .collect(),
        trackers: Vec::new(),
        web_seeds: s.web_seeds.clone(),
        peer_summary: None,
        seeding_stopped: meta.and_then(|m| m.seeding_stopped),
        seeding: meta.and_then(|m| m.seeding),
        complete_on_disk: false,
    }
}

fn convert_peer(p: &ffi::PeerFfi) -> PeerInfo {
    PeerInfo {
        addr: p.addr.clone(),
        client: p.client.clone(),
        utp: p.utp,
        encrypted: p.encrypted,
        incoming: p.incoming,
        seed: p.seed,
        web_seed: p.web_seed,
        download_rate: p.download_rate.max(0) as u64,
        upload_rate: p.upload_rate.max(0) as u64,
        progress: p.progress,
    }
}

fn summarize(peers: &[ffi::PeerFfi]) -> PeerSummary {
    let mut s = PeerSummary::default();
    for p in peers {
        let rate = p.download_rate.max(0) as u64;
        if p.web_seed {
            s.web_seeds += 1;
            s.web_seed_rate += rate;
            continue;
        }
        if p.utp {
            s.utp += 1;
        } else {
            s.tcp += 1;
        }
        if p.encrypted {
            s.encrypted += 1;
            s.encrypted_rate += rate;
        } else {
            s.plain += 1;
            s.plain_rate += rate;
        }
        s.incoming += p.incoming as u32;
        s.waiting_disk += p.waiting_disk as u32;
        s.choked_by_peer += p.choked_us as u32;
    }
    s
}

#[cfg(windows)]
fn process_memory() -> (u64, u64) {
    use windows_sys::Win32::System::ProcessStatus::{
        K32GetProcessMemoryInfo, PROCESS_MEMORY_COUNTERS_EX,
    };
    use windows_sys::Win32::System::Threading::GetCurrentProcess;
    // SAFETY: plain Win32 call with a correctly sized, zeroed out-struct.
    unsafe {
        let mut c: PROCESS_MEMORY_COUNTERS_EX = std::mem::zeroed();
        c.cb = std::mem::size_of::<PROCESS_MEMORY_COUNTERS_EX>() as u32;
        if K32GetProcessMemoryInfo(GetCurrentProcess(), &mut c as *mut _ as *mut _, c.cb) != 0 {
            return (c.WorkingSetSize as u64, c.PrivateUsage as u64);
        }
    }
    (0, 0)
}

#[cfg(not(windows))]
fn process_memory() -> (u64, u64) {
    (0, 0)
}

type ReqResult = Result<serde_json::Value, WireError>;

fn ok<T: Serialize>(v: T) -> ReqResult {
    serde_json::to_value(v).map_err(|e| WireError {
        code: ErrorCode::Internal,
        message: e.to_string(),
    })
}

fn not_found(id: &TorrentId) -> WireError {
    WireError {
        code: ErrorCode::NotFound,
        message: format!("no torrent {id}"),
    }
}

impl Engine {
    pub fn start(
        data_dir: PathBuf,
        settings: SessionSettings,
        out: Out,
    ) -> Result<(Engine, StartInfo), WireError> {
        std::fs::create_dir_all(torrents_dir(&data_dir))
            .map_err(|e| wire_error(ErrorCode::Io, e))?;
        let state = std::fs::read(data_dir.join("session.state")).unwrap_or_default();
        let port = Self::pick_port(&data_dir, &settings);
        let kv = to_kv(lt_settings(&settings, port, VERSION));
        let ses = ffi::new_session(&state, &kv).map_err(|e| wire_error(ErrorCode::Internal, e))?;
        let mut eng = Engine {
            ses,
            out,
            data_dir,
            settings: SessionSettings::default(),
            meta: HashMap::new(),
            statuses: HashMap::new(),
            last_state: HashMap::new(),
            on_disk: Default::default(),
            chosen_port: port,
            listen_error: None,
            listen_ok: false,
            reach: Reach::new(),
            resume_outstanding: 0,
            resume_waiters: Vec::new(),
            last_resume_save: Instant::now(),
            last_status: Instant::now(),
            last_seed_check: Instant::now(),
            shutdown_requested: None,
            uplink: Default::default(),
            download_first: Default::default(),
            started: Instant::now(),
            last_uplink_sample: Instant::now(),
            tuned: Default::default(),
            piece_waiters: HashMap::new(),
        };
        eng.apply_session_extras(&settings, true)?;
        eng.settings = settings;
        let restored = eng.restore();
        // Speed Boost's list may be newer than these torrents (a list built into a new
        // version, or "Get a fresh list"): bring every boosted public torrent up to date.
        eng.apply_extra_trackers_to_all();
        let info = StartInfo {
            protocol: PROTOCOL_VERSION,
            version: VERSION.to_string(),
            engine: ffi::lt_version(),
            torrents: restored.iter().map(|(id, _)| id.clone()).collect(),
        };
        Ok((eng, info))
    }

    /// The port from the settings, or the one this data folder used last time (so
    /// router port mappings and peers' caches stay valid), or a new random one.
    fn pick_port(data_dir: &Path, s: &SessionSettings) -> u16 {
        if s.listen_port != 0 {
            return s.listen_port;
        }
        let file = data_dir.join("listen_port");
        if let Some(p) = std::fs::read_to_string(&file)
            .ok()
            .and_then(|t| t.trim().parse::<u16>().ok())
            && port_usable(p, s.bind_ip)
        {
            return p;
        }
        // One port for every interface (with port 0 libtorrent would give each socket a
        // different one), outside the range Windows hands out for outgoing connections,
        // and free for both TCP and UDP: Hyper-V/WSL reserve UDP ranges that a plain
        // TCP probe doesn't notice.
        let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH);
        let mut seed =
            now.map(|d| d.as_nanos() as u64).unwrap_or(1) ^ (u64::from(std::process::id()) << 32);
        for _ in 0..50 {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            let p = 20000 + (seed % 29000) as u16;
            if port_usable(p, s.bind_ip) {
                let _ = std::fs::write(&file, p.to_string());
                return p;
            }
        }
        0
    }

    /// Settings that aren't plain settings_pack entries.
    fn apply_session_extras(&mut self, s: &SessionSettings, first: bool) -> Result<(), WireError> {
        let e = |e: cxx::Exception| wire_error(ErrorCode::Internal, e);
        if first || s.limit_lan_peers != self.settings.limit_lan_peers {
            self.ses
                .pin_mut()
                .set_lan_limited(s.limit_lan_peers)
                .map_err(e)?;
        }
        if first || s.ip_filter_file != self.settings.ip_filter_file {
            let ranges = match &s.ip_filter_file {
                Some(p) => {
                    let text = std::fs::read(p).map_err(|e| wire_error(ErrorCode::Io, e))?;
                    let parsed = sdm_torrent::ipfilter::parse(&String::from_utf8_lossy(&text));
                    self.out.event(Event::Log {
                        message: format!(
                            "IP filter: {} blocked ranges, {} unreadable lines",
                            parsed.blocked.len(),
                            parsed.skipped_lines
                        ),
                    });
                    parsed
                        .blocked
                        .iter()
                        .map(|r| ffi::IpRangeFfi {
                            first: r.first.to_string(),
                            last: r.last.to_string(),
                        })
                        .collect()
                }
                None => Vec::new(),
            };
            self.ses.pin_mut().set_ip_filter(&ranges).map_err(e)?;
        }
        if first || s.network_blocked != self.settings.network_blocked {
            self.ses
                .pin_mut()
                .set_network_enabled(!s.network_blocked)
                .map_err(e)?;
        }
        if !first && s.pex != self.settings.pex {
            for id in self.ses.ids() {
                let _ = self.ses.pin_mut().set_pex(&id, s.pex);
            }
        }
        Ok(())
    }

    fn apply_settings(&mut self, mut s: SessionSettings) -> ReqResult {
        // SDM doesn't measure the line itself; keep what this engine learned.
        if s.measured_uplink.is_none() {
            s.measured_uplink = self.uplink.measured();
        }
        // Port 0 keeps the port chosen at start (probing it now would fail: it's ours).
        let port = if s.listen_port == 0 {
            self.chosen_port
        } else {
            s.listen_port
        };
        let kv = to_kv(lt_settings(&s, port, VERSION));
        self.ses
            .pin_mut()
            .apply_settings(&kv)
            .map_err(|e| wire_error(ErrorCode::InvalidArgument, e))?;
        self.apply_session_extras(&s, false)?;
        self.apply_tuned();
        // A new port, adapter or mapping choice: what we knew about reachability is stale.
        if port != self.chosen_port
            || s.bind_ip != self.settings.bind_ip
            || s.upnp != self.settings.upnp
            || s.natpmp != self.settings.natpmp
        {
            self.chosen_port = port;
            self.reach = Reach::new();
            self.listen_ok = false;
            self.listen_error = None;
        }
        self.download_first.overridden();
        let unmetered_now = self.settings.metered && !s.metered;
        let seeding_back_on = self.settings.seeding.disabled && !s.seeding.disabled;
        let trackers_changed = self.settings.extra_trackers != s.extra_trackers;
        self.settings = s;
        if trackers_changed {
            self.apply_extra_trackers_to_all();
        }
        if unmetered_now || seeding_back_on {
            // Seeding stopped only because the line was metered, or because seeding was
            // off for everything: carry on.
            let ids: Vec<String> = self
                .meta
                .iter()
                .filter(|(_, m)| match m.seeding_stopped {
                    Some(SeedingStopReason::Metered) => unmetered_now,
                    Some(SeedingStopReason::Disabled) => seeding_back_on,
                    _ => false,
                })
                .map(|(k, _)| k.clone())
                .collect();
            for id in ids {
                if let Some(m) = self.meta.get_mut(&id) {
                    m.seeding_stopped = None;
                }
                let _ = self.ses.pin_mut().resume(&id);
                self.save_meta(&id);
            }
        }
        self.check_seeding();
        ok(())
    }

    fn apply_tuned(&mut self) {
        if self.tuned.is_empty() {
            return;
        }
        let kv: Vec<ffi::SettingKV> = self.tuned.values().cloned().collect();
        if let Err(e) = self.ses.pin_mut().apply_settings(&kv) {
            eprintln!("sdm-torrent: tuned settings not applied: {e}");
        }
    }

    /// `Request::Tune`: set libtorrent settings by name, or reset them (to SDM's value
    /// where SDM sets one, else libtorrent's default).
    fn tune(&mut self, set: Vec<RawSetting>, reset: Vec<String>) -> ReqResult {
        let bad = |e: cxx::Exception| wire_error(ErrorCode::InvalidArgument, e);
        let mut names: Vec<String> = reset.clone();
        if !reset.is_empty() {
            let defaults = self.ses.get_settings(&reset, true).map_err(bad)?;
            for n in &reset {
                self.tuned.remove(n);
            }
            self.ses.pin_mut().apply_settings(&defaults).map_err(bad)?;
            let ours = to_kv(lt_settings(&self.settings, self.chosen_port, VERSION));
            let ours: Vec<ffi::SettingKV> = ours.into_iter().filter(|kv| reset.contains(&kv.name)).collect();
            self.ses.pin_mut().apply_settings(&ours).map_err(bad)?;
        }
        if !set.is_empty() {
            // Check every name and its type first: all or nothing.
            let want: Vec<String> = set.iter().map(|r| r.name.clone()).collect();
            let kinds = self.ses.get_settings(&want, false).map_err(bad)?;
            let mut kv = Vec::new();
            for (r, k) in set.iter().zip(kinds) {
                let (int_value, str_value) = match (&r.value, k.kind) {
                    (RawValue::Int(i), 0) => (*i, String::new()),
                    (RawValue::Bool(b), 1) => (*b as i64, String::new()),
                    (RawValue::Int(i @ (0 | 1)), 1) => (*i, String::new()),
                    (RawValue::Str(s), 2) => (0, s.clone()),
                    _ => {
                        return Err(WireError {
                            code: ErrorCode::InvalidArgument,
                            message: format!("{}: wrong type of value", r.name),
                        });
                    }
                };
                kv.push(ffi::SettingKV { name: r.name.clone(), kind: k.kind, int_value, str_value });
            }
            self.ses.pin_mut().apply_settings(&kv).map_err(bad)?;
            for k in kv {
                self.tuned.insert(k.name.clone(), k);
            }
            names.extend(want);
        }
        self.download_first.overridden();
        let now = self.ses.get_settings(&names, false).map_err(bad)?;
        ok(now.iter().map(raw_setting).collect::<Vec<_>>())
    }

    fn restore(&mut self) -> Vec<(TorrentId, String)> {
        let dir = torrents_dir(&self.data_dir);
        let mut out = Vec::new();
        let Ok(rd) = std::fs::read_dir(&dir) else {
            return out;
        };
        for ent in rd.flatten() {
            let p = ent.path();
            if p.extension().and_then(|e| e.to_str()) != Some("resume") {
                continue;
            }
            let Some(id) = p.file_stem().and_then(|s| s.to_str()).map(String::from) else {
                continue;
            };
            let Ok(bytes) = std::fs::read(&p) else {
                continue;
            };
            let meta: Meta = std::fs::read(p.with_extension("json"))
                .ok()
                .and_then(|b| serde_json::from_slice(&b).ok())
                .unwrap_or_default();
            let params = ffi::AddParams {
                magnet: String::new(),
                torrent: Vec::new(),
                resume: bytes,
                id: id.clone(),
                save_path: String::new(),
                paused: false,
                sequential: false,
                disable_pex: !self.settings.pex,
                file_priorities: Vec::new(),
                web_seeds: Vec::new(),
                peers: Vec::new(),
            };
            match self.ses.pin_mut().add_torrent(&params) {
                Ok(r) => {
                    self.meta.insert(id.clone(), meta);
                    self.out.event(Event::Restored {
                        id: TorrentId(id.clone()),
                        name: r.name.clone(),
                    });
                    out.push((TorrentId(id), r.name));
                }
                Err(e) => self.out.event(Event::Log {
                    message: format!("could not restore torrent {id}: {e}"),
                }),
            }
        }
        out
    }

    fn save_meta(&self, id: &str) {
        if let Some(m) = self.meta.get(id)
            && let Ok(b) = serde_json::to_vec_pretty(m)
            && let Err(e) =
                write_atomic(&torrents_dir(&self.data_dir).join(format!("{id}.json")), &b)
        {
            self.out.event(Event::Log {
                message: format!("could not save torrent settings for {id}: {e}"),
            });
        }
    }

    fn add(&mut self, a: AddTorrent) -> ReqResult {
        let (magnet, torrent) = match &a.source {
            TorrentSource::Magnet(m) => (m.clone(), Vec::new()),
            TorrentSource::File(b) => (String::new(), b.clone()),
        };
        let mut web_seeds = Vec::new();
        for u in &a.web_seeds {
            let l = u.to_ascii_lowercase();
            if !(l.starts_with("http://") || l.starts_with("https://")) {
                return Err(WireError {
                    code: ErrorCode::InvalidArgument,
                    message: format!("not an HTTP mirror: {u}"),
                });
            }
            web_seeds.push(u.clone());
        }
        let params = ffi::AddParams {
            magnet,
            torrent,
            resume: Vec::new(),
            id: String::new(),
            save_path: a.save_path.to_string_lossy().into_owned(),
            paused: a.paused,
            sequential: a.sequential,
            disable_pex: !self.settings.pex,
            file_priorities: a.file_priorities.iter().map(|p| prio_code(*p)).collect(),
            web_seeds,
            peers: a.peers.iter().map(|p| p.to_string()).collect(),
        };
        let r = self
            .ses
            .pin_mut()
            .add_torrent(&params)
            .map_err(|e| wire_error(ErrorCode::Internal, e))?;
        let id = r.id.clone();
        let mut meta = Meta {
            boost: a.boost,
            first_last_pieces_first: a.first_last_pieces_first,
            seeding: a.seeding,
            ..Default::default()
        };
        if r.has_metadata {
            self.add_extra_trackers(&id, r.is_private, &mut meta);
            if a.first_last_pieces_first {
                let _ = self.ses.pin_mut().prioritize_first_last(&id);
            }
        } else {
            meta.extra_trackers_pending = a.boost;
            meta.pending_priorities = a.file_priorities.clone();
        }
        self.meta.insert(id.clone(), meta);
        self.save_meta(&id);
        self.request_resume(&id);
        ok(AddedTorrent {
            id: TorrentId(id),
            name: r.name.clone(),
            private: r.has_metadata.then_some(r.is_private),
            files: r
                .files
                .iter()
                .map(|f| FileEntry {
                    path: f.path.clone(),
                    size: f.size.max(0) as u64,
                })
                .collect(),
        })
    }

    /// Speed Boost's public trackers: public torrents only, never private ones.
    fn add_extra_trackers(&mut self, id: &str, private: bool, meta: &mut Meta) {
        meta.extra_trackers_pending = false;
        let existing: Vec<String> = self
            .ses
            .trackers(id)
            .map(|v| v.iter().map(|t| t.url.clone()).collect())
            .unwrap_or_default();
        let max_tier = self
            .ses
            .trackers(id)
            .ok()
            .and_then(|v| v.iter().map(|t| t.tier).max())
            .unwrap_or(0);
        let key = |u: &str| u.trim().trim_end_matches('/').to_ascii_lowercase();
        let wanted: Vec<String> = self
            .settings
            .extra_trackers
            .iter()
            .filter(|u| !meta.removed_trackers.iter().any(|r| key(r) == key(u)))
            .cloned()
            .collect();
        let add = trackers_to_add(private, meta.boost, &existing, &wanted);
        for (i, url) in add.iter().enumerate() {
            let tier = (max_tier as usize + 1 + i).min(255) as u8;
            if self.ses.pin_mut().add_tracker(id, url, tier).is_ok() {
                meta.extra_trackers.push(url.clone());
            }
        }
    }

    /// Speed Boost's tracker list (after a settings change, or at start) for every
    /// boosted torrent whose privacy is known; private ones get nothing (BEP 27).
    fn apply_extra_trackers_to_all(&mut self) {
        let ids: Vec<String> = self.meta.iter().filter(|(_, m)| m.boost && !m.extra_trackers_pending).map(|(k, _)| k.clone()).collect();
        for id in ids {
            let Ok(st) = self.ses.status(&id, false) else { continue };
            if !st.has_metadata {
                continue;
            }
            let Some(mut meta) = self.meta.remove(&id) else { continue };
            let before = meta.extra_trackers.len();
            self.add_extra_trackers(&id, st.is_private, &mut meta);
            let changed = meta.extra_trackers.len() != before;
            self.meta.insert(id.clone(), meta);
            if changed {
                self.save_meta(&id);
            }
        }
    }

    fn request_resume(&mut self, id: &str) {
        if let Ok(n) = self.ses.pin_mut().save_resume(id, false) {
            self.resume_outstanding += n as usize;
        }
    }

    fn with_id(&self, id: &TorrentId) -> Result<(), WireError> {
        if self.ses.has_torrent(id.as_str()) {
            Ok(())
        } else {
            Err(not_found(id))
        }
    }

    fn status_of(&self, id: &str, detail: bool) -> Result<TorrentStatus, WireError> {
        let s = self
            .ses
            .status(id, detail)
            .map_err(|e| wire_error(ErrorCode::NotFound, e))?;
        let meta = self.meta.get(id);
        let mut st = convert_status(&s, meta);
        st.complete_on_disk = self.on_disk.contains(id);
        if detail {
            let extra = meta.map(|m| m.extra_trackers.clone()).unwrap_or_default();
            st.trackers = self
                .ses
                .trackers(id)
                .map(|v| {
                    v.iter()
                        .map(|t| TrackerStatus {
                            url: t.url.clone(),
                            tier: t.tier,
                            source: if extra.contains(&t.url) {
                                TrackerSource::Extra
                            } else {
                                TrackerSource::Torrent
                            },
                            working: t.working,
                            updating: t.updating,
                            fails: t.fails,
                            message: t.message.clone(),
                            seeds: opt_count(t.seeds),
                            peers: opt_count(t.peers),
                            problem: TrackerProblem::from_code(t.problem),
                        })
                        .collect()
                })
                .unwrap_or_default();
            if let Ok(p) = self.ses.peers(id) {
                st.peer_summary = Some(summarize(&p));
            }
        }
        Ok(st)
    }

    fn session_status(&self) -> SessionStatus {
        let i = self.ses.info();
        let (ws, private) = process_memory();
        // The same rates the torrents show (libtorrent's session counters only count bytes).
        let (down, up) = self.statuses.values().fold((0u64, 0u64), |(d, u), s| {
            (d + s.download_rate.max(0) as u64, u + s.upload_rate.max(0) as u64)
        });
        let reachability = if self.reach.incoming {
            Reachability::Reachable
        } else if let Some(p) = self.reach.mapped_port {
            // Honest about CGNAT (docs/SPEED_PLAN.md F-9): a mapping nobody uses in 10
            // busy minutes says the router's own address isn't the internet's.
            if self.reach.busy_secs >= 600 {
                Reachability::MappedUnreached { external_port: p }
            } else {
                Reachability::PortMapped { external_port: p }
            }
        } else if self.reach.map_failed || self.reach.started.elapsed() > Duration::from_secs(120) {
            // Mapping failed, or two minutes without a mapping or an incoming peer.
            Reachability::NotReachable
        } else {
            Reachability::Unknown
        };
        SessionStatus {
            engine: ffi::lt_version(),
            listen_port: (i.is_listening && i.listen_port != 0).then_some(i.listen_port),
            listen_error: self.listen_error.clone(),
            reachability,
            port_mapper: self
                .reach
                .mapped_port
                .and(self.reach.mapped_by.clone()),
            dht_nodes: i.dht_nodes.max(0) as u32,
            download_rate: down,
            upload_rate: up,
            effective_upload_limit: sdm_torrent::boost::effective_upload_limit(&self.settings),
            measured_uplink: self.settings.measured_uplink,
            torrents: i.torrents,
            working_set: ws,
            private_bytes: private,
            network_blocked: i.paused,
        }
    }

    /// Handle one request; `None` means "answered later".
    fn handle(&mut self, id: u64, req: Request) -> Option<ReqResult> {
        let lt_err = |code| move |e: cxx::Exception| wire_error(code, e);
        Some(match req {
            Request::Start(_) => Err(WireError {
                code: ErrorCode::InvalidArgument,
                message: "already started".into(),
            }),
            Request::ApplySettings(s) => self.apply_settings(s),
            Request::AddTorrent(a) => self.add(a),
            Request::Remove {
                id: tid,
                delete_files,
            } => (|| {
                self.with_id(&tid)?;
                self.ses
                    .pin_mut()
                    .remove_torrent(tid.as_str(), delete_files)
                    .map_err(lt_err(ErrorCode::Internal))?;
                self.meta.remove(tid.as_str());
                self.statuses.remove(tid.as_str());
                self.last_state.remove(tid.as_str());
                self.on_disk.remove(tid.as_str());
                let waiting: Vec<(String, u32)> = self.piece_waiters.keys().filter(|(t, _)| t == tid.as_str()).cloned().collect();
                for (t, p) in waiting {
                    self.piece_verdict(&t, p, PieceVerdict::NotNeeded);
                }
                let dir = torrents_dir(&self.data_dir);
                let _ = std::fs::remove_file(dir.join(format!("{tid}.resume")));
                let _ = std::fs::remove_file(dir.join(format!("{tid}.json")));
                self.out.event(Event::Removed { id: tid });
                ok(())
            })(),
            Request::Pause { id: tid } => (|| {
                self.with_id(&tid)?;
                self.ses
                    .pin_mut()
                    .pause(tid.as_str())
                    .map_err(lt_err(ErrorCode::Internal))?;
                self.request_resume(tid.as_str());
                ok(())
            })(),
            Request::Resume { id: tid } => (|| {
                self.with_id(&tid)?;
                if let Some(m) = self.meta.get_mut(tid.as_str())
                    && m.seeding_stopped.take().is_some()
                {
                    m.seed_by_hand = true;
                }
                self.save_meta(tid.as_str());
                self.ses
                    .pin_mut()
                    .resume(tid.as_str())
                    .map_err(lt_err(ErrorCode::Internal))?;
                ok(())
            })(),
            Request::SetFilePriorities {
                id: tid,
                priorities,
            } => (|| {
                self.with_id(&tid)?;
                let codes: Vec<u8> = priorities.iter().map(|p| prio_code(*p)).collect();
                match self.ses.pin_mut().set_file_priorities(tid.as_str(), &codes) {
                    Ok(()) => {}
                    Err(_)
                        if !self
                            .ses
                            .status(tid.as_str(), false)
                            .map(|s| s.has_metadata)
                            .unwrap_or(true) =>
                    {
                        if let Some(m) = self.meta.get_mut(tid.as_str()) {
                            m.pending_priorities = priorities;
                        }
                    }
                    Err(e) => return Err(wire_error(ErrorCode::InvalidArgument, e)),
                }
                if self
                    .meta
                    .get(tid.as_str())
                    .is_some_and(|m| m.first_last_pieces_first)
                {
                    let _ = self.ses.pin_mut().prioritize_first_last(tid.as_str());
                }
                self.save_meta(tid.as_str());
                self.request_resume(tid.as_str());
                ok(())
            })(),
            Request::SetStreaming {
                id: tid,
                sequential,
                first_last_pieces_first,
            } => (|| {
                self.with_id(&tid)?;
                self.ses
                    .pin_mut()
                    .set_sequential(tid.as_str(), sequential)
                    .map_err(lt_err(ErrorCode::Internal))?;
                if first_last_pieces_first {
                    self.ses
                        .pin_mut()
                        .prioritize_first_last(tid.as_str())
                        .map_err(lt_err(ErrorCode::Internal))?;
                }
                let mut stopped = false;
                if let Some(m) = self.meta.get_mut(tid.as_str()) {
                    stopped = m.first_last_pieces_first && !first_last_pieces_first;
                    m.first_last_pieces_first = first_last_pieces_first;
                }
                // Streaming off: no more piece deadlines (see `refresh_deadlines`).
                if stopped {
                    self.ses
                        .pin_mut()
                        .clear_piece_deadlines(tid.as_str())
                        .map_err(lt_err(ErrorCode::Internal))?;
                }
                self.save_meta(tid.as_str());
                ok(())
            })(),
            Request::SetSeeding { id: tid, seeding } => (|| {
                self.with_id(&tid)?;
                let id = tid.as_str();
                let stopped = match self.meta.get_mut(id) {
                    Some(m) => {
                        m.seeding = seeding;
                        // A choice made now replaces an earlier "resumed by hand".
                        m.seed_by_hand = false;
                        m.seeding_stopped.take().is_some()
                    }
                    None => false,
                };
                self.save_meta(id);
                // Seed again; the check below stops it at once if the new rules say so.
                if stopped {
                    self.ses
                        .pin_mut()
                        .resume(id)
                        .map_err(lt_err(ErrorCode::Internal))?;
                }
                self.check_seeding_one(id);
                ok(())
            })(),
            Request::AddTrackers { id: tid, urls } => (|| {
                self.with_id(&tid)?;
                let id = tid.as_str();
                for u in &urls {
                    let l = u.trim().to_ascii_lowercase();
                    if !["http://", "https://", "udp://"].iter().any(|p| l.starts_with(p)) {
                        return Err(WireError {
                            code: ErrorCode::InvalidArgument,
                            message: format!("not a tracker address: {u}"),
                        });
                    }
                }
                let have: Vec<(String, u8)> = self
                    .ses
                    .trackers(id)
                    .map(|v| v.iter().map(|t| (t.url.trim_end_matches('/').to_ascii_lowercase(), t.tier)).collect())
                    .unwrap_or_default();
                let mut tier = have.iter().map(|(_, t)| *t).max().map_or(0, |t| t.saturating_add(1));
                for u in &urls {
                    let u = u.trim();
                    if have.iter().any(|(h, _)| *h == u.trim_end_matches('/').to_ascii_lowercase()) {
                        continue;
                    }
                    self.ses
                        .pin_mut()
                        .add_tracker(id, u, tier)
                        .map_err(lt_err(ErrorCode::Internal))?;
                    tier = tier.saturating_add(1);
                }
                let _ = self.ses.pin_mut().force_reannounce(id);
                ok(())
            })(),
            Request::RemoveTrackers { id: tid, urls } => (|| {
                self.with_id(&tid)?;
                let private = self.ses.status(tid.as_str(), false).map(|s| s.is_private).unwrap_or(false);
                if private {
                    return Err(WireError {
                        code: ErrorCode::InvalidArgument,
                        message: "a private torrent's trackers are the tracker's to choose".into(),
                    });
                }
                let n = self
                    .ses
                    .pin_mut()
                    .remove_trackers(tid.as_str(), &urls)
                    .map_err(lt_err(ErrorCode::Internal))?;
                // Boost's own additions that are gone aren't Boost's any more.
                if n > 0
                    && let Some(m) = self.meta.get_mut(tid.as_str())
                {
                    let key = |u: &str| u.trim().trim_end_matches('/').to_ascii_lowercase();
                    m.extra_trackers.retain(|e| !urls.iter().any(|u| key(u) == key(e)));
                    for u in &urls {
                        if !m.removed_trackers.iter().any(|r| key(r) == key(u)) {
                            m.removed_trackers.push(u.trim().to_string());
                        }
                    }
                    self.save_meta(tid.as_str());
                }
                ok(n)
            })(),
            Request::AddWebSeeds { id: tid, urls } => (|| {
                self.with_id(&tid)?;
                for u in &urls {
                    let l = u.to_ascii_lowercase();
                    if !(l.starts_with("http://") || l.starts_with("https://")) {
                        return Err(WireError {
                            code: ErrorCode::InvalidArgument,
                            message: format!("not an HTTP mirror: {u}"),
                        });
                    }
                }
                for u in &urls {
                    self.ses
                        .pin_mut()
                        .add_web_seed(tid.as_str(), u)
                        .map_err(lt_err(ErrorCode::Internal))?;
                }
                self.request_resume(tid.as_str());
                ok(())
            })(),
            Request::ConnectPeer { id: tid, addr } => (|| {
                self.with_id(&tid)?;
                self.ses
                    .pin_mut()
                    .connect_peer(tid.as_str(), &addr.ip().to_string(), addr.port())
                    .map_err(lt_err(ErrorCode::InvalidArgument))?;
                ok(())
            })(),
            Request::ForceRecheck { id: tid } => (|| {
                self.with_id(&tid)?;
                self.ses
                    .pin_mut()
                    .force_recheck(tid.as_str())
                    .map_err(lt_err(ErrorCode::Internal))?;
                ok(())
            })(),
            Request::SetSavePath { id: tid, path } => (|| {
                self.with_id(&tid)?;
                self.ses
                    .pin_mut()
                    .set_save_path(tid.as_str(), &path.to_string_lossy())
                    .map_err(lt_err(ErrorCode::Internal))?;
                ok(())
            })(),
            Request::ForceReannounce { id: tid } => (|| {
                self.with_id(&tid)?;
                self.ses
                    .pin_mut()
                    .force_reannounce(tid.as_str())
                    .map_err(lt_err(ErrorCode::Internal))?;
                ok(())
            })(),
            Request::Status { id: tid, detail } => match tid {
                Some(t) => self
                    .with_id(&t)
                    .and_then(|_| self.status_of(t.as_str(), detail))
                    .and_then(|s| ok(vec![s])),
                None => {
                    let mut v = Vec::new();
                    for id in self.ses.ids() {
                        if let Ok(s) = self.status_of(&id, detail) {
                            v.push(s);
                        }
                    }
                    ok(v)
                }
            },
            Request::Peers { id: tid } => (|| {
                self.with_id(&tid)?;
                let p = self
                    .ses
                    .peers(tid.as_str())
                    .map_err(lt_err(ErrorCode::Internal))?;
                ok(p.iter().map(convert_peer).collect::<Vec<_>>())
            })(),
            Request::ReadableRanges { id: tid, file } => (|| {
                self.with_id(&tid)?;
                let flat = self
                    .ses
                    .readable_ranges(tid.as_str(), file.min(i32::MAX as u32) as i32)
                    .map_err(lt_err(ErrorCode::InvalidArgument))?;
                ok(flat.chunks_exact(2).map(|p| (p[0], p[1])).collect::<Vec<(u64, u64)>>())
            })(),
            Request::SessionStatus => ok(self.session_status()),
            Request::Stats { prefixes } => {
                let counters = self
                    .ses
                    .stats()
                    .into_iter()
                    .filter(|kv| prefixes.is_empty() || prefixes.iter().any(|p| kv.name.starts_with(p.as_str())))
                    .map(|kv| (kv.name, kv.value))
                    .collect();
                ok(EngineStats { counters, tuned: self.tuned.values().map(raw_setting).collect() })
            }
            Request::Tune { set, reset } => self.tune(set, reset),
            Request::CreateTorrent(c) => {
                // Hashing a big folder takes minutes: do it on its own thread (it needs
                // no session) so the engine keeps answering, and reply when it's done.
                let spawned = std::thread::Builder::new()
                    .name("create-torrent".into())
                    .spawn(move || {
                        let r = ffi::create_torrent(
                            &c.path.to_string_lossy(),
                            c.piece_size as i32,
                            &c.trackers,
                            &c.web_seeds,
                            c.private,
                            c.comment.as_deref().unwrap_or(""),
                            c.v1_only,
                        )
                        .map_err(|e| wire_error(ErrorCode::Io, e))
                        .and_then(|created| {
                            ok(CreatedTorrent {
                                id: TorrentId(created.id.clone()),
                                bytes: created.bytes.clone(),
                            })
                        });
                        Out.respond(id, r);
                    });
                match spawned {
                    Ok(_) => return None,
                    Err(e) => Err(wire_error(ErrorCode::Internal, format!("could not start hashing: {e}"))),
                }
            }
            Request::SaveResume => {
                let n = self.ses.pin_mut().save_resume_all(true) as usize;
                self.resume_outstanding += n;
                self.last_resume_save = Instant::now();
                if self.resume_outstanding == 0 {
                    ok(())
                } else {
                    self.resume_waiters.push(id);
                    return None;
                }
            }
            Request::Shutdown => {
                self.shutdown_requested = Some(id);
                return None;
            }
            Request::PieceInfo { id: tid } => (|| {
                self.with_id(&tid)?;
                let l = self.ses.piece_layout(tid.as_str()).map_err(lt_err(ErrorCode::Internal))?;
                if !l.has_metadata {
                    return ok(None::<PieceLayout>);
                }
                ok(Some(PieceLayout {
                    piece_length: l.piece_length.max(0) as u64,
                    num_pieces: l.num_pieces.max(0) as u32,
                    total_size: l.total_size.max(0) as u64,
                    name: l.name,
                    files: l
                        .files
                        .into_iter()
                        .map(|f| PieceFile { path: f.path, offset: f.offset.max(0) as u64, size: f.size.max(0) as u64, pad: f.pad })
                        .collect(),
                    web_seeds: l.web_seeds,
                }))
            })(),
            Request::WantedPieces { id: tid, max } => (|| {
                self.with_id(&tid)?;
                let w = self.ses.wanted_pieces(tid.as_str(), max).map_err(lt_err(ErrorCode::Internal))?;
                ok(WantedPieces { free: w.free, busy: w.busy, finished: w.finished, checking: w.checking })
            })(),
            Request::AddPiece { id: tid, piece, data } => {
                if let Err(e) = self.with_id(&tid) {
                    return Some(Err(e));
                }
                match self.ses.pin_mut().add_piece(tid.as_str(), piece, &data) {
                    Ok(0) => {
                        // Answered when libtorrent has checked it (see `piece_verdict`).
                        self.piece_waiters.entry((tid.0, piece)).or_default().push((id, Instant::now()));
                        return None;
                    }
                    Ok(1) => ok(PieceVerdict::NotNeeded),
                    Ok(_) => Err(WireError {
                        code: ErrorCode::Unavailable,
                        message: "the torrent's files are being checked".into(),
                    }),
                    Err(e) => Err(wire_error(ErrorCode::InvalidArgument, e)),
                }
            }
        })
    }

    fn handle_line(&mut self, line: &str) {
        let env: RequestEnvelope = match serde_json::from_str(line) {
            Ok(e) => e,
            Err(e) => {
                // Try to answer with the id if there is one.
                let id = serde_json::from_str::<serde_json::Value>(line)
                    .ok()
                    .and_then(|v| v.get("id")?.as_u64());
                match id {
                    Some(id) => self.out.respond(
                        id,
                        Err(WireError {
                            code: ErrorCode::InvalidArgument,
                            message: format!("bad request: {e}"),
                        }),
                    ),
                    None => self.out.event(Event::Log {
                        message: format!("unreadable request line: {e}"),
                    }),
                }
                return;
            }
        };
        if let Some(r) = self.handle(env.id, env.request) {
            self.out.respond(env.id, r);
        }
    }

    fn on_alerts(&mut self, b: ffi::AlertBatch) {
        for a in &b.alerts {
            let id = a.id.clone();
            match a.kind {
                ALERT_RESUME_DATA | ALERT_RESUME_FAILED => {
                    if a.kind == ALERT_RESUME_DATA && self.ses.has_torrent(&id) {
                        let path = torrents_dir(&self.data_dir).join(format!("{id}.resume"));
                        if let Err(e) = write_atomic(&path, &a.data) {
                            self.out.event(Event::Log {
                                message: format!("could not save resume data for {id}: {e}"),
                            });
                        }
                    }
                    self.resume_outstanding = self.resume_outstanding.saturating_sub(1);
                    if self.resume_outstanding == 0 {
                        for w in std::mem::take(&mut self.resume_waiters) {
                            self.out.respond(w, ok(()));
                        }
                    }
                }
                ALERT_METADATA => self.on_metadata(&id),
                ALERT_STATE => {
                    let paused = self
                        .ses
                        .status(&id, false)
                        .map(|s| s.paused)
                        .unwrap_or(false);
                    let st = state_from(a.num as u8, paused, false);
                    if matches!(st, TorrentState::Downloading | TorrentState::CheckingFiles) {
                        self.on_disk.remove(&id);
                    }
                    if self.last_state.insert(id.clone(), st) != Some(st) {
                        self.out.event(Event::StateChanged {
                            id: TorrentId(id.clone()),
                            state: st,
                        });
                    }
                }
                ALERT_FINISHED => {
                    // Report it once the data is written and the files are closed, so
                    // post-processing (extract, scan, move) sees complete files.
                    if self.ses.has_torrent(&id) {
                        self.request_resume(&id);
                        if self.ses.pin_mut().flush_cache(&id).is_err() {
                            self.on_disk.insert(id.clone());
                            self.out.event(Event::Finished {
                                id: TorrentId(id.clone()),
                            });
                        }
                    }
                    self.check_seeding_one(&id);
                }
                ALERT_FLUSHED => {
                    let finished = self
                        .ses
                        .status(&id, false)
                        .map(|s| s.is_finished || s.is_seeding)
                        .unwrap_or(false);
                    if finished && self.on_disk.insert(id.clone()) {
                        self.out.event(Event::Finished { id: TorrentId(id) });
                    }
                }
                ALERT_TORRENT_ERROR | ALERT_FILE_ERROR => self.out.event(Event::TorrentError {
                    id: TorrentId(id),
                    message: a.message.clone(),
                }),
                ALERT_HASH_FAILED => {
                    self.piece_verdict(&id, a.num as u32, PieceVerdict::Failed);
                    self.out.event(Event::HashFailed {
                        id: TorrentId(id),
                        piece: a.num as u32,
                    })
                }
                ALERT_PIECE_PASSED => self.piece_verdict(&id, a.num as u32, PieceVerdict::Passed),
                ALERT_LISTEN_OK => {
                    let addr = a.message.clone();
                    if a.num == 1 {
                        self.listen_ok = true;
                        self.listen_error = None;
                    }
                    self.out.event(Event::Listening {
                        addr,
                        tcp: a.num == 1,
                    });
                }
                ALERT_LISTEN_FAILED => {
                    // One interface failing (often IPv6 [::]) while another listens is
                    // no error: only report one while nothing listens.
                    if !self.listen_ok {
                        self.listen_error = Some(a.message.clone());
                    }
                    self.out.event(Event::ListenFailed {
                        addr: String::new(),
                        message: a.message.clone(),
                    })
                }
                ALERT_PORTMAP => {
                    self.reach.mapped_port = Some(a.num as u16);
                    self.reach.mapped_at.get_or_insert_with(Instant::now);
                    self.reach.mapped_by = Some(a.message.clone());
                    self.out.event(Event::PortMapped {
                        external_port: a.num as u16,
                        protocol: a.message.clone(),
                    })
                }
                ALERT_PORTMAP_FAILED => {
                    self.reach.map_failed = true;
                    self.out.event(Event::PortMapFailed {
                        message: a.message.clone(),
                    })
                }
                ALERT_TRACKER_ERROR => {}
                ALERT_DELETED => {}
                ALERT_DELETE_FAILED => self.out.event(Event::Log {
                    message: format!("could not delete files: {}", a.message),
                }),
                ALERT_ADD_FAILED => self.out.event(Event::Log {
                    message: format!("add failed: {}", a.message),
                }),
                _ => {}
            }
        }
        if !b.updates.is_empty() {
            let mut list = Vec::with_capacity(b.updates.len());
            let mut stop = Vec::new();
            for u in b.updates {
                if u.has_incoming {
                    self.reach.incoming = true;
                }
                let mut st = convert_status(&u, self.meta.get(&u.id));
                st.complete_on_disk = self.on_disk.contains(&u.id);
                list.push(st);
                if self.seeding_stop(&u.id, &u).is_some() {
                    stop.push(u.id.clone());
                }
                self.statuses.insert(u.id.clone(), u);
            }
            // Confirmed with a fresh status before acting.
            for id in stop {
                self.check_seeding_one(&id);
            }
            self.out.event(Event::Status { torrents: list });
        }
    }

    fn on_metadata(&mut self, id: &str) {
        let Ok(st) = self.status_of(id, true) else {
            return;
        };
        let mut meta = self.meta.remove(id).unwrap_or_default();
        if meta.extra_trackers_pending {
            self.add_extra_trackers(id, st.private, &mut meta);
        }
        if !meta.pending_priorities.is_empty() {
            let codes: Vec<u8> = meta
                .pending_priorities
                .iter()
                .map(|p| prio_code(*p))
                .collect();
            let _ = self.ses.pin_mut().set_file_priorities(id, &codes);
            meta.pending_priorities.clear();
        }
        if meta.first_last_pieces_first {
            let _ = self.ses.pin_mut().prioritize_first_last(id);
        }
        self.meta.insert(id.to_string(), meta);
        self.save_meta(id);
        self.request_resume(id);
        self.out.event(Event::MetadataReceived {
            id: TorrentId(id.to_string()),
            name: st.name.clone(),
            private: st.private,
            files: st
                .files
                .iter()
                .map(|f| FileEntry {
                    path: f.path.clone(),
                    size: f.size,
                })
                .collect(),
        });
    }

    /// Every torrent's seeding rules, from fresh statuses (which also refresh `statuses`:
    /// libtorrent posts no update for an idle torrent, whose seeding time still grows).
    fn check_seeding(&mut self) {
        for id in self.ses.ids() {
            self.check_seeding_one(&id);
        }
    }

    /// Why a finished torrent should stop seeding, judged from `s`.
    fn seeding_stop(&self, id: &str, s: &ffi::StatusFfi) -> Option<SeedingStopReason> {
        if !(s.is_finished || s.is_seeding) || s.paused {
            return None;
        }
        let meta = self.meta.get(id)?;
        let rules = meta.seeding.unwrap_or(self.settings.seeding);
        match should_stop_seeding(
            &rules,
            ratio_of(s) as f32 as f64,
            s.seeding_secs.max(0) as u64,
            self.settings.metered,
        ) {
            Some(SeedingStopReason::RatioReached | SeedingStopReason::TimeReached)
                if meta.seed_by_hand =>
            {
                None
            }
            r => r,
        }
    }

    /// Stop seeding a finished torrent once its rules say so (judged from a fresh status).
    fn check_seeding_one(&mut self, id: &str) {
        let Ok(s) = self.ses.status(id, false) else {
            return;
        };
        let reason = self.seeding_stop(id, &s);
        self.statuses.insert(id.to_string(), s);
        let Some(reason) = reason else { return };
        if self.ses.pin_mut().pause(id).is_ok() {
            if let Some(m) = self.meta.get_mut(id) {
                m.seeding_stopped = Some(reason);
            }
            self.save_meta(id);
            self.request_resume(id);
            self.out.event(Event::SeedingStopped {
                id: TorrentId(id.to_string()),
                reason,
            });
        }
    }

    /// Answer the `add_piece` requests waiting for this piece.
    fn piece_verdict(&mut self, id: &str, piece: u32, v: PieceVerdict) {
        if let Some(waiters) = self.piece_waiters.remove(&(id.to_string(), piece)) {
            for (req, _) in waiters {
                self.out.respond(req, ok(v));
            }
        }
    }

    /// `add_piece` requests with no verdict in time (libtorrent may have dropped the
    /// piece: blocks a peer had already sent are kept, and theirs decide the hash check).
    fn expire_piece_waiters(&mut self, now: Instant) {
        let mut late = Vec::new();
        self.piece_waiters.retain(|_, list| {
            list.retain(|&(req, at)| {
                let keep = now.duration_since(at) < PIECE_VERDICT_WAIT;
                if !keep {
                    late.push(req);
                }
                keep
            });
            !list.is_empty()
        });
        for req in late {
            self.out.respond(req, ok(PieceVerdict::Unknown));
        }
    }

    fn tick(&mut self) {
        let now = Instant::now();
        let status_every = Duration::from_millis(self.settings.status_interval_ms.max(100));
        if now.duration_since(self.last_status) >= status_every {
            self.last_status = now;
            self.ses.pin_mut().post_updates();
        }
        let resume_every = Duration::from_secs(self.settings.resume_save_interval_secs.max(1));
        if now.duration_since(self.last_resume_save) >= resume_every {
            self.last_resume_save = now;
            self.resume_outstanding += self.ses.pin_mut().save_resume_all(true) as usize;
        }
        if now.duration_since(self.last_seed_check) >= Duration::from_secs(10) {
            self.last_seed_check = now;
            self.check_seeding();
        }
        if now.duration_since(self.last_uplink_sample) >= Duration::from_secs(1) {
            self.last_uplink_sample = now;
            self.expire_piece_waiters(now);
            self.count_busy();
            self.sample_uplink(now);
            self.refresh_deadlines();
        }
    }

    /// How long the main loop may wait before `tick` has work to do.
    fn until_next_tick(&self) -> Duration {
        let status_every = Duration::from_millis(self.settings.status_interval_ms.max(100));
        let resume_every = Duration::from_secs(self.settings.resume_save_interval_secs.max(1));
        let next = [
            self.last_status + status_every,
            self.last_resume_save + resume_every,
            self.last_seed_check + Duration::from_secs(10),
            self.last_uplink_sample + Duration::from_secs(1),
        ]
        .into_iter()
        .min()
        .unwrap_or_else(Instant::now);
        next.saturating_duration_since(Instant::now())
    }

    /// One second of the CGNAT check: the port is mapped, nobody has connected in, and a
    /// torrent has peers (so peers know about us and could connect in).
    fn count_busy(&mut self) {
        if self.reach.mapped_at.is_none() || self.reach.incoming {
            return;
        }
        if self.statuses.values().any(|s| s.peers > 0) {
            self.reach.busy_secs += 1;
        }
    }

    /// Watch while downloading (`first_last_pieces_first`): deadlines on the pieces just
    /// ahead of the first missing one, so libtorrent asks whichever peer can deliver each
    /// soonest instead of only taking the next piece in order (docs/SPEED_PLAN.md T-13).
    /// Called every second, so the window moves on as pieces arrive.
    fn refresh_deadlines(&mut self) {
        let due: Vec<(String, u32, i32)> = self
            .statuses
            .iter()
            .filter(|(id, s)| {
                s.state == 3
                    && !s.paused
                    && s.piece_length > 0
                    && self.meta.get(id.as_str()).is_some_and(|m| m.first_last_pieces_first)
            })
            .map(|(id, s)| {
                let (n, step) = stream_window(s.download_rate.max(0) as u64, s.piece_length as u64);
                (id.clone(), n, step)
            })
            .collect();
        for (id, n, step) in due {
            if let Err(e) = self.ses.pin_mut().set_piece_deadlines(&id, n, step) {
                eprintln!("sdm-torrent: piece deadlines for {id}: {e}");
            }
        }
    }

    /// Feed the uplink meter; once it knows the uplink, cap upload below it so a full
    /// uplink stops starving downloads of their acknowledgements.
    ///
    /// Also the "download first" governor: while a torrent downloads, upload follows
    /// download (see `DownloadFirst`), because on variable links (mobile, hotspots) even
    /// a learned-uplink cap still starved downloads.
    fn sample_uplink(&mut self, now: Instant) {
        if !self.settings.upload_auto_cap {
            return;
        }
        let (mut down, mut up, mut downloading) = (0u64, 0u64, false);
        for s in self.statuses.values() {
            down += s.download_rate.max(0) as u64;
            up += s.upload_rate.max(0) as u64;
            // 2 = fetching metadata, 3 = downloading; with peers: a stalled torrent
            // with nobody to download from mustn't hold every upload at the floor.
            downloading |= !s.paused && (s.state == 2 || s.state == 3) && s.peers > 0;
        }
        let t = now.duration_since(self.started).as_secs_f64();
        // Learn the uplink only while nothing downloads (seeding): while downloading, the
        // upload peers ask for is no measure of the line, and on 2026-12-06 it learned
        // ~124 KB/s on a 160 Mbit/s line, capping upload so low that peers stopped sending
        // (docs/SPEED_PLAN.md §0, F-2). While downloading, DownloadFirst alone sets upload.
        if self.settings.measured_uplink.is_none()
            && !downloading
            && let Some(u) = self.uplink.sample(t, up, sdm_torrent::boost::effective_upload_limit(&self.settings))
        {
            self.settings.measured_uplink = Some(u);
        }
        let idle_cap = sdm_torrent::boost::effective_upload_limit(&self.settings);
        if let Some(cap) = self.download_first.sample(down, downloading, self.settings.upload_limit, idle_cap) {
            let kv = to_kv(vec![("upload_rate_limit", Value::Int(cap.min(i32::MAX as u64) as i64))]);
            if let Err(e) = self.ses.pin_mut().apply_settings(&kv) {
                eprintln!("sdm-torrent: upload cap not applied: {e}");
            }
        }
    }

    /// Main loop: until stdin closes or `shutdown` arrives.
    ///
    /// Sleeps on the input channel, which gets request lines from the stdin thread and a
    /// `Wake` from libtorrent whenever alerts wait (`ffi::alerts_waiting`): a request is
    /// answered at once, and an idle engine wakes only when `tick` has work.
    pub fn run(&mut self, rx: &Receiver<Input>) {
        loop {
            loop {
                match rx.try_recv() {
                    Ok(Input::Line(l)) => self.handle_line(&l),
                    Ok(Input::Wake) => {}
                    Ok(Input::Eof) | Err(TryRecvError::Disconnected) => return self.finish(),
                    Err(TryRecvError::Empty) => break,
                }
                if self.shutdown_requested.is_some() {
                    return self.finish();
                }
            }
            match self.ses.pin_mut().pop_alerts(0) {
                Ok(b) => self.on_alerts(b),
                Err(e) => self.out.event(Event::Log {
                    message: format!("alert handling failed: {e}"),
                }),
            }
            self.tick();
            match rx.recv_timeout(self.until_next_tick()) {
                Ok(Input::Line(l)) => self.handle_line(&l),
                Ok(Input::Wake) | Err(RecvTimeoutError::Timeout) => {}
                Ok(Input::Eof) | Err(RecvTimeoutError::Disconnected) => return self.finish(),
            }
            if self.shutdown_requested.is_some() {
                return self.finish();
            }
        }
    }

    /// Save resume data for every changed torrent and the session state, then return.
    fn finish(&mut self) {
        self.resume_outstanding += self.ses.pin_mut().save_resume_all(true) as usize;
        let deadline = Instant::now() + Duration::from_secs(15);
        while self.resume_outstanding > 0 && Instant::now() < deadline {
            match self.ses.pin_mut().pop_alerts(100) {
                Ok(b) => self.on_alerts(b),
                Err(_) => break,
            }
        }
        match self.ses.session_state() {
            Ok(b) => {
                let _ = write_atomic(&self.data_dir.join("session.state"), &b);
            }
            Err(e) => eprintln!("could not save the session state: {e}"),
        }
        for w in std::mem::take(&mut self.resume_waiters) {
            self.out.respond(w, ok(()));
        }
        for (_, list) in std::mem::take(&mut self.piece_waiters) {
            for (req, _) in list {
                self.out.respond(req, ok(PieceVerdict::Unknown));
            }
        }
        if let Some(id) = self.shutdown_requested.take() {
            self.out.respond(id, ok(()));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::stream_window;

    #[test]
    fn stream_window_covers_about_eight_seconds() {
        const KIB: u64 = 1024;
        // 1 MiB/s with 256 KiB pieces: 32 pieces, one every 250 ms.
        assert_eq!(stream_window(1024 * KIB, 256 * KIB), (32, 250));
        // Slow or unknown: at least 4 pieces.
        assert_eq!(stream_window(0, 256 * KIB), (4, 1000));
        assert_eq!(stream_window(16 * KIB, 4096 * KIB), (4, 30_000));
        // Fast: at most 64, and deadlines not closer than 20 ms.
        assert_eq!(stream_window(100 * 1024 * KIB, 64 * KIB), (64, 20));
    }
}
