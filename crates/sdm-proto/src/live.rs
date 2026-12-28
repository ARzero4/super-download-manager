//! Live data for the details pane, the status bar and the tray flyout (UI redesign R4, R7,
//! R8). All of it is kept in the service's memory and costs nothing until a client asks.
//!
//! | Method | Params | Result |
//! |---|---|---|
//! | `speed.history` | `{ id? }` (none = all downloads together) | [`SpeedHistory`] |
//! | `connections` | `{ id }` | `Vec<`[`Connection`]`>` |
//! | `log` | `{ id }` | `Vec<`[`LogEntry`]`>`, oldest first |
//! | `headers` | `{ id }` | [`HeadersInfo`] |
//! | `torrent.peers` | `{ id }` | `Vec<`[`TorrentPeer`]`>` |
//! | `torrent.network` | none | [`TorrentNetwork`] |
//! | `torrent.allow_firewall` | none | [`TorrentNetwork`] (after the Windows prompt) |
//! | `status.bar` | none | [`StatusBar`] |
//! | `speed.set` | [`SpeedLimitChange`] | [`SpeedLimit`] |
//! | `tray.rect` | none | `Option<`[`TrayAnchor`]`>` |
//! | `ui.show_target` | none | [`ShowTarget`] |
//! | `toast.activate` | `{ uri }` | `null` |

use serde::{Deserialize, Serialize};

/// Samples kept per download: five minutes at one per second.
pub const SPEED_SAMPLES: usize = 300;
/// Samples kept for all downloads together: an hour at one per second (14 KB).
pub const TOTAL_SPEED_SAMPLES: usize = 3600;
/// Events kept per download in its log.
pub const LOG_ENTRIES: usize = 64;

/// A speed chart (`speed.history`): one sample per `interval_ms`, oldest first. The last
/// sample is at `end_ms`; a stopped download's chart runs on with zeros up to now.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct SpeedHistory {
    pub interval_ms: u32,
    /// Unix milliseconds of the last sample.
    pub end_ms: i64,
    /// Bytes per second.
    pub samples: Vec<u64>,
}

impl SpeedHistory {
    /// The highest sample (0 when empty).
    pub fn peak(&self) -> u64 {
        self.samples.iter().copied().max().unwrap_or(0)
    }

    /// The mean over the samples (0 when empty).
    pub fn average(&self) -> u64 {
        match self.samples.len() {
            0 => 0,
            n => self.samples.iter().sum::<u64>() / n as u64,
        }
    }
}

/// What one part of a segmented (HTTP/FTP) download is doing.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ConnState {
    /// A connection is filling it now.
    Active,
    /// Not started, or waiting for a free connection.
    Waiting,
    Done,
}

/// One row of the details pane's connection table (`connections`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Connection {
    /// 1-based, in file order.
    pub index: u32,
    /// The server it talks to (the download's host; redirects aren't followed here).
    pub host: String,
    /// Byte range `[start, end)` of the file.
    pub start: u64,
    pub end: u64,
    /// Bytes received up to here (absolute position, `start..=end`).
    pub done: u64,
    /// Bytes/s since the previous `connections` call for this download (0 on the first).
    pub speed: u64,
    pub state: ConnState,
}

/// What kind of thing happened to a download (the Log tab).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LogKind {
    Added,
    Started,
    /// The server answered: size, name, resumable, connections.
    Connected,
    Paused,
    /// Started again after it failed.
    Retried,
    /// Stopped and waiting by itself: kill switch, download quota, disk full, a sign-in or
    /// a fresh link from the browser.
    Waiting,
    /// The address was replaced (an expired link refreshed).
    LinkRefreshed,
    /// The server limited the connections.
    ServerLimit,
    Completed,
    Failed,
    /// An after-download action: extract, move, run, webhook.
    PostProcessing,
    /// Anything else SDM did or noticed for it.
    Info,
}

/// One line of a download's log (`log`). Kept in memory, at most [`LOG_ENTRIES`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LogEntry {
    /// Unix milliseconds.
    pub at: i64,
    pub kind: LogKind,
    pub message: String,
    /// Show it as a problem.
    #[serde(default)]
    pub error: bool,
}

/// Request and response headers of a download (`headers`). The response side is what the
/// server sent when the download started, as kept in its resume state; empty before that
/// and for kinds without one (streams, video pages, torrents).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct HeadersInfo {
    pub request: Vec<(String, String)>,
    pub response: Vec<(String, String)>,
    /// Where the address led after redirects, when known and different.
    pub final_url: Option<String>,
}

/// Whether peers can reach this PC's torrent port (`torrent.network`), for the status line
/// in Settings › Torrents.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct TorrentNetwork {
    /// The torrent engine is running (it starts with the first torrent).
    pub running: bool,
    /// The port the engine listens on.
    pub listen_port: Option<u16>,
    /// Why it couldn't listen (port taken, adapter gone).
    pub listen_error: Option<String>,
    /// "unknown" (not known yet), "reachable" (a peer connected in), "mapped" (the router
    /// forwards the port), "mapped_unreached" (forwarded, but nobody connects in: CGNAT?)
    /// or "not_reachable".
    pub reachability: String,
    /// The router's port when mapped.
    pub external_port: Option<u16>,
    /// "UPnP" or "NAT-PMP" when mapped.
    pub mapped_by: Option<String>,
    /// Windows Firewall for the torrent engine: "allowed", "blocked", "no_rule" (Windows
    /// asks, or blocks quietly), "off" (the firewall is off) or "unknown".
    pub firewall: String,
    pub dht_nodes: u32,
}

