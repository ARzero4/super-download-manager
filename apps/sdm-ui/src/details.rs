//! The details pane (docs/UI_REDESIGN.md §3.6): which tabs apply to the selection, the tab
//! remembered per kind of download, docking, and the live data of the visible tab.
//!
//! The UI thread decides what to poll ([`target`]); the network thread asks the service for
//! that tab's data about once a second ([`poll`]) and hands the answer back to the `apply_*`
//! functions, which update the tab's models row by row. No model is replaced on a tick, and
//! nothing is polled while nothing is selected or the pane is collapsed or hidden.

use crate::i18n::{n_, tr, trf, trn};
use crate::{App, AppWindow, ConnView, DetailsView as Details, FileView, HeaderView, LogView, PeerView, SegView, SlowView, TrackerView};
use crate::{fmt, segs_to_ui, status_view, sync_rows, with_state, Cmd, State};
use sdm_ipc::{Client, IpcError};
use sdm_proto::live::{ConnState, Connection, HeadersInfo, LogEntry, LogKind, SpeedHistory, TorrentPeer};
use sdm_proto::{DownloadInfo, Segment, Status};
use serde_json::{Value, json};
use slint::{ComponentHandle, Model, SharedString, VecModel};
use std::cell::RefCell;
use std::collections::BTreeMap;
use std::rc::Rc;

/// What the pane is about (`Details.mode`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Mode {
    None = 0,
    One = 1,
    /// A multi-part set's row.
    Set = 2,
    Many = 3,
}

/// The tabs that apply, in the pane's order. `kind` is the download's kind ("http",
/// "torrent", "hls", "media", …); `done`: it has finished.
pub fn tabs_for(mode: Mode, kind: &str, done: bool) -> Vec<&'static str> {
    match mode {
        Mode::None | Mode::Many => vec!["general"],
        Mode::Set => vec!["general", "files"],
        Mode::One => match kind {
            "torrent" => vec!["general", "speed", "files", "peers", "trackers", "log"],
            // A finished download has no segments left and no speed to show.
            "http" if !done => vec!["general", "segments", "speed", "headers", "log"],
            _ if done => vec!["general", "headers", "log"],
            _ => vec!["general", "speed", "headers", "log"],
        },
    }
}

/// Under which name the chosen tab is remembered (`ui.json` "details_tabs").
pub fn kind_key(mode: Mode, kind: &str) -> &'static str {
    match (mode, kind) {
        (Mode::None, _) => "",
        (Mode::Many, _) => "many",
        (Mode::Set, _) => "set",
        (Mode::One, "torrent") => "torrent",
        (Mode::One, "http") => "http",
        (Mode::One, _) => "stream",
    }
}

/// The download and tab the network thread polls.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Target {
    pub id: i64,
    pub tab: String,
    pub torrent: bool,
    pub done: bool,
}

/// What the selection is, worked out from the state (see [`describe`]).
pub struct Selection {
    pub mode: Mode,
    /// The row the pane is about (a set: its first part), or -1.
    pub id: i64,
    pub kind: String,
    pub done: bool,
    /// Several downloads, or a set's parts.
    pub summary: String,
    /// A set's parts, for its Files tab.
    pub parts: Vec<FileView>,
}

/// A torrent's files as the service last sent them, and the user's unsaved choice.
struct TorrentFiles {
    id: i64,
    /// (path, size, done, priority)
    files: Vec<(String, u64, u64, String)>,
    wanted: Vec<bool>,
    changed: bool,
}

struct Pane {
    conns: Rc<VecModel<ConnView>>,
    conn_segs: Rc<VecModel<SegView>>,
    segs: Rc<VecModel<SegView>>,
    peers: Rc<VecModel<PeerView>>,
    trackers: Rc<VecModel<TrackerView>>,
    files: Rc<VecModel<FileView>>,
    request: Rc<VecModel<HeaderView>>,
    response: Rc<VecModel<HeaderView>>,
    log: Rc<VecModel<LogView>>,
    slow: Rc<VecModel<SlowView>>,
    /// Tab chosen per kind of download.
    remembered: BTreeMap<String, String>,
    /// The selection the pane shows: (mode, id); its data is dropped when it changes.
    subject: (Mode, i64),
    kind: &'static str,
    torrent: Option<TorrentFiles>,
    /// The last headers, for the copy buttons.
    headers: HeadersInfo,
}

thread_local! {
    static PANE: RefCell<Option<Pane>> = const { RefCell::new(None) };
}

/// Run `f` on the pane's state; nothing happens for a window without a pane (tests).
fn with_pane<R>(f: impl FnOnce(&mut Pane) -> R) -> Option<R> {
    PANE.with(|p| p.borrow_mut().as_mut().map(f))
}

/// The saved pane layout (`ui.json`).
pub struct Prefs {
    pub dock: i32,
    pub width: u32,
    pub tabs: BTreeMap<String, String>,
}

