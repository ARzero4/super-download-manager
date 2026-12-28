//! The status bar's flyouts and sparkline, the InfoBar arbiter, the empty states, and file
//! names shown left to right (docs/UI_REDESIGN.md §3.12–§3.14). Pure functions; `main.rs`
//! feeds them and puts the results on screen.

use crate::fmt;
use crate::i18n::{tr, trf, trn};
use crate::{EmptyView, InfoView, SpeedPreset};

/// Seconds in the status bar's sparkline (one sample a second).
pub const SPARK_SPAN: usize = 120;

/// The speed flyout's presets, in KB/s (0 = no limit); the same as the tray menu's.
pub const PRESETS_KB: [i32; 6] = [0, 512, 1024, 2048, 5120, 10240];

pub fn presets() -> Vec<SpeedPreset> {
    PRESETS_KB.iter().map(|&kb| SpeedPreset { label: preset_label(kb).into(), kb }).collect()
}

/// "No limit", "512 KB/s", "1 MB/s".
pub fn preset_label(kb: i32) -> String {
    match kb {
        0 => tr("No limit"),
        kb if kb >= 1024 && kb % 1024 == 0 => format!("{} MB/s", kb / 1024),
        kb => format!("{kb} KB/s"),
    }
}

/// Path data for the sparkline: the last two minutes, newest at the right edge, in a
/// 120 × 24 box scaled to the peak (1 px clear at the top and bottom for the stroke).
pub fn spark_path(samples: &[u64]) -> String {
    let take = &samples[samples.len().saturating_sub(SPARK_SPAN)..];
    let n = take.len();
    if n == 0 {
        return String::new();
    }
    // At least 64 KB/s at the top, so an idle trickle stays near the floor.
    let top = take.iter().copied().max().unwrap_or(0).max(64 * 1024) as f64;
    let mut s = String::with_capacity(n * 12);
    for (i, v) in take.iter().enumerate() {
        let x = (SPARK_SPAN - n + i) as f64 * 120.0 / (SPARK_SPAN - 1) as f64;
        let y = 23.0 - (*v as f64 / top * 22.0).clamp(0.0, 22.0);
        s += &format!("{}{x:.1} {y:.1} ", if i == 0 { 'M' } else { 'L' });
    }
    s.trim_end().to_string()
}

/// The peak of the last two minutes ("" when nothing moved).
pub fn spark_peak(samples: &[u64]) -> String {
    let peak = samples[samples.len().saturating_sub(SPARK_SPAN)..].iter().copied().max().unwrap_or(0);
    if peak == 0 { String::new() } else { fmt::speed(peak as f64) }
}

// ------------------------------------------------------------------ InfoBar (§3.12)

/// The persistent states that may need the one InfoBar above the table.
#[derive(Debug, Default, Clone, PartialEq)]
pub struct Situation {
    pub connected: bool,
    /// Why not ("Cannot reach the SDM service — retrying…").
    pub disconnected_text: String,
    /// The bound adapter is down and the kill switch holds every download: its name.
    pub holding: Option<String>,
    /// Downloads paused because the disk is full.
    pub disk_full: usize,
    /// Downloads waiting in the queues while every queue is stopped.
    pub stopped_waiting: usize,
}

/// The most severe state wins the InfoBar; the others are counted ("+1 more"). While the
/// service is unreachable, nothing else is known for sure: only that shows.
pub fn info_view(s: &Situation) -> InfoView {
    if !s.connected {
        return InfoView { severity: "error".into(), title: tr("Not connected").into(), message: s.disconnected_text.clone().into(), ..Default::default() };
    }
    let mut all: Vec<InfoView> = Vec::new();
    if let Some(name) = &s.holding {
        all.push(InfoView {
            severity: "error".into(),
            title: tr("Downloads held").into(),
            message: trf!("{} is down. The kill switch holds every download until it is back.", name).into(),
            action: tr("Network settings").into(),
            action_key: "settings:2".into(),
            more: 0,
        });
    }
    if s.disk_full > 0 {
        all.push(InfoView {
            severity: "error".into(),
            title: tr("Disk full").into(),
            message: trn!("{n} download waits for free disk space.", "{n} downloads wait for free disk space.", s.disk_full).into(),
            action: tr("Open folder").into(),
            action_key: "open-download-folder".into(),
            more: 0,
        });
    }
    if s.stopped_waiting > 0 {
        all.push(InfoView {
            severity: "warning".into(),
            title: tr("All queues are stopped").into(),
            message: trn!("{n} download waits until a queue starts.", "{n} downloads wait until a queue starts.", s.stopped_waiting).into(),
            action: tr("Start queues").into(),
            action_key: "start-queues".into(),
            more: 0,
        });
    }
    let more = all.len().saturating_sub(1) as i32;
    match all.into_iter().next() {
        Some(mut v) => {
            v.more = more;
            v
        }
        None => InfoView::default(),
    }
}

// ------------------------------------------------------------------ empty states (§3.14)

/// What the view shows instead of rows.
pub struct EmptyContext<'a> {
    pub filter: &'a str,
    pub search: &'a str,
    /// Downloads in the list (History not counted).
    pub total: usize,
    /// Settings › General: finished downloads move to History after this many days (0 never).
    pub history_days: u32,
    /// The view's name ("Night", "Video") for queues and categories.
    pub view_name: String,
}

