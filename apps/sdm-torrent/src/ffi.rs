//! The cxx bridge to libtorrent (C++ side in `cpp/lt_bridge.cpp`). Plain structs only;
//! all policy is in Rust.

#[cxx::bridge(namespace = "sdm")]
pub mod bridge {
    /// One libtorrent `settings_pack` entry, by libtorrent's own setting name.
    #[derive(Debug, Clone)]
    struct SettingKV {
        name: String,
        /// 0 = int, 1 = bool, 2 = string
        kind: u8,
        int_value: i64,
        str_value: String,
    }

    /// One libtorrent session counter or gauge (`session_stats_metrics()` names).
    struct StatKV {
        name: String,
        value: i64,
    }

    struct IpRangeFfi {
        first: String,
        last: String,
    }

    struct AddParams {
        magnet: String,
        torrent: Vec<u8>,
        /// libtorrent resume data; when set, `magnet`/`torrent` are ignored.
        resume: Vec<u8>,
        /// The id to register the torrent under (restores use the resume file's name).
        id: String,
        save_path: String,
        paused: bool,
        sequential: bool,
        disable_pex: bool,
        file_priorities: Vec<u8>,
        web_seeds: Vec<String>,
        /// "ip:port" or "[v6]:port"
        peers: Vec<String>,
    }

    struct FileEntryFfi {
        path: String,
        size: i64,
    }

    struct AddResult {
        id: String,
        name: String,
        has_metadata: bool,
        is_private: bool,
        files: Vec<FileEntryFfi>,
    }

    struct FileStatusFfi {
        path: String,
        size: i64,
        done: i64,
        priority: u8,
    }

    struct StatusFfi {
        id: String,
        name: String,
        /// 0 checking_resume, 1 checking_files, 2 downloading_metadata, 3 downloading,
        /// 4 finished, 5 seeding
        state: u8,
        paused: bool,
        has_metadata: bool,
        is_private: bool,
        /// 0 until the metadata is known.
        piece_length: i32,
        save_path: String,
        progress: f32,
        total_wanted: i64,
        total_wanted_done: i64,
        all_time_download: i64,
        all_time_upload: i64,
        download_rate: i32,
        upload_rate: i32,
        peers: i32,
        seeds: i32,
        swarm_seeds: i32,
        swarm_peers: i32,
        connect_candidates: i32,
        /// Time spent finished or seeding (survives restarts).
        seeding_secs: i64,
        active_secs: i64,
        sequential: bool,
        has_incoming: bool,
        is_finished: bool,
        is_seeding: bool,
        error: String,
        files: Vec<FileStatusFfi>,
        web_seeds: Vec<String>,
    }

    struct TrackerFfi {
        url: String,
        tier: u8,
        working: bool,
        updating: bool,
        fails: u32,
        message: String,
        seeds: i32,
        peers: i32,
        /// Why it fails: see `TrackerProblem` (0 = none).
        problem: u8,
    }

    struct PeerFfi {
        addr: String,
        client: String,
        utp: bool,
        encrypted: bool,
        incoming: bool,
        seed: bool,
        web_seed: bool,
        waiting_disk: bool,
        choked_us: bool,
        download_rate: i32,
        upload_rate: i32,
        progress: f32,
    }

    /// `kind` values are the `ALERT_*` constants in `session.rs`.
    struct AlertFfi {
        kind: u8,
        id: String,
        message: String,
        num: i64,
        data: Vec<u8>,
    }

    struct AlertBatch {
        alerts: Vec<AlertFfi>,
        updates: Vec<StatusFfi>,
    }

    struct CreatedFfi {
        id: String,
        bytes: Vec<u8>,
    }

    struct SessionInfoFfi {
        listen_port: u16,
        is_listening: bool,
        dht_nodes: i64,
        download_rate: i64,
        upload_rate: i64,
        torrents: u32,
        paused: bool,
    }

    /// One file of a torrent, padding files included (offsets into the content stream).
    struct PieceFileFfi {
        path: String,
        offset: i64,
        size: i64,
        pad: bool,
    }

    struct PieceLayoutFfi {
        has_metadata: bool,
        piece_length: i64,
        num_pieces: i32,
        total_size: i64,
        name: String,
        files: Vec<PieceFileFfi>,
        web_seeds: Vec<String>,
    }

    struct WantedFfi {
        free: Vec<u32>,
        busy: Vec<u32>,
        finished: bool,
        checking: bool,
    }