/// Give the window its pane: persistent models, the saved layout, and the callbacks.
pub fn wire(ui: &AppWindow, prefs: Prefs) {
    let pane = Pane {
        conns: Rc::default(),
        conn_segs: Rc::default(),
        segs: Rc::default(),
        peers: Rc::default(),
        trackers: Rc::default(),
        files: Rc::default(),
        request: Rc::default(),
        response: Rc::default(),
        log: Rc::default(),
        slow: Rc::default(),
        remembered: prefs.tabs,
        subject: (Mode::None, -1),
        kind: "",
        torrent: None,
        headers: HeadersInfo::default(),
    };
    let d = ui.global::<Details>();
    d.set_conns(pane.conns.clone().into());
    d.set_conn_segs(pane.conn_segs.clone().into());
    d.set_peers(pane.peers.clone().into());
    d.set_trackers(pane.trackers.clone().into());
    d.set_files(pane.files.clone().into());
    d.set_request(pane.request.clone().into());
    d.set_response(pane.response.clone().into());
    d.set_log(pane.log.clone().into());
    d.set_slow(pane.slow.clone().into());
    ui.set_selected_segs(pane.segs.clone().into());
    d.set_dock(prefs.dock.clamp(0, 2));
    d.set_right_w(prefs.width.clamp(280, 1200) as f32);
    PANE.with(|p| *p.borrow_mut() = Some(pane));

    d.on_pick({
        let weak = ui.as_weak();
        move |key| {
            if let Some(ui) = weak.upgrade() {
                pick(&ui, &key);
            }
        }
    });
    d.on_set_dock({
        let weak = ui.as_weak();
        move |dock| {
            if let Some(ui) = weak.upgrade() {
                set_dock(&ui, dock);
            }
        }
    });
    d.on_resized({
        let weak = ui.as_weak();
        move || {
            if let Some(ui) = weak.upgrade() {
                crate::save_view(&ui);
            }
        }
    });
    d.on_toggle_file({
        let weak = ui.as_weak();
        move |i| {
            let Some(ui) = weak.upgrade() else { return };
            with_pane(|p| {
                if let Some(t) = p.torrent.as_mut()
                    && let Some(w) = t.wanted.get_mut(i as usize)
                {
                    *w = !*w;
                    t.changed = true;
                }
            });
            show_files(&ui);
        }
    });
    d.on_reset_files({
        let weak = ui.as_weak();
        move || {
            let Some(ui) = weak.upgrade() else { return };
            with_pane(|p| {
                if let Some(t) = p.torrent.as_mut() {
                    t.wanted = t.files.iter().map(|f| f.3 != "skip").collect();
                    t.changed = false;
                }
            });
            show_files(&ui);
        }
    });
    d.on_save_files({
        let weak = ui.as_weak();
        move || {
            let Some(ui) = weak.upgrade() else { return };
            let Some((id, wanted)) = with_pane(|p| p.torrent.as_ref().map(|t| (t.id, t.wanted.clone()))).flatten() else { return };
            if !wanted.iter().any(|w| *w) {
                ui.set_status_text(tr("Choose at least one file").into());
                return;
            }
            with_state(|st| st.send(Cmd::TorrentSetFiles(id, wanted.clone())));
            // Saved: the next answer from the service shows the new choice.
            with_pane(|p| {
                if let Some(t) = p.torrent.as_mut() {
                    for (f, w) in t.files.iter_mut().zip(&wanted) {
                        f.3 = if *w { if f.3 == "skip" { "normal".into() } else { f.3.clone() } } else { "skip".into() };
                    }
                    t.changed = false;
                }
            });
            show_files(&ui);
        }
    });
    d.on_copy_headers({
        let weak = ui.as_weak();
        move |request| {
            let Some(ui) = weak.upgrade() else { return };
            let text = with_pane(|p| {
                let list = if request { &p.headers.request } else { &p.headers.response };
                list.iter().map(|(k, v)| format!("{k}: {v}")).collect::<Vec<_>>().join("\r\n")
            })
            .unwrap_or_default();
            crate::set_clipboard(&text);
            ui.set_status_text(tr("Copied").into());
        }
    });
    d.on_add_sources({
        let weak = ui.as_weak();
        move |text| {
            let Some(ui) = weak.upgrade() else { return };
            let id = ui.get_selected_id() as i64;
            with_state(|st| st.send(crate::Cmd::TorrentAddSources(id, text.to_string())));
        }
    });
    d.on_remove_dead_trackers({
        let weak = ui.as_weak();
        move || {
            let Some(ui) = weak.upgrade() else { return };
            let id = ui.get_selected_id() as i64;
            with_state(|st| st.send(crate::Cmd::TorrentRemoveDeadTrackers(id)));
        }
    });
    d.on_fix({
        let weak = ui.as_weak();
        move |fix| {
            let Some(ui) = weak.upgrade() else { return };
            match fix.as_str() {
                "no-limit" => with_state(|st| {
                    // Kept at once, so a whole-Settings save right after doesn't bring it back.
                    st.settings.global_speed_limit = 0;
                    st.settings.alt_speed = false;
                    st.send(Cmd::SpeedLimitOff);
                }),
                "settings" => {
                    ui.global::<crate::Prefs>().invoke_open_at(2);
                    ui.global::<App>().set_show_settings(true);
                }
                "torrent-settings" => {
                    ui.global::<crate::Prefs>().invoke_open_at(3);
                    ui.global::<App>().set_show_settings(true);
                }
                _ => {}
            }
        }
    });
}

/// The pane layout to save.
pub fn prefs(ui: &AppWindow) -> Prefs {
    let d = ui.global::<Details>();
    Prefs {
        dock: d.get_dock(),
        width: d.get_right_w().round().max(280.0) as u32,
        tabs: with_pane(|p| p.remembered.clone()).unwrap_or_default(),
    }
}

/// A tab was clicked: open it; the open tab collapses the pane (qBittorrent).
fn pick(ui: &AppWindow, key: &str) {
    let d = ui.global::<Details>();
    if !ui.get_show_details() {
        ui.set_show_details(true);
        d.set_tab(key.into());
    } else if d.get_tab() == key {
        ui.set_show_details(false);
    } else {
        d.set_tab(key.into());
        d.set_note(SharedString::new());
    }
    remember(key);
    crate::save_view(ui);
}