/// One connected torrent peer (`torrent.peers`).
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct TorrentPeer {
    /// `ip:port`, or the address of a web seed.
    pub addr: String,
    pub client: String,
    pub utp: bool,
    pub encrypted: bool,
    /// The peer connected to us.
    pub incoming: bool,
    pub seed: bool,
    pub web_seed: bool,
    /// Bytes/s.
    pub download_rate: u64,
    pub upload_rate: u64,
    /// 0.0..=1.0 of the torrent the peer has.
    pub progress: f32,
}

/// The global speed limit (`speed.set`, and part of [`StatusBar`]).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct SpeedLimit {
    /// Bytes/s; 0 = none (`Settings::global_speed_limit`).
    pub limit: u64,
    /// The alternative limit (`Settings::alt_speed_limit`).
    pub alt_limit: u64,
    /// The alternative limit is on (`Settings::alt_speed`).
    pub alt: bool,
    /// What applies now: `alt_limit` when `alt`, else `limit`; 0 = none.
    pub effective: u64,
}

/// `speed.set` params: only the fields given change.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct SpeedLimitChange {
    pub limit: Option<u64>,
    pub alt_limit: Option<u64>,
    pub alt: Option<bool>,
}

/// The download quota, when one is set.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct QuotaState {
    /// Bytes this hour / today, counted since SDM started.
    pub hour_used: u64,
    /// Bytes; 0 = no hourly limit.
    pub hour_limit: u64,
    pub day_used: u64,
    pub day_limit: u64,
    /// Used up: downloads wait for the next hour or day.
    pub held: bool,
}

/// The network adapter downloads are bound to.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct AdapterState {
    /// Its Windows name, e.g. "ProtonVPN".
    pub name: String,
    /// It is connected and downloads go through it.
    pub up: bool,
    pub kill_switch: bool,
    /// It is down and the kill switch holds every download.
    pub holding: bool,
}

/// The web UI / remote control, when it is on.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct RemoteState {
    pub bind: String,
    pub port: u16,
}

/// The start/stop schedule, when it is on.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct ScheduleState {
    /// "HH:MM" local time.
    pub start: String,
    /// "HH:MM", or empty when it never pauses.
    pub stop: String,
    /// Unix milliseconds of the next start / stop (None = no day is ticked).
    pub next_start: Option<i64>,
    pub next_stop: Option<i64>,
}

/// Everything the status bar shows (`status.bar`). Cheap: one pass over the list in
/// memory; the free space is looked up at most every few seconds.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct StatusBar {
    /// Downloads transferring now.
    pub active: usize,
    /// Downloads in the list (History excluded).
    pub total: usize,
    /// Bytes/s, all downloads together.
    pub speed: u64,
    pub speed_limit: SpeedLimit,
    pub quota: Option<QuotaState>,
    pub adapter: Option<AdapterState>,
    pub remote: Option<RemoteState>,
    pub schedule: Option<ScheduleState>,
    pub download_dir: String,
    /// Free bytes on the download folder's drive, if known.
    pub free_space: Option<u64>,
    /// The connection is metered (or over its data limit), when that changes anything.
    pub metered: Option<MeteredState>,
}

/// What Windows says the current internet connection costs.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct NetCost {
    /// Charged by use (a fixed or variable data plan), or roaming.
    pub metered: bool,
    pub roaming: bool,
    pub approaching_limit: bool,
    /// Over the data limit set in Windows (Settings › Network › Data usage).
    pub over_limit: bool,
}

/// The status bar's "metered" item.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct MeteredState {
    pub cost: NetCost,
    /// Downloads are held (paused and waiting).
    pub holding: bool,
    /// New downloads don't start.
    pub no_new: bool,
}

/// A rectangle on screen, in physical pixels.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ScreenRect {
    pub x: i32,
    pub y: i32,
    pub width: u32,
    pub height: u32,
}

/// Where the tray icon is (`tray.rect`), so the flyout can sit next to it.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct TrayAnchor {
    /// The icon (`Shell_NotifyIconGetRect`).
    pub icon: ScreenRect,
    /// The work area (screen minus taskbar) of the monitor it is on.
    pub work_area: Option<ScreenRect>,
}

/// Which window the last `ShowWindow` event asked for (`ui.show_target`). A UI with a
/// flyout asks after each `ShowWindow`; one without just shows its main window.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct ShowTarget {
    /// The tray icon was clicked: show the flyout, not the main window.
    pub flyout: bool,
    pub anchor: Option<TrayAnchor>,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn speed_history_stats() {
        let h = SpeedHistory { interval_ms: 1000, end_ms: 0, samples: vec![0, 10, 20, 30] };
        assert_eq!((h.peak(), h.average()), (30, 15));
        assert_eq!((SpeedHistory::default().peak(), SpeedHistory::default().average()), (0, 0));
    }

    #[test]
    fn speed_change_takes_partial_params() {
        let c: SpeedLimitChange = serde_json::from_str(r#"{"alt":true}"#).unwrap();
        assert_eq!(c, SpeedLimitChange { alt: Some(true), ..Default::default() });
        let c: SpeedLimitChange = serde_json::from_str("{}").unwrap();
        assert_eq!(c, SpeedLimitChange::default());
    }

    #[test]
    fn wire_names() {
        let e = LogEntry { at: 1, kind: LogKind::LinkRefreshed, message: "x".into(), error: false };
        assert_eq!(serde_json::to_value(&e).unwrap()["kind"], "link_refreshed");
        assert_eq!(serde_json::to_value(ConnState::Active).unwrap(), "active");
        // Old clients' status bars (no fields) still parse.
        let s: StatusBar = serde_json::from_str("{}").unwrap();
        assert_eq!(s, StatusBar::default());
    }
}