pub fn empty_view(c: &EmptyContext) -> EmptyView {
    let e = |title: String, text: String, action: String, key: &str| EmptyView { title: title.into(), text: text.into(), action: action.into(), action_key: key.into() };
    let search = c.search.trim();
    let history = c.filter == "history";
    if !search.is_empty() {
        return if history {
            e(trf!("No finished downloads match “{}”", search), tr("Try another word, or a filter: site:github.com  ext:iso  size:>1GB  after:7d"), String::new(), "")
        } else {
            e(trf!("No downloads match “{}”", search), tr("Try History, or a filter: site:github.com  ext:iso  size:>1GB  after:7d"), tr("Search history"), "search-history")
        };
    }
    match c.filter {
        "history" => {
            let text = if c.history_days > 0 {
                trn!("Finished downloads move here after {n} day (Settings › General).", "Finished downloads move here after {n} days (Settings › General).", c.history_days)
            } else {
                tr("Finished downloads stay in the list (Settings › General).")
            };
            e(tr("History is empty"), text, String::new(), "")
        }
        "all" if c.total == 0 => e(tr("No downloads yet"), tr("Paste a link with Ctrl+V, or download from your browser."), tr("Add download"), "new"),
        "downloading" => e(tr("Nothing is downloading"), String::new(), String::new(), ""),
        "unfinished" => e(tr("Everything is finished"), String::new(), String::new(), ""),
        "completed" => e(tr("Nothing has finished yet"), String::new(), String::new(), ""),
        "failed" => e(tr("No failed downloads"), String::new(), String::new(), ""),
        k if k.starts_with("queue:") || k.starts_with("cat:") => e(trf!("Nothing in {}", c.view_name), String::new(), String::new(), ""),
        _ => e(tr("No downloads here"), String::new(), String::new(), ""),
    }
}

// ------------------------------------------------------------------ file names

/// Wrap a file name so the table draws it left to right whatever script it starts with: a
/// name like "שיר-חדש.mp3" otherwise becomes a right-to-left paragraph and shows as
/// "mp3.שיר-חדש". A left-to-right mark in front sets the paragraph direction (Unicode bidi
/// P2), as Explorer's left-to-right lists do; the Hebrew run itself still reads right to left.
pub fn ltr(name: &str) -> String {
    let rtl = name.chars().any(|c| matches!(c as u32, 0x0590..=0x08FF | 0xFB1D..=0xFDFF | 0xFE70..=0xFEFF | 0x10800..=0x10FFF | 0x1E800..=0x1EFFF));
    if rtl { format!("\u{200E}{name}") } else { name.to_string() }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sparkline_fits_the_box() {
        assert_eq!(spark_path(&[]), "");
        let p = spark_path(&[0, 1 << 20, 2 << 20]);
        // Newest at the right edge, the peak at the top, zero at the floor.
        assert!(p.ends_with("L120.0 1.0"), "{p}");
        assert!(p.starts_with("M118.0 23.0"), "{p}");
        let long: Vec<u64> = (0..500).collect();
        assert_eq!(spark_path(&long).matches(['M', 'L']).count(), SPARK_SPAN);
        assert_eq!(spark_peak(&[0, 0]), "");
        assert_eq!(preset_label(512), "512 KB/s");
        assert_eq!(preset_label(5120), "5 MB/s");
    }

    #[test]
    fn the_most_severe_state_wins_the_infobar() {
        assert_eq!(info_view(&Situation { connected: true, ..Default::default() }).severity, "");
        let all = Situation { connected: true, holding: Some("ProtonVPN".into()), disk_full: 2, stopped_waiting: 4, ..Default::default() };
        let v = info_view(&all);
        assert_eq!((v.severity.as_str(), v.action_key.as_str(), v.more), ("error", "settings:2", 2));
        assert!(v.message.contains("ProtonVPN"));
        let v = info_view(&Situation { holding: None, ..all.clone() });
        assert_eq!((v.title.as_str(), v.more), ("Disk full", 1));
        let v = info_view(&Situation { connected: true, stopped_waiting: 1, ..Default::default() });
        assert_eq!((v.severity.as_str(), v.action_key.as_str(), v.more), ("warning", "start-queues", 0));
        // Disconnected: nothing else is known.
        let v = info_view(&Situation { connected: false, disconnected_text: "retrying".into(), ..all });
        assert_eq!((v.title.as_str(), v.message.as_str(), v.more), ("Not connected", "retrying", 0));
    }

    #[test]
    fn empty_states_per_view() {
        let c = |filter, search, total| EmptyContext { filter, search, total, history_days: 30, view_name: "Night".into() };
        let v = empty_view(&c("all", "", 0));
        assert_eq!((v.title.as_str(), v.action_key.as_str()), ("No downloads yet", "new"));
        assert_eq!(empty_view(&c("downloading", "", 5)).title, "Nothing is downloading");
        let v = empty_view(&c("all", "ubuntu size:>1GB", 5));
        assert_eq!((v.title.as_str(), v.action_key.as_str()), ("No downloads match “ubuntu size:>1GB”", "search-history"));
        let v = empty_view(&c("history", "", 5));
        assert!(v.text.contains("30 days"), "{}", v.text);
        assert_eq!(empty_view(&EmptyContext { history_days: 0, ..c("history", "", 0) }).text, "Finished downloads stay in the list (Settings › General).");
        assert_eq!(empty_view(&c("queue:night", "", 5)).title, "Nothing in Night");
        assert_eq!(empty_view(&c("history", "x", 5)).action, "");
    }

    #[test]
    fn rtl_names_read_left_to_right() {
        assert_eq!(ltr("setup.exe"), "setup.exe");
        assert_eq!(ltr("שיר-חדש.mp3"), "\u{200E}שיר-חדש.mp3");
        assert!(ltr("تقرير-سنوي-2026.pdf").starts_with('\u{200E}'));
        assert_eq!(ltr("東京の夜景 4K.mp4"), "東京の夜景 4K.mp4");
    }
}