fn remember(key: &str) {
    with_pane(|p| {
        if !p.kind.is_empty() {
            p.remembered.insert(p.kind.to_string(), key.to_string());
        }
    });
}

/// Open the pane at `key` (the row menu's "Torrent files").
pub fn show_tab(ui: &AppWindow, key: &str) {
    let d = ui.global::<Details>();
    if d.get_dock() == 2 {
        d.set_dock(0);
    }
    ui.set_show_details(true);
    if d.get_tabs().iter().any(|t| t == key) {
        d.set_tab(key.into());
        d.set_note(SharedString::new());
        remember(key);
    }
    crate::save_view(ui);
}

/// Dock at the bottom (0), on the right (1), or hide the pane (2).
pub fn set_dock(ui: &AppWindow, dock: i32) {
    ui.global::<Details>().set_dock(dock.clamp(0, 2));
    if dock != 2 {
        ui.set_show_details(true);
    }
    crate::save_view(ui);
}

/// Ctrl+I: collapse or open the pane; a hidden pane comes back at the bottom.
pub fn toggle(ui: &AppWindow) {
    if ui.global::<Details>().get_dock() == 2 {
        set_dock(ui, 0);
    } else {
        ui.set_show_details(!ui.get_show_details());
        crate::save_view(ui);
    }
}

// ------------------------------------------------------------------ selection

/// What the selection is, from the state (inside `refresh_selection`).
pub fn describe(st: &State, targets: &[i64]) -> Selection {
    let none = Selection { mode: Mode::None, id: -1, kind: String::new(), done: false, summary: String::new(), parts: Vec::new() };
    if st.selection.is_empty() || targets.is_empty() {
        return none;
    }
    if st.selection.len() == 1
        && let Some(ids) = st.groups.get(&st.primary)
    {
        let parts: Vec<&DownloadInfo> = ids.iter().filter_map(|id| st.find(*id)).collect();
        return Selection {
            mode: Mode::Set,
            id: ids.first().copied().unwrap_or(-1),
            kind: "set".into(),
            done: parts.iter().all(|d| d.status == Status::Completed),
            summary: set_summary(&parts),
            parts: parts.iter().map(|d| part_view(d)).collect(),
        };
    }
    if targets.len() == 1 {
        let Some(d) = st.find(targets[0]) else { return none };
        return Selection { mode: Mode::One, id: d.id, kind: d.kind.clone(), done: d.status == Status::Completed, summary: String::new(), parts: Vec::new() };
    }
    let all: Vec<&DownloadInfo> = targets.iter().filter_map(|id| st.find(*id)).collect();
    Selection { mode: Mode::Many, id: st.primary, kind: String::new(), done: false, summary: many_summary(&all), parts: Vec::new() }
}

/// "3 downloads selected · 7.90 GB · 2 running"
fn many_summary(all: &[&DownloadInfo]) -> String {
    let size: u64 = all.iter().map(|d| d.total.unwrap_or(d.downloaded)).sum();
    let running = all.iter().filter(|d| d.status == Status::Downloading).count();
    let mut s = format!("{} · {}", trn!("{n} download selected", "{n} downloads selected", all.len()), fmt::size(size as f64));
    if running > 0 {
        s += &format!(" · {}", trf!("{} running", running));
    }
    s
}

/// "5 of 12 done · 2 downloading · 5 queued"
fn set_summary(parts: &[&DownloadInfo]) -> String {
    let count = |s: Status| parts.iter().filter(|d| d.status == s).count();
    let mut out = vec![trf!("{} of {} done", count(Status::Completed), parts.len())];
    for (n, text) in [
        (count(Status::Downloading), trf!("{} downloading", count(Status::Downloading))),
        (count(Status::Queued), trf!("{} queued", count(Status::Queued))),
        (count(Status::Paused), trf!("{} paused", count(Status::Paused))),
        (count(Status::Failed), trf!("{} failed", count(Status::Failed))),
    ] {
        if n > 0 {
            out.push(text);
        }
    }
    out.join(" · ")
}

fn part_view(d: &DownloadInfo) -> FileView {
    let progress = match (d.status, d.total) {
        (Status::Completed, _) => 1.0,
        (_, Some(t)) if t > 0 => d.downloaded as f64 / t as f64,
        _ => 0.0,
    };
    FileView {
        name: crate::status::ltr(&d.display_name()).into(),
        size: d.total.map_or_else(|| fmt::DASH.to_string(), |t| fmt::size(t as f64)).into(),
        progress: progress as f32,
        percent: if d.status == Status::Completed { "100%".into() } else { fmt::percent(progress).into() },
        wanted: true,
        info: status_view(d).0.into(),
    }
}

/// The selection changed (or a selected row did): tabs, the remembered tab, summaries.
/// Cheap; runs on every progress update.
pub fn on_selection(ui: &AppWindow, sel: Selection) {
    let d = ui.global::<Details>();
    if d.get_mode() != sel.mode as i32 {
        d.set_mode(sel.mode as i32);
    }
    let tabs = tabs_for(sel.mode, &sel.kind, sel.done);
    let old = d.get_tabs();
    if old.row_count() != tabs.len() || old.iter().zip(&tabs).any(|(a, b)| a != *b) {
        d.set_tabs(Rc::new(VecModel::from(tabs.iter().map(|t| SharedString::from(*t)).collect::<Vec<_>>())).into());
    }
    let kind = kind_key(sel.mode, &sel.kind);
    let subject = (sel.mode, sel.id);
    let (new_subject, new_kind, remembered) = with_pane(|p| {
        let changed = p.subject != subject;
        let kind_changed = p.kind != kind;
        p.subject = subject;
        p.kind = kind;
        (changed, kind_changed, p.remembered.get(kind).cloned())
    })
    .unwrap_or((false, false, None));
    if new_subject {
        clear(ui);
    }
    let tab = d.get_tab();
    let want = if new_kind { remembered.filter(|t| tabs.contains(&t.as_str())).unwrap_or_else(|| "general".into()) } else { tab.to_string() };
    let want = if tabs.contains(&want.as_str()) { want } else { "general".into() };
    if tab != want.as_str() {
        d.set_tab(want.into());
        d.set_note(SharedString::new());
    }
    if d.get_summary() != sel.summary.as_str() {
        d.set_summary(sel.summary.into());
    }
    if sel.mode == Mode::Set {
        d.set_files_checkable(false);
        with_pane(|p| sync_rows(&p.files, sel.parts));
    }
}