    unsafe extern "C++" {
        include!("sdm-torrent-sidecar/cpp/lt_bridge.h");

        type Session;

        fn new_session(state: &[u8], settings: &Vec<SettingKV>) -> Result<UniquePtr<Session>>;
        fn lt_version() -> String;
        fn create_torrent(
            path: &str,
            piece_size: i32,
            trackers: &Vec<String>,
            web_seeds: &Vec<String>,
            is_private: bool,
            comment: &str,
            v1_only: bool,
        ) -> Result<CreatedFfi>;

        fn apply_settings(self: Pin<&mut Session>, settings: &Vec<SettingKV>) -> Result<()>;
        fn set_lan_limited(self: Pin<&mut Session>, limited: bool) -> Result<()>;
        fn set_ip_filter(self: Pin<&mut Session>, blocked: &Vec<IpRangeFfi>) -> Result<()>;
        fn set_network_enabled(self: Pin<&mut Session>, enabled: bool) -> Result<()>;

        fn add_torrent(self: Pin<&mut Session>, p: &AddParams) -> Result<AddResult>;
        fn remove_torrent(self: Pin<&mut Session>, id: &str, delete_files: bool) -> Result<()>;
        fn pause(self: Pin<&mut Session>, id: &str) -> Result<()>;
        fn resume(self: Pin<&mut Session>, id: &str) -> Result<()>;
        fn set_file_priorities(self: Pin<&mut Session>, id: &str, prios: &[u8]) -> Result<()>;
        fn set_sequential(self: Pin<&mut Session>, id: &str, on: bool) -> Result<()>;
        fn prioritize_first_last(self: Pin<&mut Session>, id: &str) -> Result<()>;
        fn set_piece_deadlines(self: Pin<&mut Session>, id: &str, count: u32, step_ms: i32) -> Result<u32>;
        fn clear_piece_deadlines(self: Pin<&mut Session>, id: &str) -> Result<()>;
        fn add_web_seed(self: Pin<&mut Session>, id: &str, url: &str) -> Result<()>;
        fn add_tracker(self: Pin<&mut Session>, id: &str, url: &str, tier: u8) -> Result<()>;
        fn remove_trackers(self: Pin<&mut Session>, id: &str, urls: &Vec<String>) -> Result<u32>;
        fn connect_peer(self: Pin<&mut Session>, id: &str, ip: &str, port: u16) -> Result<()>;
        fn force_recheck(self: Pin<&mut Session>, id: &str) -> Result<()>;
        fn set_save_path(self: Pin<&mut Session>, id: &str, path: &str) -> Result<()>;
        fn flush_cache(self: Pin<&mut Session>, id: &str) -> Result<()>;
        fn force_reannounce(self: Pin<&mut Session>, id: &str) -> Result<()>;
        fn set_pex(self: Pin<&mut Session>, id: &str, enabled: bool) -> Result<()>;

        fn status(self: &Session, id: &str, detail: bool) -> Result<StatusFfi>;
        fn trackers(self: &Session, id: &str) -> Result<Vec<TrackerFfi>>;
        fn readable_ranges(self: &Session, id: &str, file: i32) -> Result<Vec<u64>>;
        fn peers(self: &Session, id: &str) -> Result<Vec<PeerFfi>>;
        fn ids(self: &Session) -> Vec<String>;
        fn has_torrent(self: &Session, id: &str) -> bool;

        fn post_updates(self: Pin<&mut Session>);
        fn save_resume(self: Pin<&mut Session>, id: &str, only_if_needed: bool) -> Result<u32>;
        fn save_resume_all(self: Pin<&mut Session>, only_if_needed: bool) -> u32;
        fn pop_alerts(self: Pin<&mut Session>, wait_ms: u32) -> Result<AlertBatch>;
        fn session_state(self: &Session) -> Result<Vec<u8>>;
        fn info(self: &Session) -> SessionInfoFfi;
        /// The latest session counters (posted with each status update).
        fn stats(self: &Session) -> Vec<StatKV>;
        /// Settings by libtorrent name: their values now, or libtorrent's defaults.
        fn get_settings(self: &Session, names: &Vec<String>, defaults: bool) -> Result<Vec<SettingKV>>;

        /// Pieces, files (padding included) and web seeds, for SDM's HTTP engine.
        fn piece_layout(self: &Session, id: &str) -> Result<PieceLayoutFfi>;
        /// Missing wanted pieces: `free` (no peer is downloading them) and `busy`.
        fn wanted_pieces(self: &Session, id: &str, max: u32) -> Result<WantedFfi>;
        /// 0 = queued (verdict as an alert), 1 = not needed, 2 = checking files.
        fn add_piece(self: Pin<&mut Session>, id: &str, piece: u32, data: &[u8]) -> Result<u8>;
    }

    extern "Rust" {
        /// libtorrent has alerts waiting (called on its network thread; must not block).
        fn alerts_waiting();
    }
}

// SAFETY: the session is only ever used from the sidecar's main thread; libtorrent's
// session object is itself thread-safe (it forwards calls to its network thread).
unsafe impl Send for bridge::Session {}

static WAKE: std::sync::OnceLock<std::sync::mpsc::Sender<crate::Input>> = std::sync::OnceLock::new();

/// Where `alerts_waiting` posts [`crate::Input::Wake`]: the engine loop's input channel,
/// so one wait covers both requests and alerts.
pub fn wake_on_alerts(tx: std::sync::mpsc::Sender<crate::Input>) {
    let _ = WAKE.set(tx);
}

fn alerts_waiting() {
    if let Some(tx) = WAKE.get() {
        let _ = tx.send(crate::Input::Wake);
    }
}