/// Drop what the pane shows of the previous selection.
fn clear(ui: &AppWindow) {
    let d = ui.global::<Details>();
    with_pane(|p| {
        p.conns.clear();
        p.conn_segs.clear();
        p.segs.clear();
        p.peers.clear();
        p.trackers.clear();
        p.files.clear();
        p.request.clear();
        p.response.clear();
        p.log.clear();
        p.slow.clear();
        p.torrent = None;
        p.headers = HeadersInfo::default();
    });
    for set in [Details::set_swarm, Details::set_seeding, Details::set_slow_tip, Details::set_chart, Details::set_chart_total, Details::set_chart_top, Details::set_chart_mid, Details::set_speed_now, Details::set_speed_avg, Details::set_speed_peak, Details::set_files_summary, Details::set_final_url, Details::set_note] {
        set(&d, SharedString::new());
    }
    d.set_files_changed(false);
}

/// What to poll now: the visible tab of the one selected download, while the pane is open.
pub fn target(ui: &AppWindow) -> Option<Target> {
    let d = ui.global::<Details>();
    if d.get_dock() == 2 || !ui.get_show_details() || d.get_mode() != Mode::One as i32 {
        return None;
    }
    let row = ui.get_selected_row();
    Some(Target { id: ui.get_selected_id() as i64, tab: d.get_tab().into(), torrent: row.is_torrent, done: row.kind == 3 })
}

// ------------------------------------------------------------------ polling (network thread)

/// Ask the service for the target tab's data and show it.
pub async fn poll(c: &Client, weak: &slint::Weak<AppWindow>, t: Target) {
    let p = json!({ "id": t.id });
    let r: Result<(), IpcError> = async {
        match t.tab.as_str() {
            "general" if t.torrent => {
                let v: Value = c.call("torrent.details", p).await?;
                back(weak, t.clone(), move |ui| apply_torrent(ui, &v));
            }
            "general" if !t.done => {
                let segs: Vec<Segment> = c.call("segments", p).await?;
                back(weak, t.clone(), move |ui| apply_segments(ui, &segs));
            }
            "segments" => {
                let conns: Vec<Connection> = c.call("connections", p).await?;
                back(weak, t.clone(), move |ui| apply_connections(ui, &conns));
            }
            "speed" => {
                let one: SpeedHistory = c.call("speed.history", p).await?;
                let all: SpeedHistory = c.call("speed.history", json!({})).await.unwrap_or_default();
                back(weak, t.clone(), move |ui| apply_speed(ui, &one, &all));
            }
            "files" | "trackers" => {
                let v: Value = c.call("torrent.details", p).await?;
                back(weak, t.clone(), move |ui| apply_torrent(ui, &v));
            }
            "peers" => {
                let peers: Vec<TorrentPeer> = c.call("torrent.peers", p).await?;
                back(weak, t.clone(), move |ui| apply_peers(ui, &peers));
            }
            "headers" => {
                let h: HeadersInfo = c.call("headers", p).await?;
                back(weak, t.clone(), move |ui| apply_headers(ui, h));
            }
            "log" => {
                let log: Vec<LogEntry> = c.call("log", p).await?;
                back(weak, t.clone(), move |ui| apply_log(ui, &log));
            }
            _ => {}
        }
        Ok(())
    }
    .await;
    if let Err(e) = r {
        let msg = e.to_string();
        let tt = t.clone();
        back(weak, tt, move |ui| {
            let d = ui.global::<Details>();
            if d.get_note() != msg.as_str() {
                d.set_note(msg.into());
            }
        });
    }
}

/// Run `f` on the UI thread if the pane still shows `t` (the answer may come after the
/// selection or the tab changed).
fn back(weak: &slint::Weak<AppWindow>, t: Target, f: impl FnOnce(&AppWindow) + Send + 'static) {
    let _ = weak.upgrade_in_event_loop(move |ui| {
        if target(&ui).as_ref() == Some(&t) {
            f(&ui);
        }
    });
}

fn note_ok(d: &Details) {
    if !d.get_note().is_empty() {
        d.set_note(SharedString::new());
    }
}

// ------------------------------------------------------------------ applying answers

/// General: the segment strip.
pub fn apply_segments(ui: &AppWindow, segs: &[Segment]) {
    let total = ui.get_selected_id() as i64;
    let total = with_state(|st| st.find(total).and_then(|d| d.total));
    with_pane(|p| sync_rows(&p.segs, segs_to_ui(segs, total)));
    note_ok(&ui.global::<Details>());
}

/// Segments: the strip and the connection table.
pub fn apply_connections(ui: &AppWindow, conns: &[Connection]) {
    let segs: Vec<Segment> = conns.iter().map(|c| Segment { start: c.start, end: c.end, done: c.done, active: c.state == ConnState::Active }).collect();
    let total = conns.iter().map(|c| c.end).max();
    let rows: Vec<ConnView> = conns
        .iter()
        .map(|c| ConnView {
            index: c.index.to_string().into(),
            host: c.host.clone().into(),
            range: format!("{} – {}", fmt::size(c.start as f64), fmt::size(c.end as f64)).into(),
            done: fmt::size(c.done.saturating_sub(c.start) as f64).into(),
            speed: if c.speed > 0 { fmt::speed(c.speed as f64).into() } else { SharedString::new() },
            state: match c.state {
                ConnState::Active => tr("Receiving"),
                ConnState::Waiting => tr("Waiting"),
                ConnState::Done => tr("Done"),
            }
            .into(),
            active: c.state == ConnState::Active,
        })
        .collect();
    with_pane(|p| {
        sync_rows(&p.conn_segs, segs_to_ui(&segs, total));
        sync_rows(&p.conns, rows);
    });
    note_ok(&ui.global::<Details>());
}

/// Samples shown: the last five minutes.
const SPAN: usize = 300;

/// A round top for the chart above `peak` bytes/s (1, 2, 4, 6, 8 × 10ⁿ of a binary unit).
pub fn chart_top(peak: u64) -> f64 {
    let peak = (peak as f64).max(1.0);
    let mut unit = 1.0;
    while peak / unit >= 1000.0 {
        unit *= 1024.0;
    }
    let v = peak / unit;
    let mut scale = 1.0;
    while scale * 10.0 < v {
        scale *= 10.0;
    }
    let step = [1.0, 2.0, 4.0, 6.0, 8.0, 10.0].into_iter().find(|s| s * scale >= v).unwrap_or(10.0);
    // At least 1 KB/s, so an idle chart doesn't count bytes.
    (step * scale * unit).max(1024.0)
}

/// SVG path data for `samples` (one a second, newest last) in a 300 × 100 box: the newest
/// at the right edge, `top` at the top.
pub fn chart_path(samples: &[u64], top: f64) -> String {
    let take = &samples[samples.len().saturating_sub(SPAN)..];
    let n = take.len();
    let mut s = String::with_capacity(n * 12);
    for (i, v) in take.iter().enumerate() {
        let x = (SPAN - n + i) as f64 * 300.0 / (SPAN - 1) as f64;
        let y = 100.0 - (*v as f64 / top * 100.0).clamp(0.0, 100.0);
        s += &format!("{}{x:.1} {y:.1} ", if i == 0 { 'M' } else { 'L' });
    }
    s.trim_end().to_string()
}

/// Speed: this download's line and the total's, with now / average / peak.
pub fn apply_speed(ui: &AppWindow, one: &SpeedHistory, all: &SpeedHistory) {
    let d = ui.global::<Details>();
    let recent = |h: &SpeedHistory| h.samples[h.samples.len().saturating_sub(SPAN)..].to_vec();
    let (mine, total) = (recent(one), recent(all));
    // The total shares the scale while it doesn't flatten this download's line; when it is
    // more than three times higher, only this download is drawn.
    let (peak, total_peak) = (mine.iter().copied().max().unwrap_or(0), total.iter().copied().max().unwrap_or(0));
    let with_total = total_peak <= peak.saturating_mul(3) || peak == 0;
    let top = chart_top(if with_total { peak.max(total_peak) } else { peak });
    // The average while it was moving: from its first to its last non-zero sample.
    let moving = match (mine.iter().position(|v| *v > 0), mine.iter().rposition(|v| *v > 0)) {
        (Some(a), Some(b)) => &mine[a..=b],
        _ => &mine[..0],
    };
    let avg = if moving.is_empty() { 0 } else { moving.iter().sum::<u64>() / moving.len() as u64 };
    let speed = |v: u64| SharedString::from(if v > 0 { fmt::speed(v as f64) } else { fmt::DASH.to_string() });
    d.set_chart(chart_path(&mine, top).into());
    d.set_chart_total(if with_total { chart_path(&total, top) } else { String::new() }.into());
    d.set_chart_top(fmt::speed(top).into());
    d.set_chart_mid(fmt::speed(top / 2.0).into());
    d.set_speed_now(speed(mine.last().copied().unwrap_or(0)));
    d.set_speed_avg(speed(avg));
    d.set_speed_peak(speed(one.peak()));
    note_ok(&d);
}

/// The ⓘ's tooltip: the reasons, one paragraph each ("" when there are none).
pub fn slow_tip(slow: &[SlowView]) -> String {
    if slow.is_empty() {
        return String::new();
    }
    let mut t = tr("Why it may be slow");
    for r in slow {
        t.push_str("\n\n• ");
        t.push_str(&r.text);
    }
    if slow.iter().any(|r| !r.action.is_empty()) {
        t.push_str("\n\n");
        t.push_str(&tr("Click for fixes."));
    }
    t
}

/// One line for a reason a torrent may be slow (`sdm_torrent::boost::SlowReason`), and the
/// one-click fix SDM can offer for it.
pub fn slow_view(r: &Value) -> SlowView {
    let reason = r.get("reason").and_then(Value::as_str).unwrap_or("");
    let text = match reason {
        "network_blocked" => tr("The VPN kill switch is holding the connection."),
        "not_reachable" => tr("Other peers can't connect to you: your router didn't forward the port. Turn on UPnP in the router, or forward the port yourself."),
        "port_mapping_off" => tr("Port mapping is off, so peers behind routers can't reach you."),
        "no_metadata_peers" => tr("Nobody has shared this magnet link's details yet."),
        "no_seeds" => tr("Nobody has the whole torrent right now; it may not finish."),
        "few_seeds" => {
            let n = r.get("seeds").and_then(Value::as_u64).unwrap_or(0);
            trn!("Only {n} source has the whole torrent.", "Only {n} sources have the whole torrent.", n, n = n)
        }
        "no_peers" => tr("No peers found."),
        "trackers_failing" => tr("The trackers don't answer."),
        "behind_cgnat" => tr("Your router forwards the port, but no peer connects in: your provider may share one address among customers (CGNAT). Only peers you connect to can send."),
        "no_working_tracker" => tr("No tracker answers; peers come from DHT and peer exchange instead."),
        "upload_saturating" => tr("Your upload fills your line, which slows downloads too."),
        "choked_by_peers" => tr("Peers aren't sending much yet; it usually picks up."),
        "disk_bound" => tr("The disk can't keep up."),
        "download_limited" => tr("Your speed limit is the cap."),
        "plain_peers_throttled" => tr("Unencrypted peers are much slower: your provider may be slowing torrents."),
        other => other.replace('_', " "),
    };
    // The limit is removed in one click; the rest open the setting that fixes it.
    let (action, fix) = match reason {
        "download_limited" => (tr("Remove the limit"), "no-limit"),
        "network_blocked" => (tr("Network settings"), "settings"),
        "not_reachable" | "port_mapping_off" => (tr("Port settings"), "torrent-settings"),
        "no_peers" | "trackers_failing" | "no_metadata_peers" | "upload_saturating" | "plain_peers_throttled" => {
            (tr("Torrent settings"), "torrent-settings")
        }
        _ => (String::new(), ""),
    };
    SlowView { text: text.into(), action: action.into(), fix: fix.into() }
}

/// General, Files and Trackers of a torrent: all from `torrent.details`.
pub fn apply_torrent(ui: &AppWindow, v: &Value) {
    let d = ui.global::<Details>();
    let st = &v["status"];
    let (peers, seeds) = (st["peers"].as_u64().unwrap_or(0), st["seeds"].as_u64().unwrap_or(0));
    let ratio = st["ratio"].as_f64().unwrap_or(0.0);
    let swarm = trf!("{} peers · {} seeds · ratio {}", peers, seeds, format!("{ratio:.2}"));
    if d.get_swarm() != swarm.as_str() {
        d.set_swarm(swarm.into());
    }
    let seeding = v["seeding"].as_str().unwrap_or("");
    if d.get_seeding() != seeding {
        d.set_seeding(seeding.into());
    }
    let slow: Vec<SlowView> = v["slow"].as_array().map(|a| a.iter().map(slow_view).collect()).unwrap_or_default();
    let tip = slow_tip(&slow);
    if d.get_slow_tip() != tip.as_str() {
        d.set_slow_tip(tip.into());
    }
    let files: Vec<(String, u64, u64, String)> = st["files"]
        .as_array()
        .map(|a| {
            a.iter()
                .map(|f| (f["path"].as_str().unwrap_or("").to_string(), f["size"].as_u64().unwrap_or(0), f["done"].as_u64().unwrap_or(0), f["priority"].as_str().unwrap_or("normal").to_string()))
                .collect()
        })
        .unwrap_or_default();
    let mut trackers: Vec<TrackerView> = st["trackers"].as_array().map(|a| a.iter().map(tracker_view).collect()).unwrap_or_default();
    sort_trackers(&mut trackers);
    d.set_dead_trackers(trackers.iter().filter(|t| t.dead).count() as i32);
    let id = ui.get_selected_id() as i64;
    with_pane(|p| {
        sync_rows(&p.slow, slow);
        sync_rows(&p.trackers, trackers);
        // Keep a choice the user hasn't saved yet.
        let keep = p.torrent.as_ref().filter(|t| t.id == id && t.changed && t.wanted.len() == files.len()).map(|t| t.wanted.clone());
        let wanted = keep.clone().unwrap_or_else(|| files.iter().map(|f| f.3 != "skip").collect());
        p.torrent = Some(TorrentFiles { id, files, wanted, changed: keep.is_some() });
    });
    d.set_files_checkable(true);
    show_files(ui);
    note_ok(&d);
}

fn tracker_view(t: &Value) -> TrackerView {
    let fails = t["fails"].as_u64().unwrap_or(0);
    let msg = t["message"].as_str().unwrap_or("").to_string();
    let problem = t["problem"].as_str().unwrap_or("none");
    let working = t["working"].as_bool().unwrap_or(false);
    // Only after a couple of tries, like "Remove trackers that don't work".
    let dead = !working && fails >= 2 && matches!(problem, "gone" | "parked" | "refused" | "not_tracker");
    let (status, message) = if t["updating"].as_bool().unwrap_or(false) {
        (tr("Updating…"), msg)
    } else if working {
        (tr("Working"), msg)
    } else if fails == 0 {
        (tr("Not contacted yet"), msg)
    } else {
        match problem {
            "gone" => (tr("Gone"), tr("This address doesn't exist any more.")),
            "parked" => (tr("Parked"), tr("The address points nowhere usable.")),
            "refused" => (tr("Refused"), trf!("The site refuses announces ({}).", msg)),
            "not_tracker" => (tr("Not a tracker"), tr("The address answers, but not as a tracker (a web page?).")),
            "no_answer" => (tr("No answer"), tr("Doesn't answer; it may be down for now.")),
            _ => (tr("Not working"), msg),
        }
    };
    let count = |k: &str| t[k].as_u64().map_or_else(|| fmt::DASH.to_string(), |n| n.to_string());
    TrackerView {
        url: t["url"].as_str().unwrap_or("").into(),
        status: status.into(),
        bad: !working && fails > 0 && !dead,
        dead,
        seeds: count("seeds").into(),
        peers: count("peers").into(),
        message: message.into(),
    }
}

/// Trackers in the tab's order: working, then the rest, those that won't work again last.
fn sort_trackers(v: &mut [TrackerView]) {
    v.sort_by_key(|t| match (t.dead, t.bad) {
        (true, _) => 2,
        (false, true) => 1,
        _ => 0,
    });
}

/// The Files tab from the torrent's files and the current choice.
fn show_files(ui: &AppWindow) {
    let d = ui.global::<Details>();
    let Some((changed, summary)) = with_pane(|p| {
        let t = p.torrent.as_ref()?;
        let cut = common_folder(t.files.iter().map(|f| f.0.as_str()));
        let rows: Vec<FileView> = t
            .files
            .iter()
            .zip(&t.wanted)
            .map(|((path, size, done, prio), w)| {
                let progress = if *size > 0 { *done as f64 / *size as f64 } else { 1.0 };
                FileView {
                    name: crate::status::ltr(&path[cut..]).into(),
                    size: fmt::size(*size as f64).into(),
                    progress: progress as f32,
                    percent: if done >= size { "100%".into() } else { fmt::percent(progress).into() },
                    wanted: *w,
                    info: if !*w {
                        tr("Skip")
                    } else {
                        match prio.as_str() {
                            "high" => tr("High"),
                            "low" => tr("Low"),
                            _ => tr("Normal"),
                        }
                    }
                    .into(),
                }
            })
            .collect();
        let chosen = t.wanted.iter().filter(|w| **w).count();
        let bytes: u64 = t.files.iter().zip(&t.wanted).filter(|(_, w)| **w).map(|(f, _)| f.1).sum();
        let summary = trf!("{} of {} files · {}", chosen, t.files.len(), fmt::size(bytes as f64));
        sync_rows(&p.files, rows);
        Some((t.changed, summary))
    })
    .flatten() else {
        return;
    };
    d.set_files_changed(changed);
    if d.get_files_summary() != summary.as_str() {
        d.set_files_summary(summary.into());
    }
}

/// Length of the folder every path starts with ("debian-13.2.0-amd64-DVD-1/"), which the
/// Files tab leaves out; 0 when they don't share one (or there is one file).
fn common_folder<'a>(mut paths: impl Iterator<Item = &'a str>) -> usize {
    let Some(first) = paths.next() else { return 0 };
    let Some(end) = first.find(['/', '\\']) else { return 0 };
    let dir = &first[..=end];
    let mut any = false;
    for p in paths {
        if !p.starts_with(dir) {
            return 0;
        }
        any = true;
    }
    if any { dir.len() } else { 0 }
}

/// Peers: qBittorrent's columns, trimmed.
pub fn apply_peers(ui: &AppWindow, peers: &[TorrentPeer]) {
    let rows: Vec<PeerView> = peers
        .iter()
        .map(|p| {
            let mut flags = Vec::new();
            if p.web_seed {
                flags.push(tr("Web seed"));
            } else {
                flags.push(if p.utp { "uTP".to_string() } else { "TCP".to_string() });
            }
            if p.encrypted {
                flags.push(tr("Encrypted"));
            }
            if p.incoming {
                flags.push(tr("Incoming"));
            }
            let rate = |v: u64| SharedString::from(if v > 0 { fmt::speed(v as f64) } else { String::new() });
            PeerView {
                addr: p.addr.clone().into(),
                client: p.client.clone().into(),
                flags: flags.join(" · ").into(),
                percent: if p.seed || p.progress >= 1.0 { "100%".into() } else { fmt::percent(p.progress as f64).into() },
                down: rate(p.download_rate),
                up: rate(p.upload_rate),
            }
        })
        .collect();
    with_pane(|p| sync_rows(&p.peers, rows));
    note_ok(&ui.global::<Details>());
}

/// Headers: request and response, and where the address led.
pub fn apply_headers(ui: &AppWindow, h: HeadersInfo) {
    let d = ui.global::<Details>();
    let view = |list: &[(String, String)]| list.iter().map(|(k, v)| HeaderView { name: k.clone().into(), value: v.clone().into() }).collect::<Vec<_>>();
    let final_url = h.final_url.clone().unwrap_or_default();
    with_pane(|p| {
        sync_rows(&p.request, view(&h.request));
        sync_rows(&p.response, view(&h.response));
        p.headers = h;
    });
    if d.get_final_url() != final_url.as_str() {
        d.set_final_url(final_url.into());
    }
    note_ok(&d);
}

fn log_kind(k: LogKind) -> String {
    tr(match k {
        LogKind::Added => n_!("Added"),
        LogKind::Started => n_!("Started"),
        LogKind::Connected => n_!("Connected"),
        LogKind::Paused => n_!("Paused"),
        LogKind::Retried => n_!("Retried"),
        LogKind::Waiting => n_!("Waiting"),
        LogKind::LinkRefreshed => n_!("New address"),
        LogKind::ServerLimit => n_!("Server limit"),
        LogKind::Completed => n_!("Completed"),
        LogKind::Failed => n_!("Failed"),
        LogKind::PostProcessing => n_!("After download"),
        LogKind::Info => n_!("Note"),
    })
}

/// A log time: `14:02:11` today, else `Oct 12 14:02`.
fn log_time(ms: i64) -> String {
    use chrono::TimeZone;
    let Some(t) = chrono::Local.timestamp_millis_opt(ms).single() else { return String::new() };
    if t.date_naive() == chrono::Local::now().date_naive() {
        t.format("%H:%M:%S").to_string()
    } else {
        format!("{} {}", fmt::date(ms), t.format("%H:%M"))
    }
}

/// Log: newest first.
pub fn apply_log(ui: &AppWindow, log: &[LogEntry]) {
    let rows: Vec<LogView> = log
        .iter()
        .rev()
        .map(|e| LogView { time: log_time(e.at).into(), kind: log_kind(e.kind).into(), message: e.message.clone().into(), error: e.error })
        .collect();
    with_pane(|p| sync_rows(&p.log, rows));
    note_ok(&ui.global::<Details>());
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn trackers_in_plain_words_dead_last() {
        let t = |url: &str, working: bool, fails: u64, problem: &str, msg: &str| {
            tracker_view(&serde_json::json!({ "url": url, "working": working, "fails": fails, "problem": problem, "message": msg, "seeds": 5 }))
        };
        let mut v = vec![
            t("udp://gone", false, 11, "gone", "No such host is known"),
            t("udp://slow", false, 11, "no_answer", "timed out"),
            t("udp://ok", true, 0, "none", ""),
            t("http://refused", false, 3, "refused", "403 Forbidden"),
            t("udp://new", false, 1, "gone", "No such host is known"),
        ];
        sort_trackers(&mut v);
        let order: Vec<&str> = v.iter().map(|t| t.url.as_str()).collect();
        assert_eq!(order, ["udp://ok", "udp://slow", "udp://new", "udp://gone", "http://refused"]);
        assert!(v[3].dead && !v[3].bad && v[3].status == "Gone");
        assert!(v[4].message.contains("403 Forbidden"));
        assert!(v[1].bad && !v[1].dead, "a timeout may heal");
        assert!(!v[2].dead, "one failure isn't enough");
    }

    #[test]
    fn tabs_follow_the_selection() {
        assert_eq!(tabs_for(Mode::None, "", false), ["general"]);
        assert_eq!(tabs_for(Mode::Many, "http", false), ["general"]);
        assert_eq!(tabs_for(Mode::Set, "set", false), ["general", "files"]);
        assert_eq!(tabs_for(Mode::One, "http", false), ["general", "segments", "speed", "headers", "log"]);
        // Finished: no segments.
        assert_eq!(tabs_for(Mode::One, "http", true), ["general", "headers", "log"], "finished: no segments, no speed");
        assert_eq!(tabs_for(Mode::One, "media", true), ["general", "headers", "log"]);
        assert_eq!(tabs_for(Mode::One, "torrent", true), ["general", "speed", "files", "peers", "trackers", "log"], "a torrent seeds");
        assert_eq!(tabs_for(Mode::One, "torrent", false), ["general", "speed", "files", "peers", "trackers", "log"]);
        assert_eq!(tabs_for(Mode::One, "hls", false), ["general", "speed", "headers", "log"]);
        assert_eq!(kind_key(Mode::One, "hls"), "stream");
        assert_eq!(kind_key(Mode::One, "media"), "stream");
        assert_eq!(kind_key(Mode::Set, "http"), "set");
    }

    #[test]
    fn chart_scale_and_path() {
        assert_eq!(chart_top(0), 1024.0);
        assert_eq!(chart_top(900), 1024.0);
        // 12.4 MB/s peaks under 20 MB/s; 3 MB/s under 4 MB/s.
        assert_eq!(chart_top(13_002_342), 20.0 * 1_048_576.0);
        assert_eq!(chart_top(3 * 1_048_576), 4.0 * 1_048_576.0);
        assert_eq!(chart_top(700 * 1024), 800.0 * 1024.0);
        // The newest sample is at the right edge; the top value at the top.
        assert_eq!(chart_path(&[0, 50, 100], 100.0), "M298.0 100.0 L299.0 50.0 L300.0 0.0");
        assert!(chart_path(&[], 1.0).is_empty());
        // Only the last five minutes.
        assert_eq!(chart_path(&vec![1; 3600], 1.0).matches('L').count(), SPAN - 1);
    }

    #[test]
    fn files_leave_out_the_torrents_folder() {
        assert_eq!(common_folder(["d/a.iso", "d/sub/b.txt"].into_iter()), 2);
        assert_eq!(common_folder(["d/a.iso", "e/b.txt"].into_iter()), 0);
        assert_eq!(common_folder(["d/a.iso"].into_iter()), 0);
        assert_eq!(common_folder(["a.iso", "b.iso"].into_iter()), 0);
    }

    #[test]
    fn slow_reasons_offer_only_fixes_sdm_can_apply() {
        let r = slow_view(&json!({ "reason": "download_limited", "limit": 1024 }));
        assert_eq!((r.fix.as_str(), r.action.is_empty()), ("no-limit", false));
        let r = slow_view(&json!({ "reason": "few_seeds", "seeds": 3 }));
        assert_eq!(r.text, "Only 3 sources have the whole torrent.");
        assert!(r.fix.is_empty() && r.action.is_empty());
        // The ⓘ: nothing without reasons; the reasons, and a hint when a fix exists.
        assert_eq!(slow_tip(&[]), "");
        let tip = slow_tip(&[slow_view(&json!({ "reason": "not_reachable" })), slow_view(&json!({ "reason": "choked_by_peers" }))]);
        assert!(tip.starts_with("Why it may be slow") && tip.matches("• ").count() == 2 && tip.ends_with("Click for fixes."), "{tip}");
        assert!(!slow_tip(&[slow_view(&json!({ "reason": "choked_by_peers" }))]).contains("Click"));
        // Port trouble leads to the port settings.
        for reason in ["not_reachable", "port_mapping_off"] {
            let r = slow_view(&json!({ "reason": reason }));
            assert_eq!((r.fix.as_str(), r.action.is_empty()), ("torrent-settings", false), "{reason}");
        }
    }
}
