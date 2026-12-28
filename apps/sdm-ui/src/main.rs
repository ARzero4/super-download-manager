//! `sdm-ui` — the Super Download Manager window.
//!
//! A thin client: all state lives in the `sdm` service. The window connects over the
//! per-user pipe (launching the service if needed), mirrors the download list from
//! events, and exits completely when closed so an idle SDM costs only the service.

#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

slint::include_modules!();

mod columns;
mod details;
mod fmt;
mod grab_view;
mod groups;
mod i18n;
mod status;

use i18n::{n_, tr, trf, trn};

use sdm_ipc::{Client, IpcError, connect_or_launch};
use sdm_proto::query::Query;
use sdm_proto::{Queue, SiteProfile, AddRequest, Details, DownloadInfo, Event, PostAction, Rule, RuleActions, RuleMatch, RuleOutcome, Segment, Settings, Status, ToolsStatus};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use slint::{ComponentHandle, Model, SharedString, VecModel};
use std::cell::RefCell;
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet, VecDeque};
use std::rc::Rc;
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use tokio::sync::mpsc;

/// Sidebar categories, in the order of `App.categories` (and its `cat-index`). "Torrents"
/// counts torrent downloads, whatever their file type.
const CATEGORIES: [&str; 8] = ["Video", "Programs", "Compressed", "Documents", "Music", "Images", "General", "Torrents"];
const HEIGHTS: [u32; 6] = [0, 2160, 1440, 1080, 720, 480];
const FINISH: [&str; 4] = ["none", "sleep", "hibernate", "shutdown"];
/// Settings › General "Move finished downloads to History" choices, in days (0 = never).
const HISTORY_DAYS: [u32; 6] = [0, 1, 7, 30, 90, 365];
/// Most History rows shown for one search (newest first).
const HISTORY_LIMIT: u32 = 2000;

#[allow(clippy::large_enum_variant)] // short-lived messages to the network thread
enum Cmd {
    Add(Vec<AddRequest>),
    Pause(Vec<i64>),
    Resume(Vec<i64>),
    Remove(Vec<i64>, bool),
    PauseAll,
    ResumeAll,
    OpenFile(i64),
    OpenFolder(i64),
    SetSettings(Settings),
    /// Change a few settings: `settings.update` with only the changed fields (a patch from
    /// `settings_patch`). A service from before `settings.update` gets the whole settings
    /// with the change (the second field) through `settings.set` instead.
    UpdateSettings(serde_json::Map<String, Value>, Settings),
    Refresh(i64, String),
    /// A held download's answer. `quality`: the key picked in the dialog (read on the UI
    /// thread when the answer was given: the next held download refills the picker).
    Confirm { id: i64, name: String, folder: String, start: bool, dup: Option<&'static str>, quality: Option<String> },
    /// Fill the quality list of the Add dialog for this held download.
    MediaChoices(i64),
    /// The Add dialog's address: check the link (name, size, resumable). With the edit's
    /// sequence number: answers to older edits are dropped.
    Probe(u64, String),
    /// The Add dialog's address is a video page or a stream: list its qualities
    /// (kind "media" for a video page; None: the service tells streams apart).
    MediaChoicesUrl(u64, String, Option<String>),
    Details(i64),
    Hash(i64),
    InstallFfmpeg,
    /// Save the whole rule list; `close_editor` on success.
    SetRules(Vec<Rule>, bool),
    TestRule(Rule, String, String),
    SetQueues(Vec<Queue>),
    MoveToQueue(Vec<i64>, String),
    ImportIdm,
    ImportFile(String),
    BackupExport(String),
    BackupImport(String),
    /// Save all site profiles; `close_editor` on success.
    SetProfiles(Vec<SiteProfile>, bool),
    /// History view: search with this sequence number (older replies are dropped).
    SearchHistory(u64, String),
    HistoryCount,
    ClearHistory,
    /// Open the download pages of these rows in the browser (several: a few at a time).
    OpenPages(Vec<i64>),
    StopPages,
    /// Show these links in the Link Grabber (from the Add dialog).
    GrabOpen(sdm_proto::grab::Grab),
    GrabAdd(sdm_proto::grab::GrabAdd),
    GrabClose(u64),
    /// Site Grabber: crawl from this page.
    GrabCrawl(String, sdm_proto::grab::CrawlOptions),
    /// List a playlist's videos / a Hugging Face model's files in the Link Grabber.
    GrabPlaylist(String),
    GrabModel(String),
    SignIn { host: String, user: String, password: String, remember: bool },
    /// Download in order and play it while it downloads.
    Watch(i64),
    /// Choose a torrent's files (the details pane's Files tab).
    TorrentSetFiles(i64, Vec<bool>),
    /// Trackers / HTTP mirrors pasted for a torrent.
    TorrentAddSources(i64, String),
    /// Trackers tab: remove the trackers that won't work again.
    TorrentRemoveDeadTrackers(i64),
    /// "Recheck files": hash the files again; pieces that fail are downloaded again.
    TorrentRecheck(Vec<i64>),
    /// "Download again": a finished download whose file is gone.
    DownloadAgain(i64),
    /// "Ask trackers for peers now".
    TorrentReannounce(Vec<i64>),
    /// "Copy magnet link": the magnet links of these torrents, to the clipboard.
    TorrentMagnet(Vec<i64>),
    /// "Save .torrent file…": the torrent's file, written here.
    TorrentExport(i64, String),
    /// "Locate files…": the files were moved to this folder; link the row up to them.
    Locate(i64, String),
    /// Settings › Torrents: "Get a fresh list" of public trackers.
    FreshTrackers,
    /// These downloads' own speed limit (None removes it).
    SetLimit(Vec<i64>, Option<u64>),
    /// These torrents' seeding: "settings", "always" or "never".
    TorrentSetSeeding(Vec<i64>, String),
    /// "Why it may be slow" → remove the speed limit.
    SpeedLimitOff,
    /// The status bar's speed flyout.
    SpeedSet(sdm_proto::live::SpeedLimitChange),
    CheckUpdate,
    ApplyUpdate,
    /// Settings › Torrents: refresh the port / firewall status line.
    TorrentNetwork,
    /// Settings › Torrents: let the torrent engine through Windows Firewall (admin prompt).
    TorrentAllowFirewall,
}

impl Cmd {
    /// Commands that write a whole setting (or list) and must reach the service in the
    /// order they were given: the network task runs these one after another, every other
    /// command on its own task.
    fn ordered(&self) -> bool {
        matches!(
            self,
            Cmd::SetSettings(_)
                | Cmd::UpdateSettings(..)
                | Cmd::SpeedSet(_)
                | Cmd::SpeedLimitOff
                | Cmd::SetRules(..)
                | Cmd::SetQueues(_)
                | Cmd::SetProfiles(..)
                | Cmd::BackupImport(_)
        )
    }
}

/// Persisted per-user view preferences.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
struct ViewState {
    filter: String,
    sort_key: String,
    sort_desc: bool,
    /// 0 = follow Windows, 1 = dark, 2 = light.
    theme: i32,
    /// Extra Chinese fallback font; None = automatic (on for Chinese Windows).
    cjk_font: Option<bool>,
    /// The details pane is open (else collapsed to its tab strip).
    show_details: bool,
    /// Details pane: 0 at the bottom, 1 on the right, 2 hidden.
    details_dock: i32,
    /// Its width when docked on the right.
    details_width: u32,
    /// The tab last chosen per kind of download ("http", "torrent", "stream", "set").
    details_tabs: BTreeMap<String, String>,
    /// UI language: "" = follow Windows, "en", or a bundled language code ("de", "pt-BR", …).
    language: String,
    /// Table columns in display order, with widths and visibility (empty: the defaults).
    columns: Vec<columns::ColumnPref>,
    /// Name column width set by dragging its edge; None: it takes the free space.
    name_width: Option<u32>,
    /// Sidebar collapsed to its icon rail (Ctrl+B).
    sidebar_rail: bool,
    sidebar_width: u32,
    details_height: u32,
    /// Sidebar items hidden in Settings › General › Sidebar (keys as in `App.nav-hidden`).
    nav_hidden: Vec<String>,
    /// Where the window was (restored size, physical pixels) and whether it was maximized.
    window: Option<WindowGeom>,
}

/// The window's place: its restored (not maximized) outer position and inner size, in
/// physical pixels, and whether it was maximized.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
struct WindowGeom {
    x: i32,
    y: i32,
    width: u32,
    height: u32,
    maximized: bool,
}

thread_local! {
    /// The window's latest place (kept by the 150 ms timer; saved with the view).
    static WINDOW_GEOM: std::cell::Cell<Option<WindowGeom>> = const { std::cell::Cell::new(None) };
}

/// `g` moved and, if need be, shrunk into `area` (the work area of the monitor nearest to
/// where it was): a window saved on a monitor that's gone, or on a larger one, opens fully on
/// screen. The window's own minimum size still applies after this.
fn fit_window(g: WindowGeom, area: sdm_proto::live::ScreenRect) -> WindowGeom {
    let width = g.width.clamp(1, area.width.max(1));
    let height = g.height.clamp(1, area.height.max(1));
    let x = g.x.clamp(area.x, area.x.saturating_add((area.width - width) as i32));
    let y = g.y.clamp(area.y, area.y.saturating_add((area.height - height) as i32));
    WindowGeom { x, y, width, height, ..g }
}

/// Put the window where it was last time (before it is shown).
fn restore_window(ui: &AppWindow, g: WindowGeom) {
    if g.width == 0 || g.height == 0 {
        return;
    }
    // Kept as is if the monitor can't be asked: a save before the window shows keeps it.
    WINDOW_GEOM.set(Some(g));
    let (cx, cy) = (g.x.saturating_add((g.width / 2) as i32), g.y.saturating_add((g.height / 2) as i32));
    let Some(area) = sdm_platform::screen::physical_coords(|| sdm_platform::screen::work_area_at(cx, cy)) else { return };
    let g = fit_window(g, area);
    WINDOW_GEOM.set(Some(g));
    let w = ui.window();
    w.set_position(slint::PhysicalPosition::new(g.x, g.y));
    w.set_size(slint::PhysicalSize::new(g.width, g.height));
    if g.maximized {
        w.set_maximized(true);
    }
}

/// The window's place now (None before it exists and while minimized). Maximized, it keeps
/// the restored size last seen, so restoring it later brings that size back.
fn window_geom(ui: &AppWindow) -> Option<WindowGeom> {
    use slint::winit_030::WinitWindowAccessor;
    ui.window()
        .with_winit_window(|w| {
            if w.is_minimized() == Some(true) {
                return None;
            }
            let (pos, size) = (w.outer_position().ok()?, w.inner_size());
            if size.width == 0 || size.height == 0 {
                return None;
            }
            if w.is_maximized() {
                let prev = WINDOW_GEOM.get();
                return Some(prev.map_or(WindowGeom { x: pos.x, y: pos.y, width: size.width, height: size.height, maximized: true }, |g| WindowGeom { maximized: true, ..g }));
            }
            Some(WindowGeom { x: pos.x, y: pos.y, width: size.width, height: size.height, maximized: false })
        })
        .flatten()
}

impl Default for ViewState {
    fn default() -> Self {
        Self {
            filter: "all".into(),
            sort_key: "added".into(),
            sort_desc: true,
            theme: 0,
            cjk_font: None,
            show_details: true,
            details_dock: 0,
            details_width: 360,
            details_tabs: BTreeMap::new(),
            language: String::new(),
            columns: Vec::new(),
            name_width: None,
            sidebar_rail: false,
            sidebar_width: 216,
            details_height: 220,
            nav_hidden: Vec::new(),
            window: None,
        }
    }
}

fn view_path() -> std::path::PathBuf {
    sdm_platform::data_dir().join("ui.json")
}

fn load_view() -> ViewState {
    std::fs::read(view_path()).ok().and_then(|b| serde_json::from_slice::<ViewState>(&b).ok()).unwrap_or_default()
}

fn save_view(ui: &AppWindow) {
    // The UI tests drive the real callbacks: leave the user's ui.json alone.
    if cfg!(test) {
        return;
    }
    let st = ui.get_settings();
    let app = ui.global::<App>();
    let pane = details::prefs(ui);
    let v = ViewState {
        filter: ui.get_filter_key().into(),
        sort_key: ui.get_sort_key().into(),
        sort_desc: ui.get_sort_desc(),
        theme: st.theme_index,
        cjk_font: Some(st.cjk_font),
        show_details: ui.get_show_details(),
        details_dock: pane.dock,
        details_width: pane.width,
        details_tabs: pane.tabs,
        // From the state, not the dialog: the settings shown before the service answers are placeholders.
        language: with_state(|st| st.language.clone()),
        columns: with_state(|st| st.columns.clone()),
        name_width: with_state(|st| st.name_width),
        sidebar_rail: app.get_sidebar_rail(),
        sidebar_width: app.get_sidebar_w().round().clamp(180.0, 320.0) as u32,
        details_height: app.get_details_h().round().max(120.0) as u32,
        nav_hidden: app.get_nav_hidden().split(',').filter(|k| !k.is_empty()).map(str::to_string).collect(),
        window: WINDOW_GEOM.get(),
    };
    if let Ok(b) = serde_json::to_vec_pretty(&v) {
        let _ = std::fs::create_dir_all(sdm_platform::data_dir());
        let _ = std::fs::write(view_path(), b);
    }
}

struct State {
    all: BTreeMap<i64, DownloadInfo>,
    visible: Vec<i64>,
    index: HashMap<i64, usize>,
    model: Rc<VecModel<DownloadRow>>,
    settings: Settings,
    selection: BTreeSet<i64>,
    /// What the open remove/delete dialog was opened for: the confirm button acts on these,
    /// not on whatever is selected by the time it is clicked.
    delete_targets: Vec<i64>,
    anchor: Option<i64>,
    primary: i64,
    confirm_queue: VecDeque<i64>,
    confirm_current: Option<i64>,
    /// Existing download the current confirmation duplicates: (id, kind).
    confirm_dup: Option<(i64, i32)>,
    /// "Is this file already on disk?" answers, checked off the UI thread (see `on_disk`).
    disk_seen: HashMap<std::path::PathBuf, DiskSeen>,
    rules: Vec<Rule>,
    profiles: Vec<SiteProfile>,
    queues: Vec<Queue>,
    tools: ToolsStatus,
    theme: i32,
    cjk_font: bool,
    /// Settings › Appearance › Language as stored ("" = follow Windows).
    language: String,
    /// The Chinese fallback font was loaded at startup (it can't be added later).
    cjk_loaded: bool,
    /// Rows of the History view (the latest search result).
    history: BTreeMap<i64, DownloadInfo>,
    history_count: i32,
    /// Sequence number of the latest History search sent.
    history_seq: u64,
    tx: Option<mpsc::UnboundedSender<Cmd>>,
    /// Multi-part sets shown as one row: row id → part ids in order.
    groups: HashMap<i64, Vec<i64>>,
    /// Set key of each set row (to expand/collapse it across rebuilds).
    group_keys: HashMap<i64, String>,
    /// Part id → its set row.
    member_of: HashMap<i64, i64>,
    /// Set key of every download in view as of the last rebuild (None: not a part).
    set_key_of: HashMap<i64, Option<String>>,
    /// Sets the user expanded.
    expanded: HashSet<String>,
    /// The Link Grabber page: every list the service holds open, in the order they came.
    grabs: Vec<grab_view::GrabView>,
    /// Its rows (updated in place: checks arrive in batches while the page is open).
    grab_model: Rc<VecModel<GrabRow>>,
    grab_model_bound: bool,
    /// Type and filter of the page (they apply to every list).
    grab_chip: String,
    grab_filter: String,
    /// Lists SDM reopened itself (after an add, for a new check), by first link: they don't
    /// switch to the page.
    grab_quiet: HashSet<String>,
    /// Folder and queue chosen in the Add dialog, for the list it opens.
    next_grab_folder: Option<String>,
    next_grab_queue: Option<i32>,
    /// The Add dialog: the link being checked, its edit number, and the existing download
    /// it duplicates (id, kind).
    add_url: String,
    add_seq: u64,
    add_dup: Option<(i64, i32)>,
    /// Sites already asked about this session (the sign-in dialog opens once by itself).
    login_prompted: HashSet<String>,
    /// Table columns (order, widths, shown) and the Name width set by hand.
    columns: Vec<columns::ColumnPref>,
    name_width: Option<u32>,
    /// The table's width, and where the columns land in it.
    table_width: u32,
    layout: columns::Layout,
    /// Total speed of the last two minutes, a sample a second (the status bar's sparkline).
    spark: VecDeque<u64>,
    /// The latest `status.bar` (the InfoBar reads the adapter from it).
    last_bar: Option<sdm_proto::live::StatusBar>,
    /// Downloads removed from the list but not yet from the service: Undo can bring them
    /// back for a few seconds.
    hidden: HashSet<i64>,
    /// The action the status bar's Undo would revert, with its message's number.
    undo: Option<(u64, Undo)>,
    note_seq: u64,
}

/// What Undo in the status bar reverts.
#[derive(Debug, Clone, PartialEq)]
enum Undo {
    /// Removed from the list (not sent yet; the rows are only hidden).
    Remove(Vec<i64>),
    /// Moved to another queue: each download's queue before.
    Move(Vec<(i64, String)>),
}

impl State {
    /// A download shown in the current view: the list, or a History search result.
    fn find(&self, id: i64) -> Option<&DownloadInfo> {
        self.all.get(&id).or_else(|| self.history.get(&id))
    }

    /// Download ids behind row ids: a set row stands for all its parts.
    fn expand_ids(&self, ids: impl IntoIterator<Item = i64>) -> Vec<i64> {
        let mut out = BTreeSet::new();
        for id in ids {
            match self.groups.get(&id) {
                Some(parts) => out.extend(parts.iter().copied()),
                None => {
                    out.insert(id);
                }
            }
        }
        out.into_iter().collect()
    }

    /// The row for a set, from its parts' current state.
    fn group_row(&self, gid: i64) -> Option<DownloadRow> {
        let parts: Vec<&DownloadInfo> = self.groups.get(&gid)?.iter().filter_map(|id| self.find(*id)).collect();
        let first = parts.first()?;
        let (key, _, name) = groups::set_of(first)?;
        let mut row = set_row(&parts, &name, self.selection.contains(&gid));
        row.id = gid as i32;
        row.expanded = self.expanded.contains(&key);
        Some(row)
    }

    fn send(&self, c: Cmd) {
        if let Some(tx) = &self.tx {
            let _ = tx.send(c);
        }
    }

    /// Save a whole Settings, and make it the current one at once: a second change made
    /// before the service's SettingsChanged arrives builds on this one instead of undoing it.
    fn send_settings(&mut self, s: Settings) {
        self.settings = s.clone();
        self.send(Cmd::SetSettings(s));
    }

    /// Change a few settings and send only those fields (`settings.update`), so a change made
    /// meanwhile elsewhere (another window, the web UI, a late SettingsChanged) to any other
    /// field isn't written back over. Kept in `settings` at once, as `send_settings` does.
    fn update_settings(&mut self, change: impl FnOnce(&mut Settings)) {
        let mut s = self.settings.clone();
        change(&mut s);
        let patch = settings_patch(&self.settings, &s);
        if patch.is_empty() {
            return;
        }
        self.settings = s.clone();
        self.send(Cmd::UpdateSettings(patch, s));
    }

    /// The status bar's speed change, kept in `settings` too (for the same reason).
    fn send_speed(&mut self, change: sdm_proto::live::SpeedLimitChange) {
        if let Some(l) = change.limit {
            self.settings.global_speed_limit = l;
        }
        if let Some(l) = change.alt_limit {
            self.settings.alt_speed_limit = l;
        }
        if let Some(a) = change.alt {
            self.settings.alt_speed = a;
        }
        self.send(Cmd::SpeedSet(change));
    }
}

impl State {
    /// Empty state for a window showing `model`, with the saved view preferences.
    fn new(model: Rc<VecModel<DownloadRow>>, view: &ViewState, cjk_font: bool, cjk_loaded: bool) -> Self {
        Self {
            all: BTreeMap::new(),
            visible: Vec::new(),
            index: HashMap::new(),
            model,
            settings: Settings::default(),
            selection: BTreeSet::new(),
            delete_targets: Vec::new(),
            anchor: None,
            primary: -1,
            confirm_queue: VecDeque::new(),
            confirm_current: None,
            confirm_dup: None,
            disk_seen: HashMap::new(),
            rules: Vec::new(),
            profiles: Vec::new(),
            queues: Vec::new(),
            tools: ToolsStatus::default(),
            theme: view.theme,
            cjk_font,
            language: view.language.clone(),
            cjk_loaded,
            history: BTreeMap::new(),
            history_count: 0,
            history_seq: 0,
            tx: None,
            groups: HashMap::new(),
            group_keys: HashMap::new(),
            member_of: HashMap::new(),
            set_key_of: HashMap::new(),
            expanded: HashSet::new(),
            grabs: Vec::new(),
            grab_model: Rc::new(VecModel::default()),
            grab_model_bound: false,
            grab_chip: "files".into(),
            grab_filter: String::new(),
            grab_quiet: HashSet::new(),
            next_grab_folder: None,
            next_grab_queue: None,
            add_url: String::new(),
            add_seq: 0,
            add_dup: None,
            login_prompted: HashSet::new(),
            columns: columns::normalize(&view.columns),
            name_width: view.name_width,
            // Until the table reports its width: 1280 minus the sidebar.
            table_width: 1064,
            layout: columns::Layout::default(),
            spark: VecDeque::with_capacity(status::SPARK_SPAN),
            last_bar: None,
            hidden: HashSet::new(),
            undo: None,
            note_seq: 0,
        }
    }
}

thread_local! {
    static STATE: RefCell<Option<State>> = const { RefCell::new(None) };
}

fn with_state<R>(f: impl FnOnce(&mut State) -> R) -> R {
    STATE.with(|s| f(s.borrow_mut().as_mut().expect("state initialised")))
}

// ------------------------------------------------------------------ formatting

/// A size for messages and dialogs (three significant digits, like the table).
fn human(n: f64) -> String {
    fmt::size(n)
}

fn ago(ms: i64) -> String {
    let now = SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_millis() as i64).unwrap_or(0);
    let s = ((now - ms) / 1000).max(0);
    match s {
        0..=59 => tr("just now"),
        60..=3599 => trf!("{} min ago", s / 60),
        3600..=86_399 => trf!("{} h ago", s / 3600),
        _ => trn!("{n} day ago", "{n} days ago", s / 86_400),
    }
}

fn local_time(ms: i64) -> String {
    use chrono::TimeZone;
    chrono::Local.timestamp_millis_opt(ms).single().map(|t| t.format("%Y-%m-%d %H:%M").to_string()).unwrap_or_default()
}

fn host(url: &str) -> String {
    url.split("://").nth(1).and_then(|r| r.split('/').next()).unwrap_or(url).to_string()
}

fn status_text(s: Status) -> String {
    tr(match s {
        Status::Queued => n_!("Queued"),
        Status::Downloading => n_!("Downloading"),
        Status::Paused => n_!("Paused"),
        Status::Completed => n_!("Completed"),
        Status::Failed => n_!("Failed"),
    })
}

/// What the rows need to know beyond the download itself; kept apart from `State` because
/// rows are built while it is borrowed.
#[derive(Default)]
struct RowContext {
    /// Why queued downloads aren't starting ("Waiting for VPN"), from the status bar.
    waiting: Option<String>,
    /// Queue id → name.
    queues: HashMap<String, String>,
    /// Finished downloads whose file is gone ("File moved or deleted"), see
    /// `check_finished_files`. A view state only: nothing is stored.
    missing: HashSet<i64>,
    /// When each row was last checked (a row is checked again at most every 5 s).
    checked: HashMap<i64, std::time::Instant>,
}

thread_local! {
    static ROW_CTX: RefCell<RowContext> = RefCell::new(RowContext::default());
}

/// The short form of an error for the Status column: an HTTP status when there is one
/// ("403 Forbidden"), else the message (the cell elides it; the tooltip has it all).
fn short_error(e: &str) -> &str {
    let bytes = e.as_bytes();
    for (i, w) in e.char_indices() {
        if !w.is_ascii_digit() || (i > 0 && bytes[i - 1] != b' ') {
            continue;
        }
        // Byte slicing only after checking the next 3 bytes are ASCII digits: "Show 01話"
        // or "Lecture 7–8" would otherwise cut a character in half and panic.
        let Some(code) = e.get(i..i + 3).filter(|c| c.bytes().all(|b| b.is_ascii_digit())) else { continue };
        let after = bytes.get(i + 3).copied();
        if code.len() == 3 && code.bytes().all(|b| b.is_ascii_digit()) && (100..=599).contains(&code.parse::<u16>().unwrap_or(0)) && after.is_none_or(|b| b == b' ') {
            return e[i..].split(['(', ';', '\n']).next().unwrap_or(&e[i..]).trim_end_matches(['.', ' ']);
        }
    }
    e
}

#[cfg(test)]
#[test]
fn short_errors_never_split_a_character() {
    assert_eq!(short_error("server said 403 Forbidden (try later)"), "403 Forbidden");
    for e in ["Show 01話.mkv failed", "Lecture 7–8 gone", " 15ГБ", "x 1", "x 12"] {
        assert_eq!(short_error(e), e);
    }
}

/// Status column: (text, full text for the tooltip, tone, glyph, bar tone). Text first;
/// colour and a glyph only where the state needs attention (docs/UI_REDESIGN.md §3.5).
fn status_view(d: &DownloadInfo) -> (String, String, i32, i32, i32) {
    const TEXT: i32 = 0;
    const TEXT2: i32 = 1;
    const TEXT3: i32 = 2;
    const WARNING: i32 = 3;
    const DANGER: i32 = 4;
    // Glyphs
    const CLOCK: i32 = 1;
    const KEY: i32 = 2;
    const GLOBE: i32 = 3;
    const ERROR: i32 = 4;
    // Bar fills
    const RUN: i32 = 0;
    const NEUTRAL: i32 = 1;
    const BAD: i32 = 2;
    const WAIT: i32 = 3;
    let (text, tone, glyph, bar) = match d.status {
        Status::Downloading if d.kind == "torrent" => (trn!("Downloading · {n} peer", "Downloading · {n} peers", d.connections), TEXT, 0, RUN),
        Status::Downloading => (tr("Downloading"), TEXT, 0, RUN),
        // Its drive or share went away (the service's "Waiting for E: (it isn't available)").
        Status::Queued if d.error.as_deref().is_some_and(|e| e.starts_with("Waiting for ")) => {
            let drive = d.error.as_deref().unwrap_or("").trim_start_matches("Waiting for ").split(" (").next().unwrap_or("").to_string();
            (trf!("Waiting for {}", drive), WARNING, CLOCK, WAIT)
        }
        Status::Queued => match ROW_CTX.with(|c| c.borrow().waiting.clone()) {
            Some(why) => (why, WARNING, CLOCK, WAIT),
            None if d.queue != "main" && !d.queue.is_empty() => {
                let name = ROW_CTX.with(|c| c.borrow().queues.get(&d.queue).cloned()).unwrap_or_else(|| d.queue.clone());
                (trf!("Queued ({})", name), TEXT2, 0, NEUTRAL)
            }
            None => (tr("Queued"), TEXT2, 0, NEUTRAL),
        },
        Status::Paused if d.needs_login.is_some() => (tr("Needs sign-in"), WARNING, KEY, WAIT),
        Status::Paused if d.needs_link => (tr("Open page in browser"), WARNING, GLOBE, WAIT),
        Status::Paused if d.error.as_deref().is_some_and(|e| e.contains("disk space")) => (tr("Waiting for disk space"), WARNING, CLOCK, WAIT),
        Status::Paused => (tr("Paused"), TEXT2, 0, NEUTRAL),
        Status::Failed => match d.error.as_deref() {
            Some(e) if !e.trim().is_empty() => (trf!("Error: {}", short_error(e)), DANGER, ERROR, BAD),
            _ => (tr("Error"), DANGER, ERROR, BAD),
        },
        Status::Completed if ROW_CTX.with(|c| c.borrow().missing.contains(&d.id)) => (tr("File moved or deleted"), WARNING, ERROR, NEUTRAL),
        Status::Completed => (tr("Done"), TEXT3, 0, NEUTRAL),
    };
    let tip = match d.error.as_deref().filter(|e| !e.trim().is_empty() && d.status != Status::Completed && d.status != Status::Downloading) {
        Some(e) if !text.ends_with(e) => format!("{text}\n{e}"),
        _ => text.clone(),
    };
    (text, tip, tone, glyph, bar)
}

fn to_row(d: &DownloadInfo, selected: bool) -> DownloadRow {
    let kind = match d.status {
        Status::Queued => 0,
        Status::Downloading => 1,
        Status::Paused => 2,
        Status::Completed => 3,
        Status::Failed => 4,
    };
    let known = d.total.filter(|&t| t > 0);
    let progress = match (d.status, known) {
        (Status::Completed, _) => 1.0,
        (_, Some(t)) => (d.downloaded as f64 / t as f64) as f32,
        (Status::Downloading, _) => -1.0,
        _ => 0.0,
    };
    let done = d.status == Status::Completed;
    let active = d.status == Status::Downloading;
    let subtitle = match d.status {
        Status::Failed => d.error.clone().unwrap_or_else(|| tr("Failed")),
        // Paused by the service for a reason (e.g. disk full): say why.
        Status::Paused if d.error.is_some() => d.error.clone().unwrap_or_default(),
        // A magnet link has no host to show.
        Status::Downloading if d.kind == "torrent" => match d.total {
            Some(t) => trf!("{} of {}", human(d.downloaded as f64), human(t as f64)),
            None => human(d.downloaded as f64),
        },
        Status::Downloading => match d.total {
            Some(t) => trf!("{} of {} · {}", human(d.downloaded as f64), human(t as f64), host(&d.url)),
            None => format!("{} · {}", human(d.downloaded as f64), host(&d.url)),
        },
        _ => match d.kind.as_str() {
            "hls" | "dash" => trf!("Stream · {}", host(&d.url)),
            "torrent" => tr("Torrent"),
            "media" => trf!("Video page · {}", host(&d.url)),
            _ => host(&d.url),
        },
    };
    let (status, status_tip, tone, glyph, bar_tone) = status_view(d);
    let queue_name = ROW_CTX.with(|c| c.borrow().queues.get(&d.queue).cloned()).unwrap_or_else(|| d.queue.clone());
    let name = d.display_name();
    DownloadRow {
        id: d.id as i32,
        icon: icon_kind(&name, &d.category).into(),
        // Display only (the list, the details header, the delete question): a Hebrew or
        // Arabic name still reads left to right, extension last.
        name: status::ltr(&name).into(),
        name_suffix: SharedString::new(),
        size: match (known, done) {
            (Some(t), _) => fmt::size(t as f64),
            (None, true) => fmt::size(d.downloaded as f64),
            (None, false) => fmt::DASH.into(),
        }
        .into(),
        progress,
        percent: match known {
            Some(_) if !done => fmt::percent(progress as f64),
            _ => String::new(),
        }
        .into(),
        speed: if active && d.speed > 0.0 { fmt::speed(d.speed).into() } else { SharedString::new() },
        limit: d.speed_limit.filter(|l| *l > 0).map(|l| fmt::speed(l as f64)).unwrap_or_default().into(),
        eta: if active { d.eta_secs.map(fmt::eta).unwrap_or_else(|| fmt::DASH.into()).into() } else { SharedString::new() },
        status: status.into(),
        status_tip: status_tip.into(),
        tone,
        glyph,
        show_bar: !done,
        bar_tone,
        kind,
        category: d.category.clone().into(),
        subtitle: subtitle.into(),
        url: d.url.clone().into(),
        path: d.file_path.clone().unwrap_or_else(|| d.dest_dir.clone()).into(),
        connections: d.connections as i32,
        resumable: d.resumable || done,
        added: fmt::date(d.created_at).into(),
        downloaded: fmt::size(if done { d.total.unwrap_or(d.downloaded) } else { d.downloaded } as f64).into(),
        conns: if active { d.connections.to_string().into() } else { SharedString::new() },
        queue_name: queue_name.into(),
        host: host(&d.url).into(),
        folder: d.dest_dir.clone().into(),
        completed_on: d.completed_at.map(fmt::date).unwrap_or_default().into(),
        peers: if d.kind == "torrent" && active { d.connections.to_string().into() } else { fmt::DASH.into() },
        selected,
        needs_link: d.needs_link && !done,
        group_size: 0,
        expanded: false,
        child: false,
        needs_login: d.needs_login.is_some() && !done,
        is_torrent: d.kind == "torrent",
        missing: done && ROW_CTX.with(|c| c.borrow().missing.contains(&d.id)),
    }
}

/// Finished rows with their file (or a torrent's folder), for `check_finished_files`.
fn finished_paths<'a>(ds: impl Iterator<Item = &'a DownloadInfo>) -> Vec<(i64, String)> {
    ds.filter(|d| d.status == Status::Completed).filter_map(|d| d.file_path.clone().map(|p| (d.id, p))).collect()
}

/// "File moved or deleted" (docs/FEATURE_PLAN.md F-6.5): whether finished rows' files are
/// still there, checked on a worker thread (a sleeping network drive must not freeze the
/// window): all of them once when SDM connects, and a row again when it is selected or
/// opened. Rows whose answer changed are redrawn.
fn check_finished_files(ui: &AppWindow, rows: Vec<(i64, String)>) {
    let rows: Vec<(i64, String)> = ROW_CTX.with(|c| {
        let mut c = c.borrow_mut();
        let now = std::time::Instant::now();
        let mut due = Vec::new();
        for (id, p) in rows {
            if c.checked.get(&id).is_none_or(|t| now.duration_since(*t) > Duration::from_secs(5)) {
                c.checked.insert(id, now);
                due.push((id, p));
            }
        }
        due
    });
    if rows.is_empty() {
        return;
    }
    let weak = ui.as_weak();
    std::thread::spawn(move || {
        let found: Vec<(i64, bool)> = rows.into_iter().map(|(id, p)| (id, !std::path::Path::new(&p).exists())).collect();
        let _ = slint::invoke_from_event_loop(move || {
            let changed = ROW_CTX.with(|c| {
                let mut c = c.borrow_mut();
                found.into_iter().fold(false, |ch, (id, gone)| ch | if gone { c.missing.insert(id) } else { c.missing.remove(&id) })
            });
            if changed && let Some(ui) = weak.upgrade() {
                rebuild(&ui);
                refresh_selection(&ui);
            }
        });
    });
}

/// The row for a multi-part set: its name, " · 12 parts", the totals, and
/// "Downloading 5/12" (parts done of all).
fn set_row(parts: &[&DownloadInfo], name: &str, selected: bool) -> DownloadRow {
    let summary = groups::summary(parts, name);
    let mut row = to_row(&summary, selected);
    if let Some(p) = groups::progress(parts) {
        row.progress = p;
        if summary.status != Status::Completed {
            row.percent = fmt::percent(p as f64).into();
        }
    }
    let done = parts.iter().filter(|d| d.status == Status::Completed).count();
    row.name = status::ltr(name).into();
    row.name_suffix = format!(" · {}", trn!("{n} part", "{n} parts", parts.len())).into();
    row.group_size = parts.len() as i32;
    if summary.status == Status::Downloading {
        row.status = trf!("Downloading {}/{}", done, parts.len()).into();
        row.status_tip = row.status.clone();
    }
    row
}

/// The table's file-type glyph for a download (`Icons.kind` in theme.slint): "disk" for disk
/// images (.iso, .img), whatever their category; else the category key.
fn icon_kind<'a>(name: &str, category: &'a str) -> &'a str {
    let disk = name.rsplit_once('.').is_some_and(|(_, ext)| ext.eq_ignore_ascii_case("iso") || ext.eq_ignore_ascii_case("img"));
    if disk { "disk" } else { category }
}

/// A `settings.update` patch: the top-level fields of `new` that differ from `old`, with
/// their new values (a whole sub-object when anything in it changed). A field `new` doesn't
/// have becomes null. Empty when nothing changed.
fn settings_patch(old: &Settings, new: &Settings) -> serde_json::Map<String, Value> {
    let as_map = |s: &Settings| match serde_json::to_value(s) {
        Ok(Value::Object(m)) => m,
        _ => serde_json::Map::new(),
    };
    let (old, mut new) = (as_map(old), as_map(new));
    let mut patch = serde_json::Map::new();
    for (k, v) in &old {
        match new.remove(k) {
            Some(n) if n == *v => {}
            Some(n) => {
                patch.insert(k.clone(), n);
            }
            None => {
                patch.insert(k.clone(), Value::Null);
            }
        }
    }
    // Fields only `new` has.
    patch.extend(new);
    patch
}

/// The service doesn't know this method (one from before it was added).
fn method_missing(e: &IpcError) -> bool {
    matches!(e, IpcError::Rpc { code, .. } if *code == sdm_proto::rpc::METHOD_NOT_FOUND)
}

fn percent_of(d: &DownloadInfo) -> String {
    match d.total {
        Some(t) if t > 0 => format!("{:.0}%", d.downloaded as f64 * 100.0 / t as f64),
        _ => human(d.downloaded as f64),
    }
}

// ------------------------------------------------------------------ filtering, sorting, selection

/// The current view's filter: sidebar key plus the parsed search box.
struct Filter {
    key: String,
    query: Query,
}

fn now_ms() -> i64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_millis() as i64).unwrap_or(0)
}

fn current_filter(ui: &AppWindow) -> Filter {
    Filter { key: ui.get_filter_key().to_string(), query: Query::parse(&ui.get_search(), now_ms()) }
}

/// Whether a list download belongs in the current view. History rows come from the
/// service's search instead, so nothing from the list shows there.
fn matches(f: &Filter, d: &DownloadInfo) -> bool {
    let ok = match f.key.as_str() {
        "history" => false,
        "downloading" => d.status.is_active(),
        "unfinished" => d.status != Status::Completed,
        "completed" => d.status == Status::Completed,
        "failed" => d.status == Status::Failed,
        "cat:Torrents" => d.kind == "torrent",
        k if k.starts_with("cat:") => d.category == k[4..],
        k if k.starts_with("queue:") => d.queue == k[6..],
        _ => true,
    };
    ok && f.query.matches(d)
}

thread_local! {
    static SEARCH_TIMER: slint::Timer = slint::Timer::default();
}

/// Ask the service for History rows matching the search box (debounced while typing).
fn request_history(ui: &AppWindow) {
    if ui.get_filter_key() != "history" {
        return;
    }
    let weak = ui.as_weak();
    SEARCH_TIMER.with(|t| {
        t.start(slint::TimerMode::SingleShot, Duration::from_millis(120), move || {
            let Some(ui) = weak.upgrade() else { return };
            let q = ui.get_search().to_string();
            with_state(|st| {
                st.history_seq += 1;
                st.send(Cmd::SearchHistory(st.history_seq, q));
            });
        })
    });
}

fn status_rank(s: Status) -> u8 {
    match s {
        Status::Downloading => 0,
        Status::Queued => 1,
        Status::Paused => 2,
        Status::Failed => 3,
        Status::Completed => 4,
    }
}

fn progress_of(d: &DownloadInfo) -> f64 {
    match (d.status, d.total) {
        (Status::Completed, _) => 1.0,
        (_, Some(t)) if t > 0 => d.downloaded as f64 / t as f64,
        _ => 0.0,
    }
}

/// Seconds left at the current speed; infinite when stalled or unknown.
fn eta_secs(d: &DownloadInfo) -> f64 {
    match d.total {
        Some(t) if d.speed > 0.0 => t.saturating_sub(d.downloaded) as f64 / d.speed,
        _ => f64::INFINITY,
    }
}

fn sort_rows(rows: &mut [&DownloadInfo], key: &str, desc: bool) {
    // Text keys allocate: work them out once per row, not twice per comparison.
    let text: Option<fn(&DownloadInfo) -> String> = match key {
        "name" => Some(|d| d.file_name.as_deref().unwrap_or(&d.url).to_lowercase()),
        "host" => Some(|d| host(&d.url)),
        "folder" => Some(|d| d.dest_dir.to_lowercase()),
        _ => None,
    };
    if let Some(text) = text {
        // (key, id) is unique, so the reversed order is exactly the descending one.
        rows.sort_by_cached_key(|d| (text(d), d.id));
        if desc {
            rows.reverse();
        }
        return;
    }
    rows.sort_by(|a, b| {
        let o = match key {
            "name" => a.file_name.as_deref().unwrap_or(&a.url).to_lowercase().cmp(&b.file_name.as_deref().unwrap_or(&b.url).to_lowercase()),
            "size" => a.total.unwrap_or(0).cmp(&b.total.unwrap_or(0)),
            "progress" => progress_of(a).total_cmp(&progress_of(b)),
            "speed" => a.speed.total_cmp(&b.speed),
            "eta" => eta_secs(a).total_cmp(&eta_secs(b)),
            "status" => status_rank(a.status).cmp(&status_rank(b.status)),
            "downloaded" => a.downloaded.cmp(&b.downloaded),
            "connections" | "peers" => a.connections.cmp(&b.connections),
            "queue" => a.queue.cmp(&b.queue),
            "category" => a.category.cmp(&b.category),
            "host" => host(&a.url).cmp(&host(&b.url)),
            "folder" => a.dest_dir.to_lowercase().cmp(&b.dest_dir.to_lowercase()),
            "completed" => a.completed_at.cmp(&b.completed_at),
            _ => a.created_at.cmp(&b.created_at),
        }
        .then(a.id.cmp(&b.id));
        if desc { o.reverse() } else { o }
    });
}

thread_local! {
    static REBUILD_PENDING: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// Rebuild after the events already waiting are handled: a burst of Added / Removed (a
/// batch of links, clearing a list) rebuilds the table once instead of once per download.
fn rebuild_soon(ui: &AppWindow) {
    if REBUILD_PENDING.replace(true) {
        return;
    }
    let weak = ui.as_weak();
    slint::Timer::single_shot(Duration::ZERO, move || {
        if REBUILD_PENDING.replace(false)
            && let Some(ui) = weak.upgrade()
        {
            rebuild(&ui);
        }
    });
}

fn rebuild(ui: &AppWindow) {
    // Done now: a pending rebuild_soon has nothing left to do.
    REBUILD_PENDING.set(false);
    let (key, desc) = (ui.get_sort_key().to_string(), ui.get_sort_desc());
    with_state(|st| {
        let f = current_filter(ui);
        let mut rows: Vec<&DownloadInfo> = if f.key == "history" {
            st.history.values().collect()
        } else {
            st.all.values().filter(|d| matches(&f, d) && !st.hidden.contains(&d.id)).collect()
        };
        sort_rows(&mut rows, &key, desc);
        // Multi-part sets with at least two parts in view become one row, placed where
        // their first part sorts; expanded sets list their parts under it in order.
        let keys: HashMap<i64, Option<(String, u32, String)>> = rows.iter().map(|d| (d.id, groups::set_of(d))).collect();
        let mut sets: HashMap<String, Vec<&DownloadInfo>> = HashMap::new();
        for d in &rows {
            if let Some(Some((k, ..))) = keys.get(&d.id) {
                sets.entry(k.clone()).or_default().push(d);
            }
        }
        sets.retain(|_, v| v.len() > 1);
        for v in sets.values_mut() {
            v.sort_by_key(|d| keys.get(&d.id).and_then(|s| s.as_ref()).map_or(0, |s| s.1));
        }
        let sel = &st.selection;
        let (mut ids, mut out) = (Vec::new(), Vec::new());
        let (mut grp, mut grp_keys, mut member_of) = (HashMap::new(), HashMap::new(), HashMap::new());
        let mut done = HashSet::new();
        for d in &rows {
            let set = keys.get(&d.id).and_then(|s| s.as_ref()).filter(|s| sets.contains_key(&s.0));
            let Some((k, _, name)) = set else {
                ids.push(d.id);
                out.push(to_row(d, sel.contains(&d.id)));
                continue;
            };
            if !done.insert(k.clone()) {
                continue;
            }
            let parts = &sets[k];
            let gid = groups::group_id(parts[0].id);
            let expanded = st.expanded.contains(k);
            let mut row = set_row(parts, name, sel.contains(&gid));
            row.id = gid as i32;
            row.expanded = expanded;
            ids.push(gid);
            out.push(row);
            for p in parts {
                member_of.insert(p.id, gid);
                if expanded {
                    let mut r = to_row(p, sel.contains(&p.id));
                    r.child = true;
                    ids.push(p.id);
                    out.push(r);
                }
            }
            grp.insert(gid, parts.iter().map(|p| p.id).collect::<Vec<_>>());
            grp_keys.insert(gid, k.clone());
        }
        let set_key_of: HashMap<i64, Option<String>> = keys.into_iter().map(|(id, s)| (id, s.map(|s| s.0))).collect();
        drop(rows);
        st.visible = ids;
        st.index = st.visible.iter().enumerate().map(|(i, &id)| (id, i)).collect();
        st.groups = grp;
        st.group_keys = grp_keys;
        st.member_of = member_of;
        st.set_key_of = set_key_of;
        sync_rows(&st.model, out);
    });
    apply_columns(ui);
    refresh_summary(ui);
    refresh_empty(ui);
}

/// What the table says when the view has no rows (§3.14).
fn refresh_empty(ui: &AppWindow) {
    let filter = ui.get_filter_key().to_string();
    let search = ui.get_search().to_string();
    let app = ui.global::<App>();
    let view_name = if filter.starts_with("queue:") { app.get_queue_title().to_string() } else { app.invoke_cat_label(filter.trim_start_matches("cat:").into()).to_string() };
    let view = with_state(|st| {
        status::empty_view(&status::EmptyContext {
            filter: &filter,
            search: &search,
            total: st.all.len() - st.hidden.len().min(st.all.len()),
            history_days: st.settings.history_after_days,
            view_name,
        })
    });
    if app.get_empty() != view {
        app.set_empty(view);
    }
}

/// Re-apply selection flags to visible rows and the details panel.
fn refresh_selection(ui: &AppWindow) {
    let sel = with_state(|st| {
        // Only rows on screen stay selected: after a filter, search or view change, hidden
        // rows mustn't be paused, moved or deleted along with the visible ones.
        let shown: HashSet<i64> = st.visible.iter().copied().collect();
        st.selection.retain(|id| shown.contains(id));
        if !st.selection.contains(&st.primary) {
            st.primary = st.selection.iter().next().copied().unwrap_or(-1);
        }
        for (i, id) in st.visible.iter().enumerate() {
            if let Some(mut row) = st.model.row_data(i) {
                let want = st.selection.contains(id);
                if row.selected != want {
                    row.selected = want;
                    st.model.set_row_data(i, row);
                }
            }
        }
        let targets = st.expand_ids(st.selection.iter().copied());
        ui.set_selected_count(targets.len() as i32);
        // What Resume / Pause in the command bar act on: the selection, or everything.
        let (mut resume, mut pause) = (false, false);
        let mut look = |d: &DownloadInfo| {
            resume |= matches!(d.status, Status::Paused | Status::Failed);
            pause |= d.status.is_active();
        };
        if targets.is_empty() {
            st.all.values().for_each(&mut look);
        } else {
            targets.iter().filter_map(|id| st.find(*id)).for_each(&mut look);
        }
        let app = ui.global::<App>();
        app.set_can_resume(resume);
        app.set_can_pause(pause);
        app.set_cursor_id(st.primary as i32);
        if let Some(row) = st.groups.contains_key(&st.primary).then(|| st.group_row(st.primary)).flatten() {
            // A set: its first part stands in for "the selected download".
            ui.set_selected_id(st.groups[&st.primary][0] as i32);
            ui.set_selected_row(row);
        } else {
            ui.set_selected_id(st.primary as i32);
            if let Some(d) = st.find(st.primary) {
                ui.set_selected_row(to_row(d, true));
            }
        }
        details::describe(st, &targets)
    });
    let primary = with_state(|st| st.find(st.primary).map(|d| finished_paths(std::iter::once(d))).unwrap_or_default());
    check_finished_files(ui, primary);
    details::on_selection(ui, sel);
}

fn refresh_summary(ui: &AppWindow) {
    refresh_queues(ui);
    with_state(|st| {
        let mut c = Counts { all: 0, downloading: 0, completed: 0, unfinished: 0, failed: 0, history: st.history_count };
        let mut cats = [0i32; CATEGORIES.len()];
        for d in st.all.values().filter(|d| !st.hidden.contains(&d.id)) {
            c.all += 1;
            match d.status {
                Status::Completed => c.completed += 1,
                Status::Failed => c.failed += 1,
                _ => {}
            }
            if d.status.is_active() {
                c.downloading += 1;
            }
            if d.status != Status::Completed {
                c.unfinished += 1;
            }
            if let Some(i) = CATEGORIES.iter().position(|&k| k == d.category) {
                cats[i] += 1;
            }
            if d.kind == "torrent" {
                cats[7] += 1;
            }
        }
        if ui.get_counts() != c {
            ui.set_counts(c);
        }
        let old = ui.get_category_counts();
        if old.row_count() != cats.len() || cats.iter().enumerate().any(|(i, n)| old.row_data(i) != Some(*n)) {
            ui.set_category_counts(Rc::new(VecModel::from(cats.to_vec())).into());
        }
    });
    refresh_info(ui);
    refresh_selection(ui);
}

/// Make the list model show `rows`: rows that stay are updated in place (no reset, so the
/// list keeps its scroll position and its row instances); a very different list is replaced.
fn sync_rows<T: Clone + PartialEq + 'static>(model: &VecModel<T>, rows: Vec<T>) {
    let old = model.row_count();
    if old.abs_diff(rows.len()) > 256 {
        model.set_vec(rows);
        return;
    }
    let new = rows.len();
    for (i, r) in rows.into_iter().enumerate() {
        if i < old {
            if model.row_data(i).as_ref() != Some(&r) {
                model.set_row_data(i, r);
            }
        } else {
            model.push(r);
        }
    }
    if old > new {
        for i in (new..old).rev() {
            model.remove(i);
        }
    }
}

fn row_pressed(ui: &AppWindow, id: i64, ctrl: bool, shift: bool, right: bool) {
    with_state(|st| {
        if right {
            if !st.selection.contains(&id) {
                st.selection = BTreeSet::from([id]);
                st.anchor = Some(id);
            }
        } else if shift {
            let anchor = st.anchor.unwrap_or(id);
            let (a, b) = (st.index.get(&anchor).copied(), st.index.get(&id).copied());
            if let (Some(a), Some(b)) = (a, b) {
                let range: BTreeSet<i64> = st.visible[a.min(b)..=a.max(b)].iter().copied().collect();
                if ctrl {
                    st.selection.extend(range);
                } else {
                    st.selection = range;
                }
            }
        } else if ctrl {
            if !st.selection.remove(&id) {
                st.selection.insert(id);
            }
            st.anchor = Some(id);
        } else {
            st.selection = BTreeSet::from([id]);
            st.anchor = Some(id);
        }
        st.primary = id;
    });
    refresh_selection(ui);
}

/// Arrow keys, Home/End, Page Up/Down in the table: move the cursor (Shift extends the
/// selection). Returns the cursor's row index, or -1 for an empty list.
fn key_nav(ui: &AppWindow, how: &str, shift: bool) -> i32 {
    let target = with_state(|st| {
        let n = st.visible.len();
        if n == 0 {
            return None;
        }
        let cur = st.index.get(&st.primary).copied();
        let page = |p: &str| p.parse::<usize>().unwrap_or(10).max(1);
        let to = match how {
            "up" => cur.map_or(0, |i| i.saturating_sub(1)),
            "down" => cur.map_or(0, |i| (i + 1).min(n - 1)),
            "home" => 0,
            "end" => n - 1,
            h if h.starts_with("page-up:") => cur.map_or(0, |i| i.saturating_sub(page(&h[8..]))),
            h if h.starts_with("page-down:") => cur.map_or(0, |i| (i + page(&h[10..])).min(n - 1)),
            _ => return cur,
        };
        let id = st.visible[to];
        if shift {
            let anchor = st.anchor.or(cur.map(|i| st.visible[i])).unwrap_or(id);
            if let Some(a) = st.index.get(&anchor).copied() {
                st.selection = st.visible[a.min(to)..=a.max(to)].iter().copied().collect();
            }
            st.anchor = Some(anchor);
        } else {
            st.selection = BTreeSet::from([id]);
            st.anchor = Some(id);
        }
        st.primary = id;
        Some(to)
    });
    refresh_selection(ui);
    target.map_or(-1, |i| i as i32)
}

/// Expand or collapse a multi-part set row.
fn toggle_group(ui: &AppWindow, gid: i64) {
    let known = with_state(|st| match st.group_keys.get(&gid).cloned() {
        Some(k) => {
            if !st.expanded.remove(&k) {
                st.expanded.insert(k);
            }
            true
        }
        None => false,
    });
    if known {
        rebuild(ui);
    }
}

/// ← and → on the table: collapse or expand the set under the cursor (← on a part goes to
/// its set and collapses it).
fn expand_set(ui: &AppWindow, expand: bool) {
    let gid = with_state(|st| {
        let gid = if st.groups.contains_key(&st.primary) { st.primary } else { *st.member_of.get(&st.primary)? };
        let open = st.expanded.contains(st.group_keys.get(&gid)?);
        if !expand && st.primary != gid {
            st.selection = BTreeSet::from([gid]);
            st.primary = gid;
            st.anchor = Some(gid);
        }
        (open != expand).then_some(gid)
    });
    match gid {
        Some(gid) => toggle_group(ui, gid),
        None => refresh_selection(ui),
    }
}

// ------------------------------------------------------------------ table columns

/// Lay the columns out for the table's width and hand header and rows the same numbers.
fn apply_columns(ui: &AppWindow) {
    // Completed and History rows never have progress, speed or time left: those views
    // leave the columns out (without changing what's saved).
    let finished_only = matches!(ui.get_filter_key().as_str(), "completed" | "history");
    let (layout, prefs) = with_state(|st| {
        let mut shown = st.columns.clone();
        if finished_only {
            shown.iter_mut().filter(|p| matches!(p.key.as_str(), "progress" | "speed" | "eta")).for_each(|p| p.visible = false);
        }
        st.layout = columns::layout(&shown, st.name_width, st.table_width);
        (st.layout.clone(), st.columns.clone())
    });
    let at = |k: &str| layout.get(k).map_or((0.0, 0.0), |p| (p.x as f32, p.w as f32));
    let (name_x, name_w) = at("name");
    let (size_x, size_w) = at("size");
    let (progress_x, progress_w) = at("progress");
    let (speed_x, speed_w) = at("speed");
    let (eta_x, eta_w) = at("eta");
    let (status_x, status_w) = at("status");
    let (added_x, added_w) = at("added");
    let (downloaded_x, downloaded_w) = at("downloaded");
    let (connections_x, connections_w) = at("connections");
    let (queue_x, queue_w) = at("queue");
    let (category_x, category_w) = at("category");
    let (host_x, host_w) = at("host");
    let (folder_x, folder_w) = at("folder");
    let (completed_x, completed_w) = at("completed");
    let (peers_x, peers_w) = at("peers");
    let cols = ColLayout {
        name_x,
        name_w,
        size_x,
        size_w,
        progress_x,
        progress_w,
        speed_x,
        speed_w,
        eta_x,
        eta_w,
        status_x,
        status_w,
        added_x,
        added_w,
        downloaded_x,
        downloaded_w,
        connections_x,
        connections_w,
        queue_x,
        queue_w,
        category_x,
        category_w,
        host_x,
        host_w,
        folder_x,
        folder_w,
        completed_x,
        completed_w,
        peers_x,
        peers_w,
        total_w: layout.total as f32,
    };
    let app = ui.global::<App>();
    if app.get_cols() != cols {
        app.set_cols(cols);
    }
    let header: Vec<HeaderCell> = layout
        .cols
        .iter()
        .filter_map(|p| {
            let c = columns::column(p.key)?;
            Some(HeaderCell { key: p.key.into(), title: tr(c.title).into(), x: p.x as f32, w: p.w as f32, right: c.right })
        })
        .collect();
    // Same columns: update the cells in place, so a header being dragged keeps its pointer.
    let old = app.get_header();
    if old.row_count() == header.len() {
        for (i, h) in header.into_iter().enumerate() {
            if old.row_data(i).as_ref() != Some(&h) {
                old.set_row_data(i, h);
            }
        }
    } else {
        app.set_header(Rc::new(VecModel::from(header)).into());
    }
    let choices: Vec<ColumnDef> = prefs
        .iter()
        .filter_map(|p| Some(ColumnDef { key: p.key.clone().into(), title: tr(columns::column(&p.key)?.title).into(), visible: p.visible }))
        .collect();
    let old = app.get_column_choices();
    if old.row_count() != choices.len() || choices.iter().enumerate().any(|(i, c)| old.row_data(i).as_ref() != Some(c)) {
        app.set_column_choices(Rc::new(VecModel::from(choices)).into());
    }
}

/// Header and column-chooser callbacks.
fn wire_columns(ui: &AppWindow) {
    let app = ui.global::<App>();
    app.on_table_resized({
        let weak = ui.as_weak();
        move |w| {
            let w = w.round().max(0.0) as u32;
            if w > 0
                && with_state(|st| std::mem::replace(&mut st.table_width, w)) != w
                && let Some(ui) = weak.upgrade()
            {
                apply_columns(&ui);
            }
        }
    });
    app.on_column_resize({
        let weak = ui.as_weak();
        move |key, w| {
            with_state(|st| {
                let (layout, avail) = (st.layout.clone(), st.table_width);
                columns::resize(&mut st.columns, &mut st.name_width, &layout, avail, &key, w);
            });
            if let Some(ui) = weak.upgrade() {
                apply_columns(&ui);
            }
        }
    });
    app.on_column_reset_width({
        let weak = ui.as_weak();
        move |key| {
            with_state(|st| columns::reset_width(&mut st.columns, &mut st.name_width, &key));
            if let Some(ui) = weak.upgrade() {
                apply_columns(&ui);
            }
        }
    });
    let changed = |ui: &AppWindow| {
        apply_columns(ui);
        save_view(ui);
    };
    app.on_column_move({
        let weak = ui.as_weak();
        move |key, x| {
            with_state(|st| {
                let layout = st.layout.clone();
                columns::move_to(&mut st.columns, &layout, &key, x);
            });
            if let Some(ui) = weak.upgrade() {
                changed(&ui);
            }
        }
    });
    app.on_column_toggle({
        let weak = ui.as_weak();
        move |key| {
            with_state(|st| {
                if let Some(p) = st.columns.iter_mut().find(|p| p.key == key.as_str() && p.key != "name") {
                    p.visible = !p.visible;
                }
            });
            if let Some(ui) = weak.upgrade() {
                changed(&ui);
            }
        }
    });
    app.on_columns_reset({
        let weak = ui.as_weak();
        move || {
            with_state(|st| {
                st.columns = columns::defaults();
                st.name_width = None;
            });
            if let Some(ui) = weak.upgrade() {
                changed(&ui);
            }
        }
    });
    app.on_key_nav({
        let weak = ui.as_weak();
        move |how, shift| weak.upgrade().map_or(-1, |ui| key_nav(&ui, &how, shift))
    });
    apply_columns(ui);
}

// ------------------------------------------------------------------ status bar

/// The status bar's items from the service's `status.bar`, and why queued downloads wait.
fn apply_status_bar(ui: &AppWindow, sb: &sdm_proto::live::StatusBar) {
    let kb = |b: u64| (b / 1024).min(i32::MAX as u64) as i32;
    let lim = &sb.speed_limit;
    let mut view = StatusBarView {
        counts: trf!("{active} active · {total} total", active = sb.active, total = sb.total).into(),
        speed: trf!("Down {}", fmt::speed(sb.speed as f64)).into(),
        limit: if lim.effective > 0 { trf!("{} limit", fmt::speed(lim.effective as f64)) } else { tr("no limit") }.into(),
        limited: lim.effective > 0,
        free: sb.free_space.map(|b| trf!("Free {}", fmt::size(b as f64))).unwrap_or_default().into(),
        limit_kb: kb(lim.limit),
        alt_kb: kb(lim.alt_limit),
        alt: lim.alt,
        alt_label: if lim.alt_limit > 0 { fmt::speed(lim.alt_limit as f64) } else { tr("no limit") }.into(),
        ..Default::default()
    };
    let mut waiting = None;
    if let Some(a) = &sb.adapter {
        if a.holding {
            view.adapter = trf!("{} down: downloads held", a.name).into();
            view.adapter_bad = true;
            waiting = Some(trf!("Waiting for {}", a.name));
        } else if a.up {
            view.adapter = trf!("Via {}", a.name).into();
        } else {
            view.adapter = trf!("{} is down", a.name).into();
            view.adapter_bad = true;
        }
        view.adapter_name = a.name.clone().into();
        view.adapter_up = a.up;
        view.kill_switch = a.kill_switch;
        view.holding = a.holding;
    }
    if let Some(mt) = &sb.metered {
        view.metered = if mt.cost.over_limit {
            tr("Over data limit: downloads wait")
        } else if mt.holding {
            tr("Metered: downloads paused")
        } else if mt.no_new {
            tr("Metered: no new downloads")
        } else {
            tr("Metered connection")
        }
        .into();
        view.metered_bad = mt.holding || mt.no_new;
        if mt.holding && waiting.is_none() {
            waiting = Some(tr("Waiting for an unmetered connection"));
        }
    }
    if let Some(q) = &sb.quota {
        let (used, limit) = if q.day_limit > 0 { (q.day_used, q.day_limit) } else { (q.hour_used, q.hour_limit) };
        if limit > 0 {
            view.quota = trf!("Quota {} / {}", fmt::size(used as f64), fmt::size(limit as f64)).into();
        }
        let of = |used: u64, limit: u64| trf!("{used} of {limit}", used = fmt::size(used as f64), limit = fmt::size(limit as f64));
        if q.day_limit > 0 {
            view.quota_day = of(q.day_used, q.day_limit).into();
            view.quota_day_used = (q.day_used as f64 / q.day_limit as f64).min(1.0) as f32;
        }
        if q.hour_limit > 0 {
            view.quota_hour = of(q.hour_used, q.hour_limit).into();
            view.quota_hour_used = (q.hour_used as f64 / q.hour_limit as f64).min(1.0) as f32;
        }
        view.quota_bad = q.held;
        if q.held && waiting.is_none() {
            waiting = Some(tr("Waiting for quota"));
        }
    }
    if let Some(r) = &sb.remote {
        view.remote = tr("Remote on").into();
        view.remote_addr = format!("{}:{}", r.bind, r.port).into();
    }
    if let Some(s) = &sb.schedule {
        // Outside the window: the next start comes before the next stop.
        if let (Some(start), Some(stop)) = (s.next_start, s.next_stop)
            && start < stop
        {
            view.schedule = trf!("Starts {}", s.start).into();
            if waiting.is_none() {
                waiting = Some(trf!("Starts {}", s.start));
            }
        }
        view.schedule_detail = if s.stop.is_empty() {
            trf!("Queued downloads start at {}.", s.start)
        } else {
            trf!("Downloads run from {start} to {stop}; outside those hours they wait.", start = s.start, stop = s.stop)
        }
        .into();
    }
    let app = ui.global::<App>();
    if app.get_bar() != view {
        app.set_bar(view);
    }
    // The sparkline: one sample a second.
    let (spark, peak) = with_state(|st| {
        if st.spark.len() == status::SPARK_SPAN {
            st.spark.pop_front();
        }
        st.spark.push_back(sb.speed);
        st.last_bar = Some(sb.clone());
        let samples: Vec<u64> = st.spark.iter().copied().collect();
        (status::spark_path(&samples), status::spark_peak(&samples))
    });
    app.set_spark(spark.into());
    app.set_spark_peak(peak.into());
    if ROW_CTX.with(|c| std::mem::replace(&mut c.borrow_mut().waiting, waiting.clone())) != waiting {
        rebuild(ui);
    }
    refresh_info(ui);
}

/// The last two minutes of the total speed from the service, when the window connects (then
/// the status bar adds a sample a second).
fn seed_spark(ui: &AppWindow, h: &sdm_proto::live::SpeedHistory) {
    let samples = with_state(|st| {
        st.spark = h.samples[h.samples.len().saturating_sub(status::SPARK_SPAN)..].iter().copied().collect();
        st.spark.iter().copied().collect::<Vec<_>>()
    });
    let app = ui.global::<App>();
    app.set_spark(status::spark_path(&samples).into());
    app.set_spark_peak(status::spark_peak(&samples).into());
}

/// The one InfoBar above the table: the most severe persistent state (§3.12).
fn refresh_info(ui: &AppWindow) {
    let connected = ui.get_connected();
    let text = ui.get_status_text().to_string();
    let situation = with_state(|st| {
        let holding = st.last_bar.as_ref().and_then(|b| b.adapter.as_ref()).filter(|a| a.holding).map(|a| a.name.clone());
        let disk_full = st.all.values().filter(|d| d.status == Status::Paused && d.error.as_deref().is_some_and(|e| e.contains("disk space"))).count();
        let all_stopped = !st.queues.is_empty() && st.queues.iter().all(|q| q.stopped);
        let stopped_waiting = if all_stopped { st.all.values().filter(|d| d.status == Status::Queued).count() } else { 0 };
        status::Situation { connected, disconnected_text: text, holding, disk_full, stopped_waiting }
    });
    let view = status::info_view(&situation);
    let app = ui.global::<App>();
    if app.get_info() != view {
        app.set_info(view);
    }
}

/// The result of an action, in the status bar for five seconds, with Undo when `undo` is
/// given. A new message ends the previous one: its action is then final.
fn show_note(ui: &AppWindow, text: String, undo: Option<Undo>) {
    let seq = with_state(|st| {
        st.note_seq += 1;
        st.note_seq
    });
    commit_undo(ui);
    let app = ui.global::<App>();
    app.set_note_undo(undo.is_some());
    app.set_note(text.into());
    if let Some(u) = undo {
        with_state(|st| st.undo = Some((seq, u)));
    }
    let weak = ui.as_weak();
    slint::Timer::single_shot(Duration::from_secs(5), move || {
        let Some(ui) = weak.upgrade() else { return };
        if with_state(|st| st.note_seq) != seq {
            return;
        }
        commit_undo(&ui);
        let app = ui.global::<App>();
        app.set_note(SharedString::new());
        app.set_note_undo(false);
    });
}

/// Make the pending undoable action final: a removal is sent to the service now.
fn commit_undo(ui: &AppWindow) {
    let pending = with_state(|st| st.undo.take());
    if let Some((_, Undo::Remove(ids))) = pending {
        with_state(|st| st.send(Cmd::Remove(ids, false)));
    }
    ui.global::<App>().set_note_undo(false);
}

/// The status bar's Undo.
fn undo_last(ui: &AppWindow) {
    let Some((_, u)) = with_state(|st| st.undo.take()) else { return };
    match u {
        Undo::Remove(ids) => {
            with_state(|st| {
                for id in &ids {
                    st.hidden.remove(id);
                }
            });
            rebuild(ui);
        }
        Undo::Move(before) => {
            let mut by_queue: BTreeMap<String, Vec<i64>> = BTreeMap::new();
            for (id, q) in before {
                by_queue.entry(q).or_default().push(id);
            }
            with_state(|st| {
                for (q, ids) in by_queue {
                    st.send(Cmd::MoveToQueue(ids, q));
                }
            });
        }
    }
    let app = ui.global::<App>();
    app.set_note_undo(false);
    app.set_note(tr("Undone").into());
    let seq = with_state(|st| {
        st.note_seq += 1;
        st.note_seq
    });
    let weak = ui.as_weak();
    slint::Timer::single_shot(Duration::from_secs(3), move || {
        if let Some(ui) = weak.upgrade()
            && with_state(|st| st.note_seq) == seq
        {
            ui.global::<App>().set_note(SharedString::new());
        }
    });
}

/// Remove downloads from the list with Undo: they leave the view now, and the service when
/// the message goes (or the window closes).
fn remove_with_undo(ui: &AppWindow, ids: Vec<i64>) {
    if ids.is_empty() {
        return;
    }
    let n = ids.len();
    with_state(|st| {
        st.hidden.extend(ids.iter().copied());
        st.selection.retain(|id| !ids.contains(id) && !st.groups.get(id).is_some_and(|p| p.iter().all(|x| ids.contains(x))));
    });
    rebuild(ui);
    show_note(ui, trn!("Removed {n} download from the list", "Removed {n} downloads from the list", n), Some(Undo::Remove(ids)));
}

/// A removal still waiting for its Undo to run out, sent before the process exits.
fn flush_pending_remove() {
    let ids = STATE.with(|s| s.borrow_mut().as_mut().and_then(|st| st.undo.take())).and_then(|(_, u)| match u {
        Undo::Remove(ids) => Some(ids),
        Undo::Move(_) => None,
    });
    let Some(ids) = ids else { return };
    let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().expect("runtime");
    rt.block_on(async {
        if let Ok(c) = Client::connect().await {
            for id in ids {
                let _ = c.call::<Value>("remove", json!({ "id": id, "delete_files": false })).await;
            }
        }
    });
}

/// Native (Win32) context menus follow the app's theme: uxtheme's SetPreferredAppMode
/// (ordinal 135) and FlushMenuThemes (136). Undocumented but stable since Windows 10 1903;
/// without it the menus stay light in dark mode. `theme`: 0 follow Windows, 1 dark, 2 light.
#[cfg(windows)]
fn set_menu_theme(theme: i32) {
    use windows_sys::Win32::System::LibraryLoader::{GetProcAddress, LoadLibraryW};
    type Proc = unsafe extern "system" fn() -> isize;
    let name: Vec<u16> = "uxtheme.dll\0".encode_utf16().collect();
    // SAFETY: uxtheme is a system DLL; the ordinals have had these signatures since 1903
    // (on 1809, 135 takes a BOOL, which a non-zero mode also satisfies).
    unsafe {
        let module = LoadLibraryW(name.as_ptr());
        if module.is_null() {
            return;
        }
        if let Some(f) = GetProcAddress(module, 135usize as *const u8) {
            let set_mode = std::mem::transmute::<Proc, unsafe extern "system" fn(i32) -> i32>(f);
            // 1 = allow dark (follow Windows), 2 = force dark, 3 = force light.
            set_mode(match theme {
                1 => 2,
                2 => 3,
                _ => 1,
            });
        }
        if let Some(f) = GetProcAddress(module, 136usize as *const u8) {
            let flush = std::mem::transmute::<Proc, unsafe extern "system" fn()>(f);
            flush();
        }
    }
}

#[cfg(not(windows))]
fn set_menu_theme(_theme: i32) {}

// ------------------------------------------------------------------ events from the service

fn apply_snapshot(ui: &AppWindow, list: Vec<DownloadInfo>, settings: Settings, tools: ToolsStatus, pending: Vec<DownloadInfo>) {
    with_state(|st| {
        st.all = list.into_iter().map(|d| (d.id, d)).collect();
        st.settings = settings.clone();
        st.tools = tools.clone();
        for p in pending {
            if !st.confirm_queue.contains(&p.id) && st.confirm_current != Some(p.id) {
                st.confirm_queue.push_back(p.id);
            }
        }
    });
    ui.set_settings(with_state(|st| settings_to_ui(&settings, st.theme, st.cjk_font, &st.language)));
    set_tools(ui, &tools);
    if !ui.get_connected() {
        // The "Connecting…" / "reconnecting" message has done its job.
        ui.set_status_text(SharedString::new());
    }
    ui.set_connected(true);
    rebuild(ui);
    show_next_confirm(ui);
}

fn set_tools(ui: &AppWindow, t: &ToolsStatus) {
    ui.set_tools_text(tools_text(t).into());
    ui.set_ffmpeg_missing(t.ffmpeg.is_none() && cfg!(windows));
}

fn apply_event(ui: &AppWindow, e: Event) {
    match e {
        Event::Added { download } => {
            let id = download.id;
            // A new download is selected, except while a dialog is open for the current
            // selection (the dialog keeps its own targets; the list shouldn't jump under it).
            let dialog_open = ui.get_show_delete() || ui.get_show_refresh();
            with_state(|st| {
                st.all.insert(id, download);
                if !dialog_open {
                    st.selection = BTreeSet::from([id]);
                    st.primary = id;
                    st.anchor = Some(id);
                }
            });
            rebuild_soon(ui);
        }
        Event::Updated { downloads } => {
            let mut need_rebuild = false;
            let mut confirm_changed = false;
            let f = current_filter(ui);
            let mut dirty_sets = HashSet::new();
            for d in downloads {
                let visible_now = matches(&f, &d) && with_state(|st| !st.hidden.contains(&d.id));
                with_state(|st| {
                    // A part joining or leaving a set (e.g. renamed after the probe) regroups.
                    let key_now = groups::set_of(&d).map(|s| s.0);
                    if st.set_key_of.get(&d.id).is_some_and(|k| *k != key_now) {
                        need_rebuild = true;
                    }
                    let idx = st.index.get(&d.id).copied();
                    let set = st.member_of.get(&d.id).copied();
                    if let Some(gid) = set {
                        dirty_sets.insert(gid);
                    }
                    match (idx, visible_now) {
                        (Some(i), true) => {
                            let mut row = to_row(&d, st.selection.contains(&d.id));
                            row.child = set.is_some();
                            st.model.set_row_data(i, row);
                        }
                        // A part inside a collapsed set has no row of its own.
                        (None, true) if set.is_some() => {}
                        // ...but one that stops matching leaves the set: its row changes.
                        (None, false) if set.is_some() => need_rebuild = true,
                        (None, false) => {}
                        _ => need_rebuild = true,
                    }
                    if st.confirm_current == Some(d.id) {
                        confirm_changed = true;
                    }
                    st.all.insert(d.id, d);
                });
            }
            if !need_rebuild {
                with_state(|st| {
                    for gid in dirty_sets {
                        if let (Some(&i), Some(row)) = (st.index.get(&gid), st.group_row(gid)) {
                            st.model.set_row_data(i, row);
                        }
                    }
                });
            }
            if need_rebuild {
                rebuild(ui);
            } else {
                refresh_summary(ui);
            }
            // A download that needs a login opens the sign-in dialog once per site.
            if !ui.get_show_login() {
                let ask = with_state(|st| {
                    let d = st.all.values().find(|d| d.needs_login.is_some() && !st.login_prompted.contains(&site_of(&d.url)))?;
                    let (id, h) = (d.id, site_of(&d.url));
                    st.login_prompted.insert(h);
                    Some(id)
                });
                if let Some(id) = ask {
                    open_login_dialog(ui, id);
                }
            }
            if confirm_changed {
                fill_confirm(ui, false);
            }
        }
        Event::Confirm { download } => {
            let id = download.id;
            with_state(|st| {
                st.all.insert(id, download);
                if st.confirm_current != Some(id) && !st.confirm_queue.contains(&id) {
                    st.confirm_queue.push_back(id);
                }
            });
            show_next_confirm(ui);
        }
        Event::Finished { .. } => {}
        Event::Activity { message, .. } => ui.set_status_text(message.into()),
        Event::Removed { id } => {
            let was_done = with_state(|st| {
                let d = st.all.remove(&id);
                st.hidden.remove(&id);
                st.history.remove(&id);
                st.selection.remove(&id);
                st.confirm_queue.retain(|x| *x != id);
                d.is_some_and(|d| d.status == Status::Completed)
            });
            if was_done {
                // Finished downloads also leave the list when they move to History.
                with_state(|st| st.send(Cmd::HistoryCount));
                request_history(ui);
            }
            rebuild_soon(ui);
        }
        Event::SettingsChanged { settings } => {
            with_state(|st| st.settings = settings.clone());
            ui.set_settings(with_state(|st| settings_to_ui(&settings, st.theme, st.cjk_font, &st.language)));
        }
        Event::ShowWindow => bring_to_front(ui),
        Event::Grab { grab } => {
            let quiet = with_state(|st| grab.links.first().is_some_and(|l| st.grab_quiet.remove(&l.url)));
            grab_arrived(ui, grab, quiet);
        }
        Event::GrabMore { id, links, busy } => {
            let known = with_state(|st| {
                let exts = st.settings.capture_extensions.clone();
                st.grabs.iter_mut().find(|v| v.grab.id == id).map(|v| v.push_links(links, busy, &exts)).is_some()
            });
            if known {
                grab_refresh(ui);
            }
        }
        Event::GrabInfo { id, infos } => {
            let known = with_state(|st| st.grabs.iter_mut().find(|v| v.grab.id == id).map(|v| v.apply(infos)).is_some());
            if known {
                grab_refresh(ui);
            }
        }
        Event::Pages { open, waiting } => {
            ui.global::<App>().set_pages_active(open + waiting > 0);
            if open + waiting > 0 {
                let more = if waiting > 0 { trf!(", {} more to come", waiting) } else { String::new() };
                ui.set_status_text(
                    trn!(
                        "{n} download page is open in your browser{more}. Click Download on the page; SDM takes the file over.",
                        "{n} download pages are open in your browser{more}. Click Download on each page; SDM takes the file over.",
                        open,
                        more = more
                    )
                    .into(),
                );
            }
        }
    }
}

// ------------------------------------------------------------------ sign-in

/// A link's site as the service keys logins: the host name, without user or port.
fn site_of(url: &str) -> String {
    let authority = url.split("://").nth(1).and_then(|r| r.split(['/', '?', '#']).next()).unwrap_or("");
    let host = authority.rsplit_once('@').map_or(authority, |(_, h)| h);
    let host = match host.strip_prefix('[') {
        Some(v6) => v6.split(']').next().unwrap_or(v6),
        None => host.split(':').next().unwrap_or(host),
    };
    host.to_ascii_lowercase()
}

fn open_login_dialog(ui: &AppWindow, id: i64) {
    let Some((h, realm, wrong)) = with_state(|st| {
        st.find(id).map(|d| (site_of(&d.url), d.needs_login.clone(), d.error.as_deref().is_some_and(|e| e.contains("didn't accept"))))
    }) else {
        return;
    };
    let mut note = match realm.filter(|r| *r != h) {
        Some(r) => trf!("{host} asks for a user name and password (“{realm}”).", host = h, realm = r),
        None => trf!("{host} asks for a user name and password.", host = h),
    };
    if wrong {
        note.push(' ');
        note += &tr("The last ones weren't accepted.");
    }
    ui.set_login_host(h.clone().into());
    ui.set_login_note(note.into());
    ui.set_login_password(SharedString::new());
    with_state(|st| st.login_prompted.insert(h));
    ui.set_show_login(true);
    bring_to_front(ui);
}

// ------------------------------------------------------------------ Link Grabber

/// A list came from the service (a paste, the browser, a crawl): it joins the Link Grabber
/// page. `quiet`: SDM reopened it itself (what was left after an add, a new check); the
/// page isn't brought up for it.
fn grab_arrived(ui: &AppWindow, g: sdm_proto::grab::Grab, quiet: bool) {
    let added = with_state(|st| {
        if st.grabs.iter().any(|v| v.grab.id == g.id) {
            return false;
        }
        let exts = st.settings.capture_extensions.clone();
        let mut v = grab_view::GrabView::new(g, &exts);
        v.chip = st.grab_chip.clone();
        v.filter = st.grab_filter.clone();
        st.grabs.push(v);
        true
    });
    if !added {
        return;
    }
    let page = ui.global::<Grabber>();
    if let Some(f) = with_state(|st| st.next_grab_folder.take()) {
        page.set_folder(f.into());
    }
    if let Some(q) = with_state(|st| st.next_grab_queue.take()) {
        page.set_queue_index(q);
    }
    grab_refresh(ui);
    if !quiet {
        ui.set_show_settings(false);
        ui.global::<App>().set_page("grabber".into());
        bring_to_front(ui);
    }
}

/// Lists still open in the service when the window (re)connects. Their check results
/// went to the window that closed, so they are checked again (a crawl still reading keeps
/// going and reports to this window too).
fn grab_pending(ui: &AppWindow, g: sdm_proto::grab::Grab) {
    if with_state(|st| st.grabs.iter().any(|v| v.grab.id == g.id)) {
        return;
    }
    if g.busy.is_some() {
        grab_arrived(ui, g, true);
        return;
    }
    let id = g.id;
    // Links the source didn't mark start checked by the captured file types, as on first
    // arrival (the settings are in: apply_snapshot runs before this).
    let exts = with_state(|st| st.settings.capture_extensions.clone());
    let v = grab_view::GrabView::new(g, &exts);
    if let Some(again) = v.reopen(&[], false) {
        with_state(|st| {
            if let Some(l) = again.links.first() {
                st.grab_quiet.insert(l.url.clone());
            }
            st.send(Cmd::GrabClose(id));
            st.send(Cmd::GrabOpen(again));
        });
    }
}

/// A package's heading: where the links came from and how many there are.
fn grab_origin(g: &sdm_proto::grab::Grab) -> String {
    let n = g.links.len();
    match (&g.page, g.source.as_str()) {
        (Some(p), _) => {
            let title = g.title.clone().filter(|t| !t.trim().is_empty()).unwrap_or_else(|| p.clone());
            trn!("{title} · {n} link found", "{title} · {n} links found", n, title = title)
        }
        (None, "clipboard") => trn!("{n} copied link", "{n} copied links", n),
        _ => trn!("{n} link", "{n} links", n),
    }
}

/// Show the lists on the page (rows updated in place), the totals and the sidebar count.
fn grab_refresh(ui: &AppWindow) {
    let now = now_ms();
    let page = ui.global::<Grabber>();
    let (rows, chosen, shown, size, unknown, total, offline, busy) = with_state(|st| {
        let many = st.grabs.len() > 1;
        let (mut rows, mut chosen, mut shown, mut size, mut unknown, mut total, mut offline, mut busy) = (Vec::new(), 0, 0, 0u64, 0, 0, false, None);
        for (p, v) in st.grabs.iter_mut().enumerate() {
            let listed = v.rows(now);
            let (n, s, sz, unk) = v.totals(now);
            chosen += n;
            shown += s;
            size += sz;
            unknown += unk;
            total += v.count();
            offline |= v.has_offline();
            busy = busy.or_else(|| v.grab.busy.clone());
            if many {
                rows.push(GrabRow {
                    key: grab_view::HEADER_KEY,
                    pkg: p as i32,
                    checked: s > 0 && n == s,
                    partial: n > 0 && n < s,
                    name: grab_origin(&v.grab).into(),
                    size: if sz > 0 { human(sz as f64).into() } else { SharedString::new() },
                    status: trn!("{n} link", "{n} links", s).into(),
                    header: true,
                    ..Default::default()
                });
            }
            rows.extend(listed.into_iter().map(|r| GrabRow {
                key: r.key,
                pkg: p as i32,
                checked: r.checked,
                partial: r.partial,
                name: status::ltr(&r.name).into(),
                suffix: r.suffix.into(),
                host: r.host.into(),
                size: match r.size {
                    Some(s) => human(s as f64).into(),
                    // Unknown once checked; nothing to say while checking.
                    None if r.state.is_empty() => SharedString::new(),
                    None => "–".into(),
                },
                status: r.status.into(),
                tone: r.tone,
                state: r.state.into(),
                category: r.category.into(),
                set_size: r.set_size as i32,
                expanded: r.expanded,
                child: r.child,
                header: false,
            }));
        }
        if !st.grab_model_bound {
            page.set_rows(st.grab_model.clone().into());
            st.grab_model_bound = true;
        }
        (rows, chosen, shown, size, unknown, total, offline, busy)
    });
    let model = with_state(|st| st.grab_model.clone());
    sync_rows(&model, rows);
    let mut summary = trn!("{sel} of {n} link selected", "{sel} of {n} links selected", shown, sel = chosen);
    if size > 0 {
        summary += &format!(" · {}", human(size as f64));
    }
    if unknown > 0 && chosen > 0 {
        summary += " · ";
        summary += &trn!("{n} size not known yet", "{n} sizes not known yet", unknown);
    }
    // A site crawl still reading pages.
    if let Some(b) = busy {
        summary = format!("{b} · {summary}");
    }
    page.set_summary(summary.into());
    page.set_selected(chosen as i32);
    page.set_total(total as i32);
    page.set_all_checked(shown > 0 && chosen == shown);
    page.set_some_checked(chosen > 0 && chosen < shown);
    page.set_has_offline(offline);
    page.set_chip(with_state(|st| st.grab_chip.clone()).into());
    ui.global::<App>().set_grab_count(total as i32);
}

/// Close lists in the service and take them off the page.
fn grab_close(ui: &AppWindow, keep: impl Fn(&grab_view::GrabView) -> bool) {
    with_state(|st| {
        let mut closed = Vec::new();
        st.grabs.retain(|v| {
            let k = keep(v);
            if !k {
                closed.push(v.grab.id);
            }
            k
        });
        for id in closed {
            st.send(Cmd::GrabClose(id));
        }
    });
    grab_refresh(ui);
}

/// The queue id behind a picker index (None: the main queue).
fn queue_id_at(i: i32) -> Option<String> {
    with_state(|st| st.queues.get(i.max(0) as usize).map(|q| q.id.clone())).filter(|q| q != sdm_proto::MAIN_QUEUE)
}

fn wire_grabber(ui: &AppWindow) {
    let page = ui.global::<Grabber>();
    page.set_extract(with_state(|st| st.settings.extract_archives));
    let refresh = |weak: &slint::Weak<AppWindow>| {
        if let Some(ui) = weak.upgrade() {
            grab_refresh(&ui);
        }
    };
    page.on_toggle({
        let weak = ui.as_weak();
        move |pkg, key| {
            let now = now_ms();
            with_state(|st| {
                if let Some(v) = st.grabs.get_mut(pkg.max(0) as usize) {
                    if key == grab_view::HEADER_KEY {
                        let (n, s, ..) = v.totals(now);
                        v.set_all(n < s, now);
                    } else {
                        v.toggle(key);
                    }
                }
            });
            refresh(&weak);
        }
    });
    page.on_expand({
        let weak = ui.as_weak();
        move |pkg, key| {
            with_state(|st| {
                if let Some(v) = st.grabs.get_mut(pkg.max(0) as usize) {
                    v.expand(key);
                }
            });
            refresh(&weak);
        }
    });
    page.on_set_all({
        let weak = ui.as_weak();
        move |on| {
            let now = now_ms();
            with_state(|st| st.grabs.iter_mut().for_each(|v| v.set_all(on, now)));
            refresh(&weak);
        }
    });
    page.on_chip_picked({
        let weak = ui.as_weak();
        move |chip| {
            with_state(|st| {
                st.grab_chip = chip.to_string();
                st.grabs.iter_mut().for_each(|v| v.chip = chip.to_string());
            });
            refresh(&weak);
        }
    });
    page.on_filter_edited({
        let weak = ui.as_weak();
        move |text| {
            with_state(|st| {
                st.grab_filter = text.to_string();
                st.grabs.iter_mut().for_each(|v| v.filter = text.to_string());
            });
            refresh(&weak);
        }
    });
    page.on_add({
        let weak = ui.as_weak();
        move |start| {
            let Some(ui) = weak.upgrade() else { return };
            let page = ui.global::<Grabber>();
            let now = now_ms();
            let folder = Some(page.get_folder().to_string()).filter(|f| !f.trim().is_empty());
            let (extract, queue) = (page.get_extract(), queue_id_at(page.get_queue_index()));
            let n = with_state(|st| {
                let mut adds = Vec::new();
                let mut rest = Vec::new();
                st.grabs.retain(|v| {
                    let chosen = v.chosen(now);
                    if chosen.is_empty() {
                        return true;
                    }
                    // The service closes a list it adds from: what wasn't chosen stays on the
                    // page as a list of its own.
                    rest.extend(v.reopen(&chosen, true));
                    adds.push(sdm_proto::grab::GrabAdd { id: v.grab.id, indices: chosen, folder: folder.clone(), start, extract, queue: queue.clone() });
                    false
                });
                for g in &rest {
                    if let Some(l) = g.links.first() {
                        st.grab_quiet.insert(l.url.clone());
                    }
                }
                let n = adds.iter().map(|a| a.indices.len()).sum::<usize>();
                for a in adds {
                    st.send(Cmd::GrabAdd(a));
                }
                for g in rest {
                    st.send(Cmd::GrabOpen(g));
                }
                n
            });
            if n > 0 {
                grab_refresh(&ui);
            }
        }
    });
    page.on_remove_offline({
        let weak = ui.as_weak();
        move || {
            let Some(ui) = weak.upgrade() else { return };
            with_state(|st| st.grabs.iter_mut().for_each(|v| v.remove_offline()));
            grab_close(&ui, |v| v.count() > 0);
        }
    });
    page.on_clear({
        let weak = ui.as_weak();
        move || {
            if let Some(ui) = weak.upgrade() {
                grab_close(&ui, |_| false);
            }
        }
    });
    page.on_check_online({
        let weak = ui.as_weak();
        move || {
            let Some(ui) = weak.upgrade() else { return };
            let again: Vec<_> = with_state(|st| st.grabs.iter().filter(|v| v.grab.busy.is_none()).filter_map(|v| v.reopen(&[], false)).collect());
            with_state(|st| {
                for g in &again {
                    if let Some(l) = g.links.first() {
                        st.grab_quiet.insert(l.url.clone());
                    }
                }
            });
            // Lists still collecting (a crawl) are left alone.
            grab_close(&ui, |v| v.grab.busy.is_some());
            with_state(|st| again.into_iter().for_each(|g| st.send(Cmd::GrabOpen(g))));
        }
    });
    page.on_browse(|current| browse_folder(&current));
}

fn show_next_confirm(ui: &AppWindow) {
    // The Add dialog is busy with a link typed in it: the held download waits for it.
    if ui.get_show_add() {
        return;
    }
    let next = with_state(|st| {
        if st.confirm_current.is_some() {
            return None;
        }
        while let Some(id) = st.confirm_queue.pop_front() {
            if st.all.contains_key(&id) {
                st.confirm_current = Some(id);
                return Some(id);
            }
        }
        None
    });
    if let Some(id) = next {
        fill_confirm(ui, true);
        let a = ui.global::<Adding>();
        a.set_name(SharedString::new());
        a.set_stop_asking(false);
        a.set_queue_index(with_state(|st| {
            let q = st.all.get(&id).map(|d| d.queue.clone()).unwrap_or_default();
            st.queues.iter().position(|x| x.id == q).unwrap_or(0) as i32
        }));
        // Streams and video pages: list their qualities while the dialog is open.
        ui.set_quality_labels(Rc::new(VecModel::from(vec![SharedString::from(tr("Default (as in Settings)"))])).into());
        ui.set_quality_index(0);
        ui.set_quality_remember(false);
        ui.set_quality_note(SharedString::new());
        with_quality(|q| q.set(id, vec![String::new()]));
        let media = with_state(|st| st.all.get(&id).is_some_and(|d| d.kind != "http"));
        if media {
            ui.set_quality_note(tr("Looking up the available qualities…").into());
            with_state(|st| st.send(Cmd::MediaChoices(id)));
        }
        ui.set_show_confirm(true);
        bring_to_front(ui);
    }
}

/// Quality choices of the download-info dialog, shared between the UI thread (index,
/// "use as default") and the command task (sent with the answer).
#[derive(Default)]
struct QualityPick {
    id: i64,
    keys: Vec<String>,
    index: usize,
    remember: bool,
}

impl QualityPick {
    fn set(&mut self, id: i64, keys: Vec<String>) {
        *self = QualityPick { id, keys, index: 0, remember: false };
    }

    /// (quality key, height to remember as the default) for download `id`, once.
    fn take_for(&mut self, id: i64) -> Option<(String, Option<u32>)> {
        if self.id != id || self.keys.len() < 2 {
            return None;
        }
        let key = self.keys.get(self.index).cloned().unwrap_or_default();
        let remember = match key.as_str() {
            "best" => Some(0),
            k if self.remember => k.strip_prefix('h').and_then(|h| h.parse().ok()),
            _ => None,
        }
        .filter(|_| self.remember && self.index > 0);
        self.keys.clear();
        Some((key, remember))
    }
}

static QUALITY: std::sync::Mutex<Option<QualityPick>> = std::sync::Mutex::new(None);

fn with_quality<R>(f: impl FnOnce(&mut QualityPick) -> R) -> R {
    let mut g = QUALITY.lock().unwrap_or_else(|e| e.into_inner());
    f(g.get_or_insert_with(QualityPick::default))
}

fn fill_confirm(ui: &AppWindow, set_folder: bool) {
    let mut to_check = Vec::new();
    let data = with_state(|st| {
        let id = st.confirm_current?;
        let d = st.all.get(&id)?;
        let (dup_kind, dup_text, dup_id) = find_duplicate(&st.all, d, |p| on_disk(&mut st.disk_seen, p, &mut to_check));
        st.confirm_dup = dup_id.map(|e| (e, dup_kind));
        Some((
            ConfirmData {
                id: id as i32,
                url: d.url.clone().into(),
                name: d.file_name.clone().unwrap_or_default().into(),
                size: match d.total {
                    Some(t) => human(t as f64).into(),
                    None if d.kind == "http" => tr("Checking…").into(),
                    None => tr("Unknown until the download starts").into(),
                },
                note: match d.kind.as_str() {
                    "media" => tr("Video page: the best available quality is downloaded with yt-dlp.").into(),
                    "hls" | "dash" => tr("Video stream: segments are downloaded in parallel and joined into one file.").into(),
                    _ if d.total.is_some() && d.resumable => tr("The server supports resuming, so you can pause at any time.").into(),
                    _ if d.total.is_some() => tr("This server does not support resuming: pausing will restart the download.").into(),
                    _ => SharedString::new(),
                },
                is_media: d.kind != "http",
                captured: matches!(d.source.as_deref(), Some("browser" | "clipboard")),
                dup_kind,
                dup_text: dup_text.into(),
                category: d.category.clone().into(),
                resumable: if d.total.is_none() && d.kind == "http" {
                    tr("Checking…").into()
                } else if d.resumable {
                    tr("Supported").into()
                } else if d.kind == "http" {
                    tr("Not supported").into()
                } else {
                    tr("Yes").into()
                },
            },
            d.dest_dir.clone(),
        ))
    });
    if let Some((c, folder)) = data {
        let id = c.id as i64;
        ui.set_confirm_data(c);
        if set_folder {
            ui.set_confirm_folder(folder.into());
        }
        check_disk_later(ui, to_check, move |ui| {
            if with_state(|st| st.confirm_current) == Some(id) {
                fill_confirm(ui, false);
            }
        });
    }
}

/// A file-exists answer for the duplicate check.
#[derive(Clone, Copy)]
enum DiskSeen {
    /// Being checked (a check that never returns, a dead network drive, stays here).
    Pending,
    Known(bool, std::time::Instant),
}

/// Whether `path` is a file, as far as the UI thread knows without touching the disk: an
/// unknown (or older than 10 s) path is queued in `to_check` and counts as absent until the
/// answer comes in. `is_file` on a sleeping NAS or a disconnected mapped drive can block for
/// many seconds, which on the UI thread would freeze the window.
fn on_disk(seen: &mut HashMap<std::path::PathBuf, DiskSeen>, path: &std::path::Path, to_check: &mut Vec<std::path::PathBuf>) -> bool {
    match seen.get(path) {
        Some(DiskSeen::Pending) => false,
        Some(DiskSeen::Known(b, at)) if at.elapsed() < Duration::from_secs(10) => *b,
        _ => {
            if seen.len() > 256 {
                seen.retain(|_, v| matches!(v, DiskSeen::Pending));
            }
            seen.insert(path.to_path_buf(), DiskSeen::Pending);
            to_check.push(path.to_path_buf());
            false
        }
    }
}

/// Check `paths` on a worker thread; with the answers in, `redo` runs on the UI thread (it
/// shows the duplicate warning if one of them exists).
fn check_disk_later(ui: &AppWindow, paths: Vec<std::path::PathBuf>, redo: impl FnOnce(&AppWindow) + Send + 'static) {
    if paths.is_empty() {
        return;
    }
    let weak = ui.as_weak();
    std::thread::spawn(move || {
        let found: Vec<(std::path::PathBuf, bool)> = paths.into_iter().map(|p| {
            let f = p.is_file();
            (p, f)
        }).collect();
        let _ = slint::invoke_from_event_loop(move || {
            let any = found.iter().any(|(_, f)| *f);
            with_state(|st| {
                let now = std::time::Instant::now();
                for (p, f) in found {
                    st.disk_seen.insert(p, DiskSeen::Known(f, now));
                }
            });
            if any && let Some(ui) = weak.upgrade() {
                redo(&ui);
            }
        });
    });
}

// ------------------------------------------------------------------ Add dialog

/// The links in the Add dialog's address ("Set.part[01:76].rar" stands for 76).
fn links_in(text: &str) -> Vec<String> {
    text.split_whitespace().flat_map(sdm_proto::grab::expand_ranges).filter(|u| !u.is_empty()).collect()
}

/// An HLS or DASH stream (the service checks the same way).
fn looks_like_stream(url: &str) -> bool {
    let path = url.split(['?', '#']).next().unwrap_or(url).to_ascii_lowercase();
    path.ends_with(".m3u8") || path.ends_with(".mpd")
}

/// Open the Add dialog: with the clipboard's links, or for the Link Grabber page.
fn adding_open(ui: &AppWindow, to_grabber: bool) {
    let a = ui.global::<Adding>();
    let clip = clipboard_url().unwrap_or_default();
    a.set_to_grabber(to_grabber);
    a.set_address(clip.clone().into());
    a.set_folder(SharedString::new());
    a.set_default_folder(with_state(|st| st.settings.download_dir.clone()).into());
    a.set_name(SharedString::new());
    a.set_checksum(SharedString::new());
    a.set_referer(SharedString::new());
    a.set_more(false);
    a.set_force_media(false);
    a.set_queue_index(0);
    a.set_quality_remember(false);
    with_state(|st| st.add_url.clear());
    adding_edited(ui, &clip);
    ui.set_show_add(true);
}

/// The address changed: count the links; for one, check it (after a short pause in typing).
fn adding_edited(ui: &AppWindow, text: &str) {
    let a = ui.global::<Adding>();
    let urls = links_in(text);
    a.set_links(urls.len() as i32);
    let url = if urls.len() == 1 && !a.get_to_grabber() { urls[0].clone() } else { String::new() };
    a.set_list_kind(sdm_proto::sources::link_kind(&url).unwrap_or("").into());
    let page = a.get_force_media() || looks_like_video_page(&url);
    let media = !url.is_empty() && (page || looks_like_stream(&url));
    a.set_media(media);
    let key = format!("{url}\n{page}");
    let Some(seq) = with_state(|st| {
        (st.add_url != key).then(|| {
            st.add_url = key;
            st.add_seq += 1;
            st.add_dup = None;
            st.add_seq
        })
    }) else {
        return;
    };
    a.set_found_name(SharedString::new());
    a.set_size(SharedString::new());
    a.set_category(SharedString::new());
    a.set_problem(SharedString::new());
    a.set_dup_kind(0);
    a.set_dup_text(SharedString::new());
    a.set_qualities(Rc::new(VecModel::from(vec![SharedString::from(tr("Default (as in Settings)"))])).into());
    a.set_quality_index(0);
    a.set_quality_note(SharedString::new());
    with_quality(|q| q.set(-1, vec![String::new()]));
    a.set_facts(if url.is_empty() { SharedString::new() } else { grab_view::host_of(&url).into() });
    a.set_probing(!url.is_empty());
    if url.is_empty() {
        PROBE_TIMER.with(|t| t.stop());
        return;
    }
    let weak = ui.as_weak();
    PROBE_TIMER.with(|t| {
        t.start(slint::TimerMode::SingleShot, Duration::from_millis(350), move || {
            if weak.upgrade().is_none() {
                return;
            }
            let cmd = if media { Cmd::MediaChoicesUrl(seq, url.clone(), page.then(|| "media".to_string())) } else { Cmd::Probe(seq, url.clone()) };
            with_state(|st| st.send(cmd));
        })
    });
}

thread_local! {
    /// The Add dialog checks the address once typing pauses.
    static PROBE_TIMER: slint::Timer = slint::Timer::default();
}

/// Where a download of `name` would be saved if the dialog's folder is left empty.
fn default_dest(st: &State, folder: &str, name: &str) -> String {
    if !folder.trim().is_empty() {
        return folder.to_string();
    }
    let cat = sdm_proto::category_for(name);
    if st.settings.use_category_folders && cat != "General" {
        std::path::Path::new(&st.settings.download_dir).join(cat).to_string_lossy().into_owned()
    } else {
        st.settings.download_dir.clone()
    }
}

/// The checked link is a file we have: the dialog's InfoBar.
fn adding_dup(ui: &AppWindow, url: &str, name: &str) {
    let a = ui.global::<Adding>();
    let folder = a.get_folder().to_string();
    let mut to_check = Vec::new();
    let (kind, text, existing) = with_state(|st| {
        let d = DownloadInfo {
            id: -1,
            url: url.to_string(),
            file_name: Some(name.to_string()).filter(|n| !n.is_empty()),
            file_path: None,
            dest_dir: default_dest(st, &folder, name),
            status: Status::Queued,
            total: None,
            downloaded: 0,
            speed: 0.0,
            eta_secs: None,
            connections: 0,
            resumable: false,
            error: None,
            category: String::new(),
            created_at: 0,
            completed_at: None,
            source: None,
            kind: "http".into(),
            queue: String::new(),
            needs_link: false,
            page_url: None,
            needs_login: None,
            speed_limit: None,
        };
        let r = find_duplicate(&st.all, &d, |p| on_disk(&mut st.disk_seen, p, &mut to_check));
        st.add_dup = r.2.map(|e| (e, r.0));
        r
    });
    let _ = existing;
    a.set_dup_kind(kind);
    a.set_dup_text(text.into());
    let (seq, url, name) = (with_state(|st| st.add_seq), url.to_string(), name.to_string());
    check_disk_later(ui, to_check, move |ui| {
        if with_state(|st| st.add_seq) == seq && ui.get_show_add() {
            adding_dup(ui, &url, &name);
        }
    });
}

/// What the check of the Add dialog's link found (`probe`: name, size, resumable).
fn adding_probed(ui: &AppWindow, seq: u64, url: &str, r: Result<Value, String>) {
    if with_state(|st| st.add_seq) != seq || !ui.get_show_add() {
        return;
    }
    let a = ui.global::<Adding>();
    a.set_probing(false);
    match r {
        Ok(v) => {
            let name = v.get("file_name").and_then(Value::as_str).filter(|n| !n.is_empty()).map(str::to_string).unwrap_or_else(|| grab_view::name_from_url(url));
            let total = v.get("total").and_then(Value::as_u64);
            let resumable = v.get("resumable").and_then(Value::as_bool).unwrap_or(false);
            let cat = sdm_proto::category_for(&name);
            let mut facts = vec![grab_view::host_of(url)];
            facts.push(if resumable { tr("Resumable") } else { tr("Can't resume: pausing starts over") });
            facts.push(tr(cat));
            a.set_found_name(name.clone().into());
            a.set_size(total.map(|t| human(t as f64)).unwrap_or_else(|| tr("Size unknown")).into());
            a.set_category(cat.into());
            a.set_facts(facts.join(" · ").into());
            adding_dup(ui, url, &name);
        }
        Err(e) => a.set_problem(trf!("Couldn't check the link: {}", short_error(&e)).into()),
    }
}

/// The qualities a video page or stream in the Add dialog offers.
fn adding_choices(ui: &AppWindow, seq: u64, url: &str, r: Result<sdm_proto::MediaChoices, String>) {
    if with_state(|st| st.add_seq) != seq || !ui.get_show_add() {
        return;
    }
    let a = ui.global::<Adding>();
    a.set_probing(false);
    let what = if looks_like_stream(url) { tr("Video stream") } else { tr("Video page") };
    a.set_facts(format!("{} · {}", grab_view::host_of(url), what).into());
    match r {
        Ok(ch) => {
            if let Some(t) = ch.title.filter(|t| !t.trim().is_empty()) {
                a.set_found_name(t.into());
            }
            if ch.choices.is_empty() {
                a.set_quality_note(tr("This stream has only one quality.").into());
                return;
            }
            let mut labels = vec![SharedString::from(tr("Default (as in Settings)"))];
            labels.extend(ch.choices.iter().map(|c| SharedString::from(if c.detail.is_empty() { c.label.clone() } else { format!("{} · {}", c.label, c.detail) })));
            let keys: Vec<String> = std::iter::once(String::new()).chain(ch.choices.iter().map(|c| c.key.clone())).collect();
            with_quality(|q| q.set(-1, keys));
            a.set_qualities(Rc::new(VecModel::from(labels)).into());
        }
        Err(e) => a.set_quality_note(trf!("Could not list the qualities: {}", e).into()),
    }
    adding_dup(ui, url, "");
}

/// Close the Add dialog; a held download waiting behind it shows next.
fn adding_close(ui: &AppWindow) {
    ui.set_show_add(false);
    PROBE_TIMER.with(|t| t.stop());
    with_state(|st| {
        st.add_url.clear();
        st.add_seq += 1;
    });
    show_next_confirm(ui);
}

/// The download-info dialog's quality list for a held download: (labels, keys, picked
/// index). The first entry is "Default (as in Settings)" (key ""). A quality already
/// picked (the browser's button) is the one shown picked, so "Start" keeps it instead of
/// falling back to the Settings default; one the list doesn't offer is added for it.
/// None: nothing to choose.
fn quality_menu(ch: sdm_proto::MediaChoices) -> Option<(Vec<String>, Vec<String>, usize)> {
    let current = ch.current.filter(|c| !c.is_empty());
    if ch.choices.is_empty() && current.is_none() {
        return None;
    }
    let mut labels = vec![tr("Default (as in Settings)")];
    labels.extend(ch.choices.iter().map(|c| if c.detail.is_empty() { c.label.clone() } else { format!("{} · {}", c.label, c.detail) }));
    let mut keys: Vec<String> = std::iter::once(String::new()).chain(ch.choices.iter().map(|c| c.key.clone())).collect();
    let picked = match current {
        None => 0,
        Some(cur) => match keys.iter().position(|k| *k == cur) {
            Some(i) => i,
            None => {
                labels.insert(1, picked_quality_label(&cur));
                keys.insert(1, cur);
                1
            }
        },
    };
    Some((labels, keys, picked))
}

/// A name for a quality key the list doesn't offer: "1080p", "Audio only", "Best available".
fn picked_quality_label(key: &str) -> String {
    match key {
        "best" => tr("Best available"),
        k if k == "audio" || k.starts_with("audio-") => "Audio only".to_string(),
        k => match k.strip_prefix('h').and_then(|h| h.parse::<u32>().ok()) {
            Some(h) => format!("{h}p"),
            None => k.to_string(),
        },
    }
}

/// Remember the quality picked in the Add dialog as the Settings default.
fn remember_quality(height: u32) {
    with_state(|st| st.update_settings(|s| s.media_max_height = height));
}

/// The quality picked for held download `id` in the Add dialog (its key; None: no choice
/// offered), read now: the next held download refills the picker. "Use as my default"
/// saves it as the Settings default here, in order with other settings changes.
fn take_confirm_quality(ui: &AppWindow, id: i64) -> Option<String> {
    let (index, remember) = (ui.get_quality_index().max(0) as usize, ui.get_quality_remember());
    let quality = with_quality(|q| {
        q.index = index;
        q.remember = remember;
        q.take_for(id)
    });
    if let Some((_, Some(h))) = &quality {
        remember_quality(*h);
    }
    quality.map(|q| q.0)
}

fn wire_adding(ui: &AppWindow) {
    let a = ui.global::<Adding>();
    a.on_edited({
        let weak = ui.as_weak();
        move |text| {
            if let Some(ui) = weak.upgrade() {
                adding_edited(&ui, &text);
            }
        }
    });
    a.on_browse(|current| browse_folder(&current));
    a.on_submit({
        let weak = ui.as_weak();
        move |start, dup| {
            let Some(ui) = weak.upgrade() else { return };
            let a = ui.global::<Adding>();
            let urls = links_in(&a.get_address());
            let folder = Some(a.get_folder().to_string()).filter(|f| !f.trim().is_empty());
            if a.get_to_grabber() || urls.len() > 1 {
                // Several links: pick from them on the Link Grabber page.
                let links = urls.into_iter().map(|url| sdm_proto::grab::GrabLink { url, kind: "link".into(), ..Default::default() }).collect();
                with_state(|st| {
                    st.next_grab_folder = folder;
                    st.next_grab_queue = Some(a.get_queue_index());
                    st.send(Cmd::GrabOpen(sdm_proto::grab::Grab { source: "ui".into(), links, ..Default::default() }));
                });
            } else if let Some(url) = urls.into_iter().next() {
                let quality = with_quality(|q| {
                    q.index = a.get_quality_index().max(0) as usize;
                    q.remember = a.get_quality_remember();
                    q.take_for(-1)
                });
                if let Some((_, Some(h))) = &quality {
                    remember_quality(*h);
                }
                let some = |s: SharedString| Some(s.trim().to_string()).filter(|s| !s.is_empty());
                let media = a.get_force_media() || looks_like_video_page(&url);
                let req = AddRequest {
                    url,
                    dest_dir: folder,
                    file_name: some(a.get_name()),
                    start,
                    source: Some("ui".into()),
                    kind: media.then(|| "media".to_string()),
                    checksum: some(a.get_checksum()),
                    referer: some(a.get_referer()),
                    queue: queue_id_at(a.get_queue_index()),
                    quality: quality.map(|q| q.0).filter(|k| !k.is_empty()),
                    // The dialog is the confirmation; a file you have was offered there.
                    confirm: Some(false),
                    on_duplicate: match dup.as_str() {
                        "replace" => Some("overwrite".into()),
                        "again" => Some("rename".into()),
                        _ => None,
                    },
                    ..Default::default()
                };
                with_state(|st| st.send(Cmd::Add(vec![req])));
            }
            adding_close(&ui);
        }
    });
    a.on_open_existing({
        let weak = ui.as_weak();
        move || {
            let Some(ui) = weak.upgrade() else { return };
            if let Some((id, kind)) = with_state(|st| st.add_dup) {
                with_state(|st| st.send(if kind == 1 { Cmd::OpenFile(id) } else { Cmd::Resume(vec![id]) }));
            }
            adding_close(&ui);
        }
    });
    a.on_choose_list({
        let weak = ui.as_weak();
        move || {
            let Some(ui) = weak.upgrade() else { return };
            let a = ui.global::<Adding>();
            if let Some(link) = links_in(&a.get_address()).into_iter().next() {
                let model = a.get_list_kind() == "model";
                with_state(|st| st.send(if model { Cmd::GrabModel(link) } else { Cmd::GrabPlaylist(link) }));
            }
            adding_close(&ui);
        }
    });
    a.on_crawl({
        let weak = ui.as_weak();
        move |text| {
            let Some(ui) = weak.upgrade() else { return };
            adding_close(&ui);
            ui.invoke_open_site_grabber(text);
        }
    });
}

// ------------------------------------------------------------------ rules

const RULE_SOURCES: [&str; 5] = ["", "browser", "clipboard", "ui", "cli"];
const RULE_CATEGORIES: [&str; 8] = ["", "Video", "Programs", "Compressed", "Documents", "Music", "Images", "General"];
const RULE_DUPS: [&str; 6] = ["", "ask", "skip", "resume", "overwrite", "rename"];

fn set_rules(ui: &AppWindow, rules: Vec<Rule>) {
    let views: Vec<RuleView> = rules
        .iter()
        .map(|r| RuleView { name: rule_title(r).into(), enabled: r.enabled, summary: rule_summary(r).into() })
        .collect();
    ui.set_rules_list(Rc::new(VecModel::from(views)).into());
    with_state(|st| st.rules = rules);
}

/// Sidebar queue list with counts, and the title of a selected queue.
fn refresh_queues(ui: &AppWindow) {
    let views: Vec<QueueView> = with_state(|st| {
        st.queues
            .iter()
            .map(|q| QueueView {
                id: q.id.clone().into(),
                name: q.name.clone().into(),
                count: st.all.values().filter(|d| d.queue == q.id).count() as i32,
                stopped: q.stopped,
            })
            .collect()
    });
    let app = ui.global::<App>();
    let changed = app.get_queues().row_count() != views.len()
        || views.iter().enumerate().any(|(i, v)| app.get_queues().row_data(i).as_ref() != Some(v));
    if changed {
        app.set_queues(Rc::new(VecModel::from(views)).into());
    }
    let key = ui.get_filter_key();
    if let Some(id) = key.strip_prefix("queue:") {
        let name = with_state(|st| st.queues.iter().find(|q| q.id == id).map(|q| q.name.clone())).unwrap_or_else(|| tr("Queue"));
        app.set_queue_title_id(id.into());
        app.set_queue_title(name.into());
    }
}

fn set_queues(ui: &AppWindow, list: Vec<Queue>) {
    ROW_CTX.with(|c| c.borrow_mut().queues = list.iter().map(|q| (q.id.clone(), q.name.clone())).collect());
    // Settings' queue table and the queue pickers (Add, Link Grabber, Move to queue).
    let rows: Vec<QueueEdit> = list.iter().map(queue_to_edit).collect();
    let prefs = ui.global::<Prefs>();
    if prefs.get_queues().iter().ne(rows.iter().cloned()) {
        prefs.set_queues(Rc::new(VecModel::from(rows)).into());
    }
    let names: Vec<SharedString> = if list.is_empty() { vec!["Main".into()] } else { list.iter().map(|q| q.name.clone().into()).collect() };
    let app = ui.global::<App>();
    if app.get_queue_names().iter().ne(names.iter().cloned()) {
        app.set_queue_names(Rc::new(VecModel::from(names)).into());
    }
    with_state(|st| st.queues = list);
    // Rows show queue names ("Queued (Night)").
    rebuild(ui);
}

fn queue_to_edit(q: &Queue) -> QueueEdit {
    QueueEdit {
        id: q.id.clone().into(),
        name: q.name.clone().into(),
        max_active: if q.max_active == 0 { SharedString::new() } else { q.max_active.to_string().into() },
        speed_kb: q.speed_limit.map(|b| (b / 1024).to_string()).unwrap_or_default().into(),
        running: !q.stopped,
    }
}

fn edit_to_queue(e: &QueueEdit) -> Result<Queue, String> {
    let name = e.name.trim().to_string();
    if name.is_empty() {
        return Err(tr("Every queue needs a name"));
    }
    let num = |s: &SharedString, what: &str, max: u64| -> Result<Option<u64>, String> {
        let t = s.trim();
        if t.is_empty() {
            return Ok(None);
        }
        t.parse::<u64>().ok().filter(|v| (1..=max).contains(v)).map(Some).ok_or_else(|| trf!("{name}: {what} must be a whole number from 1 to {max}", name = name, what = what, max = max))
    };
    Ok(Queue {
        id: e.id.to_string(),
        max_active: num(&e.max_active, &tr("“At once”"), 64)?.unwrap_or(0) as u32,
        speed_limit: num(&e.speed_kb, &tr("the speed"), 100_000_000)?.map(|kb| kb * 1024),
        stopped: !e.running,
        name,
    })
}

fn set_profiles(ui: &AppWindow, list: Vec<SiteProfile>) {
    let views: Vec<SiteView> = list
        .iter()
        .map(|p| SiteView { site: p.site.clone().into(), enabled: p.enabled, summary: profile_summary(p).into(), learned: p.learned })
        .collect();
    ui.set_sites_list(Rc::new(VecModel::from(views)).into());
    with_state(|st| st.profiles = list);
}

/// "Proxy socks5://…, 4 connections, 4 to the site, 500 KB/s, HTTP/2 off, folder X".
fn profile_summary(p: &SiteProfile) -> String {
    let mut v = Vec::new();
    match p.proxy.as_deref() {
        Some(x) if x.eq_ignore_ascii_case("direct") => v.push(tr("no proxy")),
        Some(x) => v.push(trf!("proxy {}", x)),
        None => {}
    }
    if let Some(n) = p.max_connections {
        v.push(trn!("{n} connection per download", "{n} connections per download", n));
    }
    if let Some(n) = p.per_server {
        v.push(trf!("{} to the site in total", n));
    }
    if let Some(b) = p.speed_limit {
        v.push(format!("{}/s", human(b as f64)));
    }
    match p.http2 {
        Some(true) => v.push(tr("HTTP/2 on")),
        Some(false) => v.push(tr("HTTP/2 off")),
        None => {}
    }
    if p.user_agent.is_some() {
        v.push(tr("custom User-Agent"));
    }
    if !p.headers.is_empty() {
        v.push(trn!("{n} header", "{n} headers", p.headers.len()));
    }
    if let Some(f) = &p.folder {
        v.push(trf!("folder {}", f));
    }
    if v.is_empty() { tr("No changes yet") } else { first_upper(&v.join(", ")) }
}

fn profile_to_edit(index: i32, p: &SiteProfile) -> SiteEdit {
    let n = |o: Option<u32>| SharedString::from(o.map(|v| v.to_string()).unwrap_or_default());
    let (mode, proxy) = match p.proxy.as_deref() {
        None => (0, String::new()),
        Some(x) if x.eq_ignore_ascii_case("direct") => (1, String::new()),
        Some(x) => (2, x.to_string()),
    };
    SiteEdit {
        index,
        site: p.site.clone().into(),
        enabled: p.enabled,
        max_conn: n(p.max_connections),
        per_server: n(p.per_server),
        speed_kb: p.speed_limit.map(|b| (b / 1024).to_string()).unwrap_or_default().into(),
        proxy_mode: mode,
        proxy: proxy.into(),
        http2: match p.http2 {
            None => 0,
            Some(true) => 1,
            Some(false) => 2,
        },
        user_agent: p.user_agent.clone().unwrap_or_default().into(),
        folder: p.folder.clone().unwrap_or_default().into(),
        headers: p.headers.iter().map(|(k, v)| format!("{k}: {v}")).collect::<Vec<_>>().join("\n").into(),
        learned: p.learned,
    }
}

fn edit_to_profile(e: &SiteEdit) -> Result<SiteProfile, String> {
    let opt = |s: &SharedString| Some(s.trim().to_string()).filter(|s| !s.is_empty());
    let num = |s: &SharedString, what: &str, max: u64| -> Result<Option<u64>, String> {
        let t = s.trim();
        if t.is_empty() {
            return Ok(None);
        }
        t.parse::<u64>().ok().filter(|v| (1..=max).contains(v)).map(Some).ok_or_else(|| trf!("{what} must be a whole number from 1 to {max}", what = what, max = max))
    };
    let mut headers = Vec::new();
    for line in e.headers.lines().map(str::trim).filter(|l| !l.is_empty()) {
        let (k, v) = line.split_once(':').ok_or_else(|| trf!("Header “{line}” needs the form Name: value", line = line))?;
        let k = k.trim();
        if k.is_empty() || !k.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_') {
            return Err(trf!("“{name}” isn't a valid header name", name = k));
        }
        headers.push((k.to_string(), v.trim().to_string()));
    }
    let proxy = match e.proxy_mode {
        1 => Some("direct".to_string()),
        2 => Some(opt(&e.proxy).ok_or_else(|| tr("Enter the proxy address, or pick another proxy option"))?),
        _ => None,
    };
    Ok(SiteProfile {
        site: SiteProfile::normalize_site(&e.site),
        enabled: if e.index < 0 { true } else { e.enabled },
        max_connections: num(&e.max_conn, &tr("Connections per download"), 32)?.map(|v| v as u32),
        per_server: num(&e.per_server, &tr("Connections to the site"), 64)?.map(|v| v as u32),
        speed_limit: num(&e.speed_kb, &tr("The speed limit"), 100_000_000)?.map(|kb| kb * 1024),
        proxy,
        http2: match e.http2 {
            1 => Some(true),
            2 => Some(false),
            _ => None,
        },
        user_agent: opt(&e.user_agent),
        headers,
        folder: opt(&e.folder),
        // Editing a learned profile makes it the user's own.
        learned: false,
    })
}

/// "Added 12 downloads (paused); 3 were already here." plus the first problems.
fn import_summary(r: &sdm_proto::ImportReport) -> String {
    if r.found == 0 {
        return tr("No downloads found there.");
    }
    let mut t = trf!("Found {}: added {} (paused)", r.found, r.added);
    if r.duplicates > 0 {
        t.push_str(&trf!(", {} already here", r.duplicates));
    }
    if !r.failed.is_empty() {
        t.push_str(&trf!(", {} skipped ({})", r.failed.len(), r.failed.iter().take(2).cloned().collect::<Vec<_>>().join("; ")));
    }
    t.push('.');
    t
}

fn transfer_done(weak: &slint::Weak<AppWindow>, text: String) {
    let _ = weak.upgrade_in_event_loop(move |ui| {
        ui.set_transfer_busy(false);
        ui.set_transfer_result(text.into());
    });
}

fn rule_title(r: &Rule) -> String {
    if r.name.trim().is_empty() { tr("Untitled rule") } else { r.name.clone() }
}

fn mb(n: u64) -> String {
    let v = n as f64 / 1_048_576.0;
    if v.fract() == 0.0 { format!("{v:.0}") } else { format!("{v:.1}") }
}

/// One line in plain words, e.g. "Name *.iso, over 100 MB → ISOs/{host}, paused".
fn rule_summary(r: &Rule) -> String {
    let w = &r.when;
    let some = |o: &Option<String>| o.as_deref().map(str::trim).filter(|s| !s.is_empty()).map(str::to_string);
    let mut when = Vec::new();
    if let Some(h) = some(&w.host) {
        when.push(trf!("site {}", h));
    }
    if let Some(n) = some(&w.name) {
        when.push(trf!("name {}", n));
    }
    let size = |n: u64| if n >= 1 << 30 { format!("{} {}", mb(n / 1024), tr("GB")) } else { format!("{} {}", mb(n), tr("MB")) };
    match (w.min_size, w.max_size) {
        (Some(a), Some(b)) => when.push(format!("{}–{}", size(a), size(b))),
        (Some(a), None) => when.push(trf!("over {}", size(a))),
        (None, Some(b)) => when.push(trf!("under {}", size(b))),
        _ => {}
    }
    if let Some(m) = some(&w.mime) {
        when.push(trf!("type {}", m));
    }
    if let Some(u) = some(&w.url) {
        when.push(trf!("link ~ {}", u));
    }
    if let Some(s) = some(&w.source) {
        when.push(trf!("from {}", s));
    }
    let t = &r.then;
    let mut then = Vec::new();
    if let Some(f) = some(&t.folder) {
        then.push(f);
    }
    if let Some(n) = some(&t.rename) {
        then.push(trf!("rename “{}”", n));
    }
    if let Some(c) = some(&t.category) {
        then.push(trf!("category {}", tr(&c)));
    }
    if t.start_paused == Some(true) {
        then.push(tr("paused"));
    }
    if let Some(d) = some(&t.on_duplicate) {
        then.push(trf!("duplicates: {}", d));
    }
    if some(&t.user_agent).is_some() {
        then.push(tr("custom User-Agent"));
    }
    let after = post_summary(&t.post);
    if !after.is_empty() {
        then.push(trf!("when done: {}", after));
    }
    if r.stop {
        then.push(tr("stop"));
    }
    let when = if when.is_empty() { tr("Every download") } else { first_upper(&when.join(", ")) };
    if then.is_empty() { trf!("{} (no actions)", when) } else { format!("{when} → {}", then.join(", ")) }
}

/// "extract, move to Sorted, run scan.exe" for the rule list and the test preview.
fn post_summary(post: &[PostAction]) -> String {
    let mut parts = Vec::new();
    for a in post {
        parts.push(match a {
            PostAction::Open => tr("open"),
            PostAction::Move { folder } => trf!("move to {}", folder),
            PostAction::Copy { folder } => trf!("copy to {}", folder),
            PostAction::Extract { delete_archive: true } => tr("extract (delete archive)"),
            PostAction::Extract { .. } => tr("extract"),
            PostAction::Run { program, .. } => {
                let exe = program.trim().trim_matches('"').rsplit(['\\', '/']).next().unwrap_or(program).to_string();
                trf!("run {}", exe)
            }
            PostAction::Webhook { url } => {
                let host = url.split("://").nth(1).and_then(|r| r.split('/').next()).unwrap_or(url);
                trf!("notify {}", host)
            }
        });
    }
    parts.join(", ")
}

/// Split program arguments like a command line: spaces separate, "double quotes" group.
fn split_args(s: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut cur = String::new();
    let (mut quoted, mut any) = (false, false);
    for c in s.chars() {
        match c {
            '"' => {
                quoted = !quoted;
                any = true;
            }
            c if c.is_whitespace() && !quoted => {
                if any || !cur.is_empty() {
                    out.push(std::mem::take(&mut cur));
                }
                any = false;
            }
            c => cur.push(c),
        }
    }
    if any || !cur.is_empty() {
        out.push(cur);
    }
    out
}

fn join_args(args: &[String]) -> String {
    args.iter()
        .map(|a| if a.is_empty() || a.contains(char::is_whitespace) { format!("\"{a}\"") } else { a.clone() })
        .collect::<Vec<_>>()
        .join(" ")
}

fn first_upper(s: &str) -> String {
    let mut c = s.chars();
    c.next().map(|f| f.to_uppercase().chain(c).collect()).unwrap_or_default()
}

fn rule_to_edit(index: i32, r: &Rule) -> RuleEdit {
    let s = |o: &Option<String>| SharedString::from(o.clone().unwrap_or_default());
    let pos = |list: &[&str], v: &Option<String>| {
        v.as_deref().and_then(|v| list.iter().position(|x| !x.is_empty() && x.eq_ignore_ascii_case(v))).unwrap_or(0) as i32
    };
    RuleEdit {
        index,
        name: r.name.clone().into(),
        enabled: r.enabled,
        url: s(&r.when.url),
        host: s(&r.when.host),
        file_name: s(&r.when.name),
        min_mb: r.when.min_size.map(mb).unwrap_or_default().into(),
        max_mb: r.when.max_size.map(mb).unwrap_or_default().into(),
        mime: s(&r.when.mime),
        source_index: pos(&RULE_SOURCES, &r.when.source),
        folder: s(&r.then.folder),
        category_index: pos(&RULE_CATEGORIES, &r.then.category),
        rename: s(&r.then.rename),
        start_paused: r.then.start_paused == Some(true),
        dup_index: pos(&RULE_DUPS, &r.then.on_duplicate),
        user_agent: s(&r.then.user_agent),
        stop: r.stop,
        post_extract: r.then.post.iter().any(|a| matches!(a, PostAction::Extract { .. })),
        post_delete_archive: r.then.post.iter().any(|a| matches!(a, PostAction::Extract { delete_archive: true })),
        post_open: r.then.post.contains(&PostAction::Open),
        post_move: r
            .then
            .post
            .iter()
            .find_map(|a| if let PostAction::Move { folder } = a { Some(folder.clone()) } else { None })
            .unwrap_or_default()
            .into(),
        post_run: r
            .then
            .post
            .iter()
            .find_map(|a| if let PostAction::Run { program, .. } = a { Some(program.clone()) } else { None })
            .unwrap_or_default()
            .into(),
        post_args: r
            .then
            .post
            .iter()
            .find_map(|a| if let PostAction::Run { args, .. } = a { Some(join_args(args)) } else { None })
            .unwrap_or_default()
            .into(),
        post_webhook: r
            .then
            .post
            .iter()
            .find_map(|a| if let PostAction::Webhook { url } = a { Some(url.clone()) } else { None })
            .unwrap_or_default()
            .into(),
    }
}

/// Form → rule. Keeps fields the form doesn't show (extra headers, replacements).
fn edit_to_rule(e: &RuleEdit, base: Option<&Rule>) -> Result<Rule, String> {
    let opt = |s: &SharedString| Some(s.trim().to_string()).filter(|s| !s.is_empty());
    let size = |s: &SharedString, what: &str| -> Result<Option<u64>, String> {
        let t = s.trim().replace(',', ".");
        if t.is_empty() {
            return Ok(None);
        }
        t.parse::<f64>()
            .ok()
            .filter(|v| v.is_finite() && *v >= 0.0)
            .map(|v| Some((v * 1_048_576.0).round() as u64))
            .ok_or_else(|| trf!("{what} must be a number of megabytes", what = what))
    };
    let pick = |list: &[&str], i: i32| list.get(i.max(0) as usize).filter(|v| !v.is_empty()).map(|v| v.to_string());
    let base = base.cloned().unwrap_or_default();
    // The box shows sizes to 0.1 MB: an untouched one keeps the exact saved size.
    let kept_size = |s: &SharedString, saved: Option<u64>, what: &str| {
        if s.trim() == saved.map(mb).unwrap_or_default() { Ok(saved) } else { size(s, what) }
    };
    // The form edits one of each kind; anything else (e.g. Copy from the CLI) is kept.
    let mut post = Vec::new();
    if e.post_extract {
        post.push(PostAction::Extract { delete_archive: e.post_delete_archive });
    }
    if let Some(folder) = opt(&e.post_move) {
        post.push(PostAction::Move { folder });
    }
    post.extend(base.then.post.iter().filter(|a| matches!(a, PostAction::Copy { .. })).cloned());
    if e.post_open {
        post.push(PostAction::Open);
    }
    if let Some(program) = opt(&e.post_run) {
        post.push(PostAction::Run { program, args: split_args(&e.post_args) });
    }
    if let Some(url) = opt(&e.post_webhook) {
        post.push(PostAction::Webhook { url });
    }
    Ok(Rule {
        name: e.name.trim().to_string(),
        enabled: if e.index < 0 { true } else { e.enabled },
        when: RuleMatch {
            url: opt(&e.url),
            host: opt(&e.host),
            name: opt(&e.file_name),
            min_size: kept_size(&e.min_mb, base.when.min_size, &tr("Size at least"))?,
            max_size: kept_size(&e.max_mb, base.when.max_size, &tr("At most"))?,
            mime: opt(&e.mime),
            source: pick(&RULE_SOURCES, e.source_index),
            ..base.when
        },
        then: RuleActions {
            folder: opt(&e.folder),
            category: pick(&RULE_CATEGORIES, e.category_index),
            rename: opt(&e.rename),
            start_paused: e.start_paused.then_some(true),
            on_duplicate: pick(&RULE_DUPS, e.dup_index),
            user_agent: opt(&e.user_agent),
            post,
            ..base.then
        },
        stop: e.stop,
    })
}

fn describe_outcome(o: &RuleOutcome) -> String {
    if o.matched.is_empty() {
        return tr("No rule matches this link.");
    }
    let mut lines = vec![trf!("Matches: {}", o.matched.join(", "))];
    if let Some(f) = &o.folder {
        lines.push(trf!("Folder:   {}", f));
    }
    if let Some(n) = &o.file_name {
        lines.push(trf!("Name:     {}", n));
    }
    if let Some(c) = &o.category {
        lines.push(trf!("Category: {}", tr(c)));
    }
    if o.start_paused == Some(true) {
        lines.push(tr("Added paused"));
    }
    if let Some(d) = &o.on_duplicate {
        lines.push(trf!("Duplicates: {}", d));
    }
    if !o.post.is_empty() {
        lines.push(trf!("When done: {}", post_summary(&o.post)));
    }
    lines.join("\n")
}

/// Does the download being confirmed duplicate something? Returns (kind, text, existing id):
/// kind 0 = no, 1 = already downloaded, 2 = already in the list (unfinished), 3 = file on disk.
/// `on_disk` answers whether a file exists (on the UI thread: from `disk_seen`, never the disk).
fn find_duplicate(all: &BTreeMap<i64, DownloadInfo>, d: &DownloadInfo, mut on_disk: impl FnMut(&std::path::Path) -> bool) -> (i32, String, Option<i64>) {
    let key = |u: &str| u.trim().split('#').next().unwrap_or("").to_string();
    let same_name = |o: &DownloadInfo| {
        o.dest_dir.trim_end_matches(['/', '\\']).eq_ignore_ascii_case(d.dest_dir.trim_end_matches(['/', '\\']))
            && o.file_name.is_some()
            && o.file_name.as_deref().map(str::to_lowercase) == d.file_name.as_deref().map(str::to_lowercase)
    };
    let other = all
        .values()
        .filter(|o| o.id != d.id)
        .find(|o| key(&o.url) == key(&d.url))
        .or_else(|| all.values().filter(|o| o.id != d.id).find(|o| same_name(o)));
    if let Some(o) = other {
        return if o.status == Status::Completed {
            let when = o.completed_at.map(ago).unwrap_or_else(|| tr("earlier"));
            let size = o.total.map(|t| format!(" ({})", human(t as f64))).unwrap_or_default();
            (1, trf!("You downloaded this file {when}{size}.", when = when, size = size), Some(o.id))
        } else {
            {
            // Mid-sentence status in lower case, except where nouns keep their capital.
            let status = if i18n::language() == "de" { status_text(o.status) } else { status_text(o.status).to_lowercase() };
            (2, trf!("This file is already in your list: {} at {}.", status, percent_of(o)), Some(o.id))
        }
        };
    }
    if let Some(n) = d.file_name.as_deref().filter(|n| !n.is_empty())
        && on_disk(&std::path::Path::new(&d.dest_dir).join(n))
    {
        return (3, trf!("A file named “{}” is already in this folder.", n), None);
    }
    (0, String::new(), None)
}

/// Whether a row's file (or torrent folder) is no longer where the row says.
fn files_moved(d: &DownloadInfo) -> bool {
    d.file_path.as_deref().is_some_and(|p| !std::path::Path::new(p).exists())
}

/// `name` usable as a Windows file name (a starting point for a save dialog).
fn windows_file_name(name: &str) -> String {
    let s: String = name.chars().map(|c| if matches!(c, '<' | '>' | ':' | '"' | '/' | '\\' | '|' | '?' | '*') || c.is_control() { '_' } else { c }).collect();
    let s = s.trim().trim_end_matches('.').to_string();
    if s.is_empty() { "download".into() } else { s }
}

/// "Locate files…": ask which folder a row's files are in now.
fn locate_folder(d: &DownloadInfo) -> Option<String> {
    let mut f = rfd::FileDialog::new().set_title(trf!("Where is “{}” now?", d.display_name()));
    if std::path::Path::new(&d.dest_dir).is_dir() {
        f = f.set_directory(&d.dest_dir);
    }
    f.pick_folder().map(|p| p.to_string_lossy().into_owned())
}

/// A folder picker starting at `current`; `current` again if nothing was picked.
fn browse_folder(current: &str) -> SharedString {
    let mut d = rfd::FileDialog::new();
    if !current.is_empty() {
        d = d.set_directory(current);
    }
    d.pick_folder().map(|p| p.to_string_lossy().into_owned().into()).unwrap_or_else(|| current.into())
}

/// With the Add dialog's answer for a held download: its queue, and "Don't show for
/// browser downloads".
fn confirm_extras(ui: &AppWindow, id: i64, send: &impl Fn(Cmd)) {
    let a = ui.global::<Adding>();
    let (queue, current) = with_state(|st| (st.queues.get(a.get_queue_index().max(0) as usize).map(|q| q.id.clone()), st.all.get(&id).map(|d| d.queue.clone())));
    if let Some(q) = queue.filter(|q| Some(q) != current.as_ref()) {
        send(Cmd::MoveToQueue(vec![id], q));
    }
    if a.get_stop_asking() {
        a.set_stop_asking(false);
        with_state(|st| st.update_settings(|s| s.ask_before_download = false));
    }
}

fn finish_confirm(ui: &AppWindow) {
    with_state(|st| {
        st.confirm_current = None;
        st.confirm_dup = None;
    });
    ui.set_show_confirm(false);
    show_next_confirm(ui);
}

fn bring_to_front(ui: &AppWindow) {
    use slint::winit_030::WinitWindowAccessor;
    let _ = ui.show();
    ui.window().with_winit_window(|w| {
        w.set_minimized(false);
        w.focus_window();
    });
}

fn tools_text(t: &ToolsStatus) -> String {
    let y = if t.ytdlp.is_some() { tr("yt-dlp installed") } else { tr("yt-dlp will be installed on first video download") };
    let f = if t.ffmpeg.is_some() {
        tr("ffmpeg found (merges separate audio/video, converts streams to MP4)")
    } else {
        tr("ffmpeg not found — streams are saved as .ts and video pages use single-file formats")
    };
    let d = if t.deno.is_some() { tr("Deno installed (YouTube)") } else { tr("Deno will be installed on first YouTube download") };
    trf!("Helpers: {}; {}.", y, format!("{f}; {d}"))
}

/// The Site Grabber dialog's choices as crawl options (sizes typed in MB).
fn crawl_options(g: &SiteGrab) -> (String, sdm_proto::grab::CrawlOptions) {
    let mb = |s: &SharedString| s.trim().replace(',', ".").parse::<f64>().ok().filter(|v| *v > 0.0 && v.is_finite()).map(|v| (v * 1024.0 * 1024.0) as u64);
    let opts = sdm_proto::grab::CrawlOptions {
        depth: g.depth.clamp(0, sdm_proto::grab::CRAWL_MAX_DEPTH as i32) as u32,
        same_site: g.same_site,
        subdomains: g.subdomains && g.same_site,
        robots: g.robots,
        include: sdm_proto::grab::split_masks(&g.include),
        exclude: sdm_proto::grab::split_masks(&g.exclude),
        max_pages: g.max_pages.clamp(1, sdm_proto::grab::CRAWL_MAX_PAGES as i32) as usize,
        min_size: mb(&g.min_mb),
        max_size: mb(&g.max_mb),
    };
    (g.url.trim().to_string(), opts)
}

fn looks_like_video_page(url: &str) -> bool {
    const HOSTS: [&str; 10] = [
        "youtube.com", "youtu.be", "vimeo.com", "dailymotion.com", "twitch.tv", "tiktok.com", "instagram.com",
        "facebook.com", "x.com", "twitter.com",
    ];
    let host = url.split("://").nth(1).and_then(|r| r.split(['/', '?']).next()).unwrap_or("").to_ascii_lowercase();
    HOSTS.iter().any(|h| host == *h || host.ends_with(&format!(".{h}")))
}

/// Closest "Move to History" choice for a number of days.
fn history_index(days: u32) -> i32 {
    if days == 0 {
        return 0;
    }
    HISTORY_DAYS.iter().position(|&d| d >= days).unwrap_or(HISTORY_DAYS.len() - 1) as i32
}

/// (adapter name, label) choices for "download only through this adapter": adapters that
/// are up (VPNs first), plus the chosen one if it isn't connected right now.
fn adapter_choices(bound: Option<&str>, list: &[sdm_platform::Adapter]) -> Vec<(String, String)> {
    let mut up: Vec<&sdm_platform::Adapter> = list.iter().filter(|a| a.up).collect();
    up.sort_by_key(|a| (!a.vpn, a.name.to_lowercase()));
    let mut out: Vec<(String, String)> = up
        .iter()
        .map(|a| {
            let ip = a.addrs.first().map(|i| i.to_string()).unwrap_or_default();
            let label = if a.vpn { format!("{} (VPN) · {ip}", a.name) } else { format!("{} · {ip}", a.name) };
            (a.name.clone(), label)
        })
        .collect();
    if let Some(b) = bound.filter(|b| !b.trim().is_empty())
        && !out.iter().any(|(n, _)| n == b)
    {
        out.push((b.to_string(), trf!("{} (not connected)", b)));
    }
    out
}

fn settings_to_ui(s: &Settings, theme: i32, cjk_font: bool, language: &str) -> SettingsData {
    let adapters = adapter_choices(s.bind_adapter.as_deref(), &sdm_platform::adapters());
    SettingsData {
        download_dir: s.download_dir.clone().into(),
        max_active: s.max_active_downloads as i32,
        max_connections: s.max_connections as i32,
        speed_limit_kb: (s.global_speed_limit / 1024) as i32,
        category_folders: s.use_category_folders,
        notify: s.notify_on_complete,
        prevent_sleep: s.prevent_sleep,
        start_paused: s.start_paused,
        per_server: s.max_connections_per_server as i32,
        max_height_index: HEIGHTS.iter().position(|&h| h == s.media_max_height).unwrap_or(0) as i32,
        ask_before: s.ask_before_download,
        autostart: s.start_with_windows,
        clipboard: s.clipboard_monitor,
        finish_index: FINISH.iter().position(|f| *f == s.finish_action).unwrap_or(0) as i32,
        sched_enabled: s.schedule_enabled,
        alt_sched: s.alt_schedule,
        alt_from: s.alt_schedule_from.clone().into(),
        alt_to: s.alt_schedule_to.clone().into(),
        alt_days_index: ALT_DAYS.iter().position(|d| *d == s.alt_schedule_days).unwrap_or(0) as i32,
        sched_start: s.schedule_start.clone().into(),
        sched_stop: s.schedule_stop.clone().into(),
        min_size_kb: (s.capture_min_size / 1024).min(i32::MAX as u64) as i32,
        extensions: s.capture_extensions.join(", ").into(),
        skip_sites: s.capture_skip_sites.join("\n").into(),
        watch_folders: s.watch_folders.join("\n").into(),
        history_index: history_index(s.history_after_days),
        extract_archives: s.extract_archives,
        delete_archive: s.delete_archive_after_extract,
        archive_passwords: s.archive_passwords.join("\n").into(),
        allowed_programs: s.allowed_programs.join("\n").into(),
        adapter_index: adapters.iter().position(|(n, _)| Some(n.as_str()) == s.bind_adapter.as_deref()).map_or(0, |i| i as i32 + 1),
        adapter_names: Rc::new(VecModel::from(adapters.iter().map(|(n, _)| SharedString::from(n.as_str())).collect::<Vec<_>>())).into(),
        adapter_labels: Rc::new(VecModel::from(
            std::iter::once(SharedString::from(tr("Any adapter (normal)"))).chain(adapters.iter().map(|(_, l)| SharedString::from(l.as_str()))).collect::<Vec<_>>(),
        ))
        .into(),
        kill_switch: s.kill_switch,
        sounds: s.play_sounds,
        quota_hour: s.quota_hour_mb.min(i32::MAX as u64) as i32,
        quota_day: s.quota_day_mb.min(i32::MAX as u64) as i32,
        web_enabled: s.web_enabled,
        web_lan: s.web_bind.trim() != "127.0.0.1" && !s.web_bind.trim().is_empty(),
        web_port: if s.web_port == 0 { 4180 } else { s.web_port as i32 },
        web_link: web_link(s).into(),
        web_new_token: false,
        update_feed: s.update_feed_url.clone().into(),
        update_auto: s.update_auto,
        metered_index: METERED.iter().position(|m| *m == s.metered_action).unwrap_or(0) as i32,
        t_boost: s.torrent_boost,
        t_fixed_port: s.torrent_port != 0,
        t_port: s.torrent_port as i32,
        t_upnp: s.torrent_upnp,
        t_natpmp: s.torrent_natpmp,
        t_dht: s.torrent_dht,
        t_pex: s.torrent_pex,
        t_lsd: s.torrent_lsd,
        t_enc_index: ENCRYPTION.iter().position(|e| *e == s.torrent_encryption).unwrap_or(0) as i32,
        t_utp: s.torrent_utp,
        t_max_conn: s.torrent_max_connections.min(i32::MAX as u32) as i32,
        t_up_kb: (s.torrent_upload_limit / 1024).min(i32::MAX as u64) as i32,
        t_up_auto: s.torrent_upload_auto,
        t_seed: s.torrent_seed,
        t_seed_ratio: ratio_text(s.torrent_seed_ratio).into(),
        t_seed_minutes: s.torrent_seed_minutes.min(i32::MAX as u32) as i32,
        t_ip_filter: s.torrent_ip_filter.clone().unwrap_or_default().into(),
        t_anonymous: s.torrent_anonymous,
        t_trackers: s.torrent_extra_trackers.join("\n").into(),
        audio_format_index: ["", "mp3", "m4a", "opus"].iter().position(|f| *f == s.media_audio_format).unwrap_or(0) as i32,
        subtitles: s.media_subtitles,
        sub_langs: s.media_sub_langs.clone().into(),
        sponsorblock: !s.media_sponsorblock.trim().is_empty(),
        embed_metadata: s.media_embed_metadata,
        proxy_mode_index: ["auto", "none", "manual", "pac"].iter().position(|m| *m == s.proxy_mode).unwrap_or(0) as i32,
        proxy: s.proxy.clone().unwrap_or_default().into(),
        proxy_pac: s.proxy_pac_url.clone().unwrap_or_default().into(),
        theme_index: theme,
        cjk_font,
        language_index: i18n::choice_codes().iter().position(|c| *c == language).unwrap_or(0) as i32,
        language_labels: Rc::new(VecModel::from(i18n::choice_labels().into_iter().map(SharedString::from).collect::<Vec<_>>())).into(),
    }
}

/// One entry per line; blank lines dropped. Passwords keep their spaces; paths are trimmed
/// and lose surrounding quotes.
fn lines(text: &str, paths: bool) -> Vec<String> {
    text.lines()
        .map(|l| if paths { l.trim().trim_matches('"').trim().to_string() } else { l.trim_end_matches('\r').to_string() })
        .filter(|l| !l.trim().is_empty())
        .collect()
}

/// The web UI's sign-in link (the token after `#` never reaches the server's logs).
fn web_link(s: &Settings) -> String {
    if !s.web_enabled || s.web_token.is_empty() {
        return String::new();
    }
    let host = match s.web_bind.trim() {
        "" | "127.0.0.1" => "127.0.0.1".to_string(),
        "0.0.0.0" | "::" => std::env::var("COMPUTERNAME").map(|n| n.to_ascii_lowercase()).unwrap_or_else(|_| "localhost".into()),
        b => b.to_string(),
    };
    let port = if s.web_port == 0 { 4180 } else { s.web_port };
    format!("http://{host}:{port}/#token={}", s.web_token)
}

/// Alternative-speed schedule days: every day, weekdays, weekends (Monday = bit 0).
const ALT_DAYS: [u8; 3] = [0x7f, 0x1f, 0x60];

/// "H:MM" or "HH:MM" as "HH:MM"; anything else keeps `old`.
fn hhmm_or(text: &str, old: &str) -> String {
    let t = text.trim();
    match t.split_once(':').map(|(h, m)| (h.trim().parse::<u32>(), m.trim().parse::<u32>())) {
        Some((Ok(h), Ok(m))) if h < 24 && m < 60 => format!("{h:02}:{m:02}"),
        _ => old.to_string(),
    }
}

/// "On a metered connection" choices, in the order of the Settings combo box.
const METERED: [&str; 3] = ["keep", "no_new", "pause"];

/// Torrent encryption choices, in the order of the Settings combo box.
const ENCRYPTION: [&str; 3] = ["prefer", "require", "off"];

/// A seeding ratio as the box shows it: "1.0", "2.5", "0".
fn ratio_text(r: f64) -> String {
    if !r.is_finite() || r <= 0.0 {
        "0".into()
    } else if (r * 10.0).fract() == 0.0 {
        format!("{r:.1}")
    } else {
        format!("{r:.2}").trim_end_matches('0').to_string()
    }
}

/// The ratio box's text ("1,5" works too); `None` for anything that isn't a number.
fn parse_ratio(t: &str) -> Option<f64> {
    let r: f64 = t.trim().replace(',', ".").parse().ok()?;
    (r.is_finite() && r >= 0.0).then_some(r.min(1000.0))
}

/// The staged tracker list plus `new` ones it lacks (compared without case or a trailing
/// slash); returns the text and how many were added.
fn merge_tracker_lines(current: &str, new: &[String]) -> (String, usize) {
    let key = |u: &str| u.trim().trim_end_matches('/').to_ascii_lowercase();
    let mut lines: Vec<String> = current.lines().map(str::trim).filter(|l| !l.is_empty()).map(String::from).collect();
    let mut added = 0;
    for t in new {
        if !lines.iter().any(|l| key(l) == key(t)) {
            lines.push(t.clone());
            added += 1;
        }
    }
    (lines.join("\n"), added)
}

/// A port no program uses now, for TCP and UDP alike, outside the range Windows hands out
/// for outgoing connections (49152 and up). 0 if none was found.
fn random_free_port() -> i32 {
    let mut seed = SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_nanos() as u64).unwrap_or(1) | 1;
    for _ in 0..50 {
        seed ^= seed << 13;
        seed ^= seed >> 7;
        seed ^= seed << 17;
        let p = 20000 + (seed % 29000) as u16;
        let free = std::net::TcpListener::bind(("0.0.0.0", p)).is_ok() && std::net::UdpSocket::bind(("0.0.0.0", p)).is_ok();
        if free {
            return p as i32;
        }
    }
    0
}

/// The status line in Settings › Torrents, from `torrent.network` and the saved settings.
fn torrent_net_view(n: &sdm_proto::live::TorrentNetwork, s: &Settings) -> TorrentNetView {
    let mapping = s.torrent_upnp || s.torrent_natpmp;
    let port = n.listen_port.or((s.torrent_port != 0).then_some(s.torrent_port));
    let (mut severity, text, mut hint) = if !n.running {
        ("info", tr("The torrent engine starts with your first torrent."), String::new())
    } else if let Some(e) = &n.listen_error {
        let p = port.map(|p| p.to_string()).unwrap_or_default();
        ("error", trf!("Can't use port {}: {}", p, e), tr("Another program may be using it. Pick another port."))
    } else {
        let p = port.map(|p| p.to_string()).unwrap_or_else(|| "?".into());
        match n.reachability.as_str() {
            "reachable" => ("success", trf!("Port {} · reachable: peers have connected to you", p), String::new()),
            "mapped" => {
                let by = n.mapped_by.clone().unwrap_or_else(|| "UPnP".into());
                let text = match n.external_port.filter(|e| Some(*e) != port) {
                    Some(ext) => trf!("Port {} · forwarded by your router ({}, outside port {})", p, by, ext),
                    None => trf!("Port {} · forwarded by your router ({})", p, by),
                };
                ("success", text, String::new())
            }
            "mapped_unreached" => (
                "warning",
                trf!("Port {} · forwarded by your router, but no peer has connected in", p),
                tr("Your provider may share one internet address among customers (CGNAT), so the router's forwarding doesn't reach you. Downloads still work through peers you connect to; asking the provider for a public IP address or using a VPN with port forwarding lets peers connect in."),
            ),
            "not_reachable" if mapping => (
                "warning",
                trf!("Port {} · peers can't connect to you", p),
                trf!("Your router didn't forward the port. Turn on UPnP in the router's settings, or forward port {} (TCP and UDP) to this PC yourself.", p),
            ),
            "not_reachable" => (
                "warning",
                trf!("Port {} · peers can't connect to you", p),
                trf!("Turn on UPnP or NAT-PMP above, or forward port {} (TCP and UDP) to this PC on your router.", p),
            ),
            _ => ("info", trf!("Port {} · checking whether peers can reach you…", p), String::new()),
        }
    };
    let firewall_fix = matches!(n.firewall.as_str(), "blocked" | "no_rule");
    let fw = match n.firewall.as_str() {
        "blocked" => tr("Windows Firewall blocks incoming connections to the torrent engine."),
        "no_rule" => tr("Windows Firewall has no rule for the torrent engine yet, so it may block peers."),
        _ => String::new(),
    };
    if !fw.is_empty() {
        hint = if hint.is_empty() { fw } else { format!("{fw} {hint}") };
        if n.firewall == "blocked" && severity != "error" {
            severity = "warning";
        }
    }
    TorrentNetView { severity: severity.into(), text: text.into(), hint: hint.into(), firewall_fix }
}

fn apply_torrent_network(ui: &AppWindow, n: &sdm_proto::live::TorrentNetwork) {
    let s = STATE.with(|st| st.borrow().as_ref().map(|st| st.settings.clone())).unwrap_or_default();
    let prefs = ui.global::<Prefs>();
    prefs.set_t_net(torrent_net_view(n, &s));
    prefs.set_t_listen_port(n.listen_port.map_or(0, i32::from));
    // With the automatic port, the (disabled) port box shows the one in use. `same` ignores
    // the port while it isn't fixed, so this never counts as an unsaved change.
    if let Some(p) = n.listen_port.map(i32::from) {
        let show = |mut d: SettingsData| (!d.t_fixed_port && d.t_port != p).then(|| {
            d.t_port = p;
            d
        });
        if let Some(d) = show(prefs.get_saved()) {
            prefs.set_saved(d);
        }
        if let Some(d) = show(prefs.get_staged()) {
            prefs.set_staged(d);
        }
        if let Some(d) = show(prefs.get_base()) {
            prefs.set_base(d);
        }
    }
}

/// A field the form can't show exactly (a byte count that isn't whole KB, a height or a
/// choice that isn't in the list, a port below 1024): `base` while the form still shows
/// what `base` looks like there (the field wasn't touched), else the form's value.
fn kept<T, U: PartialEq>(base: T, shown: U, form: U, from_form: impl FnOnce(U) -> T) -> T {
    if shown == form { base } else { from_form(form) }
}

/// A choice from `list` by the form's index, keeping `base` (even a value not in the list)
/// while the index is the one `base` shows as.
fn kept_choice(list: &[&str], base: &str, index: i32, default: &str) -> String {
    let shown = list.iter().position(|x| *x == base).unwrap_or(0) as i32;
    kept(base.to_string(), shown, index, |i| list.get(i.max(0) as usize).copied().unwrap_or(default).to_string())
}

/// Bytes shown as whole KB (settings_to_ui), back to bytes.
fn kept_kb(base: u64, form_kb: i32) -> u64 {
    kept(base, (base / 1024).min(i32::MAX as u64) as i32, form_kb, |kb| kb.max(0) as u64 * 1024)
}

fn settings_from_ui(base: &Settings, d: &SettingsData) -> Settings {
    let exts: Vec<String> = d
        .extensions
        .split([',', ' ', ';', '\n'])
        .map(|e| e.trim().trim_start_matches('.').to_ascii_lowercase())
        .filter(|e| !e.is_empty())
        .collect();
    Settings {
        download_dir: d.download_dir.to_string(),
        max_active_downloads: d.max_active.max(1) as u32,
        max_connections: d.max_connections.max(1) as u32,
        global_speed_limit: kept_kb(base.global_speed_limit, d.speed_limit_kb),
        use_category_folders: d.category_folders,
        notify_on_complete: d.notify,
        prevent_sleep: d.prevent_sleep,
        start_paused: d.start_paused,
        max_connections_per_server: d.per_server.max(1) as u32,
        media_max_height: kept(base.media_max_height, HEIGHTS.iter().position(|&h| h == base.media_max_height).unwrap_or(0) as i32, d.max_height_index, |i| {
            HEIGHTS.get(i.max(0) as usize).copied().unwrap_or(0)
        }),
        ask_before_download: d.ask_before,
        start_with_windows: d.autostart,
        clipboard_monitor: d.clipboard,
        finish_action: kept_choice(&FINISH, &base.finish_action, d.finish_index, "none"),
        schedule_enabled: d.sched_enabled,
        alt_schedule: d.alt_sched,
        alt_schedule_from: hhmm_or(&d.alt_from, &base.alt_schedule_from),
        alt_schedule_to: hhmm_or(&d.alt_to, &base.alt_schedule_to),
        // Keep custom days (set from the CLI) unless another choice was picked.
        alt_schedule_days: if ALT_DAYS.iter().position(|x| *x == base.alt_schedule_days).unwrap_or(0) as i32 == d.alt_days_index {
            base.alt_schedule_days
        } else {
            ALT_DAYS.get(d.alt_days_index.max(0) as usize).copied().unwrap_or(0x7f)
        },
        schedule_start: d.sched_start.trim().to_string(),
        schedule_stop: d.sched_stop.trim().to_string(),
        capture_min_size: kept_kb(base.capture_min_size, d.min_size_kb),
        capture_extensions: if exts.is_empty() { base.capture_extensions.clone() } else { exts },
        watch_folders: lines(&d.watch_folders, true),
        capture_skip_sites: lines(&d.skip_sites, true).into_iter().map(|l| l.to_ascii_lowercase()).collect(),
        extract_archives: d.extract_archives,
        delete_archive_after_extract: d.delete_archive,
        archive_passwords: lines(&d.archive_passwords, false),
        bind_adapter: (d.adapter_index > 0).then(|| d.adapter_names.row_data(d.adapter_index as usize - 1)).flatten().map(|n| n.to_string()),
        kill_switch: d.kill_switch,
        play_sounds: d.sounds,
        quota_hour_mb: d.quota_hour.max(0) as u64,
        quota_day_mb: d.quota_day.max(0) as u64,
        web_enabled: d.web_enabled,
        // A specific address (set from the CLI) stays while the "LAN" switch isn't changed.
        web_bind: kept(base.web_bind.clone(), base.web_bind.trim() != "127.0.0.1" && !base.web_bind.trim().is_empty(), d.web_lan, |lan| {
            if lan { "0.0.0.0".into() } else { "127.0.0.1".into() }
        }),
        web_port: kept(base.web_port, if base.web_port == 0 { 4180 } else { base.web_port as i32 }, d.web_port, |p| p.clamp(1024, 65535) as u16),
        // An empty token makes the service create a new one (everyone signs in again).
        web_token: if d.web_new_token { String::new() } else { base.web_token.clone() },
        update_feed_url: d.update_feed.trim().to_string(),
        update_auto: d.update_auto,
        metered_action: kept_choice(&METERED, &base.metered_action, d.metered_index, "keep"),
        torrent_boost: d.t_boost,
        torrent_port: if !d.t_fixed_port {
            0
        } else if base.torrent_port != 0 && d.t_port == base.torrent_port as i32 {
            base.torrent_port
        } else {
            d.t_port.clamp(1024, 65535) as u16
        },
        torrent_upnp: d.t_upnp,
        torrent_natpmp: d.t_natpmp,
        torrent_dht: d.t_dht,
        torrent_pex: d.t_pex,
        torrent_lsd: d.t_lsd,
        torrent_encryption: kept_choice(&ENCRYPTION, &base.torrent_encryption, d.t_enc_index, "prefer"),
        torrent_utp: d.t_utp,
        torrent_max_connections: d.t_max_conn.max(0) as u32,
        torrent_upload_limit: kept_kb(base.torrent_upload_limit, d.t_up_kb),
        torrent_upload_auto: d.t_up_auto,
        torrent_seed: d.t_seed,
        torrent_seed_ratio: if d.t_seed_ratio == ratio_text(base.torrent_seed_ratio) {
            base.torrent_seed_ratio
        } else {
            parse_ratio(&d.t_seed_ratio).unwrap_or(base.torrent_seed_ratio)
        },
        torrent_seed_minutes: d.t_seed_minutes.max(0) as u32,
        torrent_ip_filter: Some(d.t_ip_filter.trim().trim_matches('"').trim().to_string()).filter(|p| !p.is_empty()),
        torrent_anonymous: d.t_anonymous,
        torrent_extra_trackers: lines(&d.t_trackers, true),
        media_audio_format: kept_choice(&["", "mp3", "m4a", "opus"], &base.media_audio_format, d.audio_format_index, ""),
        media_subtitles: d.subtitles,
        media_sub_langs: Some(d.sub_langs.trim().to_string()).filter(|l| !l.is_empty()).unwrap_or_else(|| "en.*".into()),
        // Keep a custom category list set elsewhere; the switch turns the usual ones on/off.
        media_sponsorblock: match (d.sponsorblock, base.media_sponsorblock.trim().is_empty()) {
            (true, true) => "sponsor,selfpromo,interaction".into(),
            (true, false) => base.media_sponsorblock.clone(),
            (false, _) => String::new(),
        },
        media_embed_metadata: d.embed_metadata,
        proxy_mode: kept_choice(&["auto", "none", "manual", "pac"], &base.proxy_mode, d.proxy_mode_index, "auto"),
        proxy: Some(d.proxy.trim().to_string()).filter(|p| !p.is_empty()),
        proxy_pac_url: Some(d.proxy_pac.trim().to_string()).filter(|p| !p.is_empty()),
        allowed_programs: lines(&d.allowed_programs, true),
        // Keep a custom value (set from the CLI) unless the user picked another choice.
        history_after_days: if d.history_index == history_index(base.history_after_days) {
            base.history_after_days
        } else {
            HISTORY_DAYS.get(d.history_index.max(0) as usize).copied().unwrap_or(30)
        },
        ..base.clone()
    }
}

fn segs_to_ui(segs: &[Segment], total: Option<u64>) -> Vec<SegView> {
    let total = total.filter(|&t| t > 0).or_else(|| segs.iter().map(|s| s.end).filter(|&e| e != u64::MAX).max());
    let Some(t) = total else { return Vec::new() };
    let t = t as f64;
    segs.iter()
        .filter(|s| s.end != u64::MAX)
        .map(|s| SegView {
            start: (s.start as f64 / t) as f32,
            done: ((s.done - s.start) as f64 / t) as f32,
            width: ((s.end - s.start) as f64 / t) as f32,
            active: s.active,
        })
        .collect()
}

fn props_from(d: &Details) -> PropsData {
    let i = &d.info;
    let headers = d
        .headers
        .iter()
        .map(|(k, v)| {
            // Don't put session secrets on screen in full.
            if k.eq_ignore_ascii_case("cookie") || k.eq_ignore_ascii_case("authorization") {
                format!("{k}: {}", trn!("({n} character hidden)", "({n} characters hidden)", v.len()))
            } else {
                format!("{k}: {v}")
            }
        })
        .collect::<Vec<_>>()
        .join("\n");
    PropsData {
        id: i.id as i32,
        name: i.file_name.clone().unwrap_or_default().into(),
        url: i.url.clone().into(),
        path: i.file_path.clone().unwrap_or_else(|| i.dest_dir.clone()).into(),
        size: i.total.map(|t| trf!("{} ({} bytes)", human(t as f64), t)).unwrap_or_else(|| tr("Unknown")).into(),
        status: status_text(i.status).into(),
        kind: tr(match i.kind.as_str() {
            "hls" => n_!("Video stream (HLS)"),
            "dash" => n_!("Video stream (DASH)"),
            "torrent" => n_!("Torrent"),
            "media" => n_!("Video page (yt-dlp)"),
            _ => n_!("File (HTTP)"),
        })
        .into(),
        added: local_time(i.created_at).into(),
        completed: i.completed_at.map(local_time).unwrap_or_else(|| "—".into()).into(),
        error: i.error.clone().unwrap_or_default().into(),
        checksum: d.checksum.clone().unwrap_or_else(|| "—".into()).into(),
        headers: if headers.is_empty() { tr("(none)").into() } else { headers.into() },
        hash_result: SharedString::new(),
        is_completed: i.status == Status::Completed,
    }
}

fn clipboard_url() -> Option<String> {
    #[cfg(windows)]
    {
        let text: String = clipboard_win::get_clipboard_string().ok()?;
        let urls: Vec<&str> = text.split_whitespace().filter(|t| sdm_proto::is_download_url(t)).collect();
        if urls.is_empty() { None } else { Some(urls.join("\n")) }
    }
    #[cfg(not(windows))]
    None
}

/// Ctrl+V / Add ▾ › Paste links: one link opens the Add dialog with it, several go to the
/// Link Grabber (docs/UI_REDESIGN.md §3.7), none opens an empty Add dialog.
fn paste_links(ui: &AppWindow) {
    let text = clipboard_url().unwrap_or_default();
    let urls: Vec<String> = text.split_whitespace().flat_map(sdm_proto::grab::expand_ranges).filter(|u| !u.is_empty()).collect();
    if urls.len() > 1 {
        let links = urls.into_iter().map(|url| sdm_proto::grab::GrabLink { url, kind: "link".into(), ..Default::default() }).collect();
        with_state(|st| st.send(Cmd::GrabOpen(sdm_proto::grab::Grab { source: "ui".into(), links, ..Default::default() })));
    } else {
        ui.global::<App>().invoke_open_add();
    }
}

/// A local file as a `file:///` link (as the service makes them for `sdm.exe x.torrent`).
fn file_url(p: &std::path::Path) -> Option<String> {
    let abs = std::fs::canonicalize(p).ok()?;
    Some(file_url_of(&abs.to_string_lossy()))
}

/// A file: link for an absolute Windows path. canonicalize gives verbatim paths:
/// `\\?\C:\dir\f` becomes file:///C:/dir/f and `\\?\UNC\server\share\f` (or
/// `\\server\share\f`) file://server/share/f.
fn file_url_of(path: &str) -> String {
    let enc = |s: &str| s.split('/').map(|seg| seg.replace('%', "%25").replace(' ', "%20").replace('#', "%23")).collect::<Vec<_>>().join("/");
    let unc = path.strip_prefix(r"\\?\UNC\").or_else(|| path.strip_prefix(r"\\").filter(|r| !r.starts_with(r"?\") && !r.starts_with(r".\")));
    if let Some(rest) = unc {
        return format!("file://{}", enc(&rest.replace('\\', "/")));
    }
    let local = path.strip_prefix(r"\\?\").unwrap_or(path).replace('\\', "/");
    format!("file:///{}", enc(&local))
}

fn set_clipboard(text: &str) {
    #[cfg(windows)]
    let _ = clipboard_win::set_clipboard_string(text);
    #[cfg(not(windows))]
    let _ = text;
}

// ------------------------------------------------------------------ service link

fn set_disconnected(weak: &slint::Weak<AppWindow>, text: String) {
    let _ = weak.upgrade_in_event_loop(move |ui| {
        ui.set_connected(false);
        ui.set_status_text(text.into());
        refresh_info(&ui);
    });
}

fn status_msg(weak: &slint::Weak<AppWindow>, msg: String) {
    let _ = weak.upgrade_in_event_loop(move |ui| ui.set_status_text(msg.into()));
}

async fn run_command(c: &Client, cmd: Cmd, weak: &slint::Weak<AppWindow>) -> Result<(), IpcError> {
    // One call per download: a failure doesn't stop the rest; the first error is reported.
    let each = |method: &'static str, ids: Vec<i64>, extra: Value| {
        let c = c.clone();
        async move {
            let mut first = None;
            for id in ids {
                let mut p = json!({ "id": id });
                if let (Some(p), Value::Object(extra)) = (p.as_object_mut(), &extra) {
                    p.extend(extra.clone());
                }
                if let Err(e) = c.call::<Value>(method, p).await {
                    first.get_or_insert(e);
                }
            }
            first.map_or(Ok(()), Err)
        }
    };
    match cmd {
        Cmd::Add(reqs) => c.call::<Value>("add_batch", serde_json::to_value(reqs).unwrap()).await.map(|_| ()),
        Cmd::Pause(ids) => each("pause", ids, Value::Null).await,
        Cmd::Resume(ids) => each("resume", ids, Value::Null).await,
        Cmd::Remove(ids, del) => each("remove", ids, json!({ "delete_files": del })).await,
        Cmd::PauseAll => c.call::<Value>("pause_all", Value::Null).await.map(|_| ()),
        Cmd::ResumeAll => c.call::<Value>("resume_all", Value::Null).await.map(|_| ()),
        Cmd::OpenFile(id) => c.call::<Value>("open_file", json!({ "id": id })).await.map(|_| ()),
        Cmd::OpenFolder(id) => c.call::<Value>("open_folder", json!({ "id": id })).await.map(|_| ()),
        Cmd::SetSettings(s) => c.call::<Value>("settings.set", serde_json::to_value(s).unwrap()).await.map(|_| ()),
        Cmd::UpdateSettings(patch, full) => match c.call::<Value>("settings.update", Value::Object(patch)).await {
            Err(e) if method_missing(&e) => c.call::<Value>("settings.set", serde_json::to_value(full).unwrap()).await.map(|_| ()),
            r => r.map(|_| ()),
        },
        Cmd::Refresh(id, url) => c.call::<Value>("refresh_url", json!({ "id": id, "url": url })).await.map(|_| ()),
        Cmd::OpenPages(ids) if ids.len() == 1 => c.call::<Value>("open_page", json!({ "id": ids[0] })).await.map(|_| ()),
        Cmd::OpenPages(ids) => c.call::<Value>("pages.open", json!({ "ids": ids, "at_once": 3 })).await.map(|_| ()),
        Cmd::StopPages => c.call::<Value>("pages.stop", json!({})).await.map(|_| ()),
        Cmd::GrabOpen(g) => c.call::<u64>("grab.open", serde_json::to_value(g).unwrap_or_default()).await.map(|_| ()),
        Cmd::GrabClose(id) => c.call::<Value>("grab.close", json!({ "id": id })).await.map(|_| ()),
        Cmd::GrabCrawl(url, opts) => {
            let mut p = serde_json::to_value(opts).unwrap_or_default();
            p["url"] = json!(url);
            c.call::<u64>("grab.crawl", p).await.map(|_| ())
        }
        Cmd::GrabPlaylist(url) => {
            status_msg(weak, tr("Listing the playlist's videos with yt-dlp…"));
            c.call::<u64>("grab.playlist", json!({ "url": url })).await?;
            status_msg(weak, String::new());
            Ok(())
        }
        Cmd::GrabModel(repo) => {
            status_msg(weak, tr("Reading the model's file list…"));
            c.call::<u64>("grab.model", json!({ "repo": repo })).await?;
            status_msg(weak, String::new());
            Ok(())
        }
        Cmd::TorrentNetwork => {
            // A service from before torrent settings answers with an error: show nothing.
            if let Ok(n) = c.call::<sdm_proto::live::TorrentNetwork>("torrent.network", Value::Null).await {
                let _ = weak.upgrade_in_event_loop(move |ui| apply_torrent_network(&ui, &n));
            }
            Ok(())
        }
        Cmd::TorrentAllowFirewall => {
            let r = c.call::<sdm_proto::live::TorrentNetwork>("torrent.allow_firewall", Value::Null).await;
            let _ = weak.upgrade_in_event_loop(move |ui| {
                ui.global::<Prefs>().set_t_firewall_busy(false);
                match r {
                    Ok(n) => apply_torrent_network(&ui, &n),
                    Err(e) => ui.set_status_text(e.to_string().into()),
                }
            });
            Ok(())
        }
        Cmd::CheckUpdate => {
            let r: Value = c.call("update.check", Value::Null).await?;
            let version = r.get("version").and_then(Value::as_str).map(str::to_string);
            let current = r.get("current").and_then(Value::as_str).unwrap_or("").to_string();
            let _ = weak.upgrade_in_event_loop(move |ui| {
                match &version {
                    Some(v) => ui.set_status_text(trf!("Version {new} is available (you have {current})", new = v, current = current).into()),
                    None => ui.set_status_text(trf!("SDM is up to date ({})", current).into()),
                }
                ui.set_update_ready(version.unwrap_or_default().into());
            });
            Ok(())
        }
        Cmd::ApplyUpdate => {
            status_msg(weak, tr("Installing the update: SDM restarts in a moment…"));
            c.call::<Value>("update.apply", Value::Null).await.map(|_| ())
        }
        Cmd::SpeedLimitOff => {
            let change = sdm_proto::live::SpeedLimitChange { limit: Some(0), alt: Some(false), ..Default::default() };
            c.call::<Value>("speed.set", serde_json::to_value(change).unwrap_or_default()).await?;
            status_msg(weak, tr("Speed limit removed"));
            Ok(())
        }
        Cmd::SpeedSet(change) => {
            let limit: sdm_proto::live::SpeedLimit = c.call("speed.set", serde_json::to_value(change).unwrap_or_default()).await?;
            // Show it at once (the status bar polls once a second).
            let _ = weak.upgrade_in_event_loop(move |ui| {
                if let Some(mut sb) = with_state(|st| st.last_bar.clone()) {
                    sb.speed_limit = limit;
                    // Not a new sample: drop the one apply_status_bar adds.
                    with_state(|st| st.spark.pop_back());
                    apply_status_bar(&ui, &sb);
                }
            });
            Ok(())
        }
        Cmd::FreshTrackers => {
            let r = c.call::<Vec<String>>("torrent.fresh_trackers", Value::Null).await;
            let _ = weak.upgrade_in_event_loop(move |ui| {
                let prefs = ui.global::<Prefs>();
                prefs.set_t_trackers_busy(false);
                match r {
                    Ok(list) => {
                        let mut staged = prefs.get_staged();
                        let (text, added) = merge_tracker_lines(&staged.t_trackers, &list);
                        staged.t_trackers = text.into();
                        prefs.set_staged(staged);
                        ui.set_status_text(trf!("Added {} public trackers; save to use them", added).into());
                    }
                    Err(e) => ui.set_status_text(e.to_string().into()),
                }
            });
            Ok(())
        }
        Cmd::Locate(id, folder) => {
            let dir: String = c.call("locate", json!({ "id": id, "folder": folder })).await?;
            status_msg(weak, trf!("Linked up to the files in {}", dir));
            Ok(())
        }
        Cmd::TorrentRecheck(ids) => {
            let mut failed = None;
            for id in &ids {
                if let Err(e) = c.call::<Value>("torrent.recheck", json!({ "id": id })).await {
                    failed = Some(e);
                }
            }
            match failed {
                // One torrent: say why (e.g. it hasn't started yet).
                Some(e) if ids.len() == 1 => return Err(e),
                _ => status_msg(weak, tr("Checking the files: pieces that fail the check are downloaded again")),
            }
            Ok(())
        }
        Cmd::DownloadAgain(id) => {
            let _: Value = c.call("download_again", json!({ "id": id })).await?;
            let _ = weak.upgrade_in_event_loop(move |_| ROW_CTX.with(|c| {
                c.borrow_mut().missing.remove(&id);
            }));
            status_msg(weak, tr("Downloading again"));
            Ok(())
        }
        Cmd::TorrentReannounce(ids) => {
            let mut failed = None;
            for id in &ids {
                if let Err(e) = c.call::<Value>("torrent.reannounce", json!({ "id": id })).await {
                    failed = Some(e);
                }
            }
            match failed {
                Some(e) if ids.len() == 1 => return Err(e),
                _ => status_msg(weak, tr("Asked the trackers for more peers")),
            }
            Ok(())
        }
        Cmd::TorrentMagnet(ids) => {
            let mut links = Vec::new();
            for id in &ids {
                links.push(c.call::<String>("torrent.magnet", json!({ "id": id })).await?);
            }
            let _ = weak.upgrade_in_event_loop(move |ui| {
                set_clipboard(&links.join("\r\n"));
                ui.set_status_text(tr("Magnet link copied").into());
            });
            Ok(())
        }
        Cmd::TorrentExport(id, path) => {
            let _: Value = c.call("torrent.export", json!({ "id": id, "path": path })).await?;
            let name = std::path::Path::new(&path).file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or(path);
            status_msg(weak, trf!("Saved {}", name));
            Ok(())
        }
        Cmd::TorrentRemoveDeadTrackers(id) => {
            let n: u64 = c.call("torrent.remove_dead_trackers", json!({ "id": id })).await?;
            status_msg(weak, trf!("Removed {} tracker(s) that don't work", n));
            Ok(())
        }
        Cmd::TorrentAddSources(id, text) => {
            let r: Value = c.call("torrent.add_sources", json!({ "id": id, "links": [text] })).await?;
            let (t, m) = (r["trackers"].as_u64().unwrap_or(0), r["mirrors"].as_u64().unwrap_or(0));
            status_msg(weak, trf!("Added {} tracker(s) and {} mirror(s)", t, m));
            Ok(())
        }
        Cmd::SetLimit(ids, limit) => {
            c.call::<Value>("set_limit", json!({ "ids": ids, "limit": limit })).await?;
            status_msg(weak, match limit {
                Some(l) => trf!("Limited to {}", fmt::speed(l as f64)),
                None => tr("No speed limit for this download"),
            });
            Ok(())
        }
        Cmd::TorrentSetSeeding(ids, mode) => {
            let mut failed = None;
            for id in &ids {
                if let Err(e) = c.call::<Value>("torrent.set_seeding", json!({ "id": id, "mode": mode })).await {
                    failed = Some(e);
                }
            }
            match failed {
                // One torrent: say why (e.g. it hasn't started yet).
                Some(e) if ids.len() == 1 => return Err(e),
                _ => status_msg(
                    weak,
                    match mode.as_str() {
                        "always" => tr("Keeps seeding with no ratio or time limit"),
                        "never" => tr("Seeding stopped"),
                        _ => tr("Seeding follows Settings › Torrents"),
                    },
                ),
            }
            Ok(())
        }
        Cmd::TorrentSetFiles(id, wanted) => {
            c.call::<Value>("torrent.set_files", json!({ "id": id, "wanted": wanted })).await?;
            status_msg(weak, tr("Torrent files saved"));
            Ok(())
        }
        Cmd::Watch(id) => {
            status_msg(weak, tr("Opening the player: it starts as soon as the beginning is downloaded…"));
            c.call::<Value>("watch", json!({ "id": id })).await.map(|_| ())
        }
        Cmd::SignIn { host, user, password, remember } => {
            let n: usize = c.call("login.set", json!({ "host": host, "user": user, "password": password, "remember": remember })).await?;
            status_msg(weak, trn!("Signed in to {host}; {n} download restarted", "Signed in to {host}; {n} downloads restarted", n, host = host));
            Ok(())
        }
        Cmd::GrabAdd(a) => {
            let r: sdm_proto::BatchResult = c.call("grab.add", serde_json::to_value(a).unwrap_or_default()).await?;
            let mut msg = trn!("Added {n} download", "Added {n} downloads", r.added.len());
            if let Some(f) = r.failed.first() {
                msg += &trf!(" · {} not added: {}", r.failed.len(), f.error);
            }
            status_msg(weak, msg);
            Ok(())
        }
        Cmd::Confirm { id, name, folder, start, dup, quality } => c
            .call::<Value>(
                "confirm",
                json!({ "id": id, "file_name": name, "dest_dir": folder, "start": start, "on_duplicate": dup, "quality": quality }),
            )
            .await
            .map(|_| ()),
        Cmd::Probe(seq, url) => {
            let r = c.call::<Value>("probe", json!({ "url": url })).await.map_err(|e| e.to_string());
            let _ = weak.upgrade_in_event_loop(move |ui| adding_probed(&ui, seq, &url, r));
            Ok(())
        }
        Cmd::MediaChoicesUrl(seq, url, kind) => {
            let r = c.call::<sdm_proto::MediaChoices>("media.choices", json!({ "url": url, "kind": kind })).await.map_err(|e| e.to_string());
            let _ = weak.upgrade_in_event_loop(move |ui| adding_choices(&ui, seq, &url, r));
            Ok(())
        }
        Cmd::MediaChoices(id) => {
            let r = c.call::<sdm_proto::MediaChoices>("media.choices", json!({ "id": id })).await;
            let _ = weak.upgrade_in_event_loop(move |ui| {
                if with_state(|st| st.confirm_current) != Some(id) {
                    return;
                }
                match r.map(quality_menu) {
                    Ok(Some((labels, keys, picked))) => {
                        with_quality(|q| q.set(id, keys));
                        ui.set_quality_labels(Rc::new(VecModel::from(labels.into_iter().map(SharedString::from).collect::<Vec<_>>())).into());
                        ui.set_quality_index(picked as i32);
                        ui.set_quality_note(SharedString::new());
                    }
                    Ok(None) => ui.set_quality_note(tr("This stream has only one quality.").into()),
                    Err(e) => ui.set_quality_note(trf!("Could not list the qualities: {}", e).into()),
                }
            });
            Ok(())
        }
        Cmd::Details(id) => {
            let d: Details = c.call("details", json!({ "id": id })).await?;
            let _ = weak.upgrade_in_event_loop(move |ui| {
                ui.set_props(props_from(&d));
                ui.set_show_props(true);
            });
            Ok(())
        }
        Cmd::Hash(id) => {
            status_msg(weak, tr("Computing SHA-256…"));
            let h: String = c.call("hash", json!({ "id": id })).await?;
            let _ = weak.upgrade_in_event_loop(move |ui| {
                let mut p = ui.get_props();
                if p.id as i64 == id {
                    p.hash_result = h.into();
                    ui.set_props(p);
                }
                ui.set_status_text(tr("Checksum computed").into());
            });
            Ok(())
        }
        Cmd::SetRules(rules, close_editor) => {
            match c.call::<Vec<Rule>>("rules.set", serde_json::to_value(&rules).unwrap()).await {
                Ok(saved) => {
                    let _ = weak.upgrade_in_event_loop(move |ui| {
                        set_rules(&ui, saved);
                        ui.set_rule_error(SharedString::new());
                        if close_editor {
                            ui.set_show_rule_editor(false);
                        }
                    });
                }
                Err(e) => {
                    // Keep the editor open with the reason; restore the list as saved.
                    let saved: Vec<Rule> = c.call("rules.get", Value::Null).await.unwrap_or_default();
                    let msg = e.to_string();
                    let _ = weak.upgrade_in_event_loop(move |ui| {
                        set_rules(&ui, saved);
                        ui.set_rule_error(msg.into());
                    });
                }
            }
            Ok(())
        }
        Cmd::SetQueues(list) => {
            match c.call::<Vec<Queue>>("queues.set", serde_json::to_value(&list).unwrap()).await {
                Ok(saved) => {
                    let _ = weak.upgrade_in_event_loop(move |ui| {
                        set_queues(&ui, saved);
                        ui.set_queue_error(SharedString::new());
                        ui.global::<Prefs>().set_queue_sel(-1);
                    });
                }
                Err(e) => {
                    let msg = e.to_string();
                    let _ = weak.upgrade_in_event_loop(move |ui| ui.set_queue_error(msg.into()));
                }
            }
            Ok(())
        }
        Cmd::MoveToQueue(ids, queue) => c.call::<Value>("queues.move", json!({ "ids": ids, "queue": queue })).await.map(|_| ()),
        Cmd::ImportIdm | Cmd::ImportFile(_) => {
            let r: Result<sdm_proto::ImportReport, _> = match cmd {
                Cmd::ImportFile(path) => c.call("import.file", json!({ "path": path, "kind": "auto" })).await,
                _ => c.call("import.idm", Value::Null).await,
            };
            let text = match r {
                Ok(rep) => import_summary(&rep),
                Err(e) => e.to_string(),
            };
            transfer_done(weak, text);
            Ok(())
        }
        Cmd::BackupExport(path) => {
            let text = match c.call::<Value>("backup.export", Value::Null).await {
                Ok(b) => match std::fs::write(&path, serde_json::to_vec_pretty(&b).unwrap_or_default()) {
                    Ok(()) => trf!("Saved to {}", path),
                    Err(e) => trf!("Couldn't write {}: {}", path, e),
                },
                Err(e) => e.to_string(),
            };
            transfer_done(weak, text);
            Ok(())
        }
        Cmd::BackupImport(path) => {
            let (text, restored) = match std::fs::read(&path).ok().and_then(|b| serde_json::from_slice::<Value>(&b).ok()) {
                None => (trf!("{} isn't an SDM settings backup", path), false),
                Some(b) => match c.call::<String>("backup.import", b).await {
                    Ok(msg) => (msg, true),
                    Err(e) => (e.to_string(), false),
                },
            };
            if restored {
                // Close Settings: its fields still show the old values, and Save would
                // write them back over the restored ones.
                let msg = text.clone();
                let _ = weak.upgrade_in_event_loop(move |ui| {
                    ui.set_show_settings(false);
                    ui.set_status_text(msg.into());
                });
            }
            if let Ok(rules) = c.call::<Vec<Rule>>("rules.get", Value::Null).await {
                let profiles: Vec<SiteProfile> = c.call("profiles.get", Value::Null).await.unwrap_or_default();
                let _ = weak.upgrade_in_event_loop(move |ui| {
                    set_rules(&ui, rules);
                    set_profiles(&ui, profiles);
                });
            }
            transfer_done(weak, text);
            Ok(())
        }
        Cmd::SetProfiles(list, close_editor) => {
            match c.call::<Vec<SiteProfile>>("profiles.set", serde_json::to_value(&list).unwrap()).await {
                Ok(saved) => {
                    let _ = weak.upgrade_in_event_loop(move |ui| {
                        set_profiles(&ui, saved);
                        ui.set_site_error(SharedString::new());
                        if close_editor {
                            ui.set_show_site_editor(false);
                        }
                    });
                }
                Err(e) => {
                    let saved: Vec<SiteProfile> = c.call("profiles.get", Value::Null).await.unwrap_or_default();
                    let msg = e.to_string();
                    let _ = weak.upgrade_in_event_loop(move |ui| {
                        set_profiles(&ui, saved);
                        ui.set_site_error(msg.into());
                    });
                }
            }
            Ok(())
        }
        Cmd::TestRule(rule, url, name) => {
            let r: Result<RuleOutcome, _> =
                c.call("rules.test", json!({ "url": url, "name": name, "rules": [rule], "source": "browser" })).await;
            let text = match r {
                Ok(o) => describe_outcome(&o),
                Err(e) => e.to_string(),
            };
            let _ = weak.upgrade_in_event_loop(move |ui| ui.set_rule_test_result(text.into()));
            Ok(())
        }
        Cmd::SearchHistory(seq, query) => {
            let rows: Vec<DownloadInfo> = c
                .call("history.search", json!({ "query": query, "history_only": true, "limit": HISTORY_LIMIT }))
                .await?;
            let _ = weak.upgrade_in_event_loop(move |ui| {
                let fresh = with_state(|st| {
                    if st.history_seq != seq {
                        return false;
                    }
                    st.history = rows.into_iter().map(|d| (d.id, d)).collect();
                    true
                });
                if fresh && ui.get_filter_key() == "history" {
                    rebuild(&ui);
                    refresh_selection(&ui);
                }
            });
            Ok(())
        }
        Cmd::HistoryCount => {
            let n: u64 = c.call("history.count", Value::Null).await?;
            let _ = weak.upgrade_in_event_loop(move |ui| {
                with_state(|st| st.history_count = n.min(i32::MAX as u64) as i32);
                refresh_summary(&ui);
            });
            Ok(())
        }
        Cmd::ClearHistory => {
            let n: u64 = c.call("history.clear", json!({})).await?;
            let _ = weak.upgrade_in_event_loop(move |ui| {
                with_state(|st| {
                    st.history.clear();
                    st.history_count = 0;
                });
                rebuild(&ui);
                ui.set_status_text(
                    trn!("Forgot {n} finished download; its file is still on disk", "Forgot {n} finished downloads; the files are still on disk", n).into(),
                );
            });
            Ok(())
        }
        Cmd::InstallFfmpeg => {
            status_msg(weak, tr("Downloading and verifying ffmpeg (about 180 MB)…"));
            let _: String = c.call("tools.install_ffmpeg", Value::Null).await?;
            let t: ToolsStatus = c.call("tools.status", Value::Null).await?;
            let _ = weak.upgrade_in_event_loop(move |ui| {
                with_state(|st| st.tools = t.clone());
                set_tools(&ui, &t);
                ui.set_status_text(tr("ffmpeg installed").into());
            });
            Ok(())
        }
    }
}

/// What the details pane polls (set by the UI thread), and a nudge to poll it at once.
#[derive(Clone, Default)]
struct PollTarget {
    target: Arc<std::sync::Mutex<Option<details::Target>>>,
    changed: Arc<tokio::sync::Notify>,
}

async fn net_loop(weak: slint::Weak<AppWindow>, mut cmds: mpsc::UnboundedReceiver<Cmd>, pane: PollTarget) {
    loop {
        let client = match connect_or_launch().await {
            Ok(c) => c,
            Err(_) => {
                set_disconnected(&weak, tr("Cannot reach the SDM service — retrying…"));
                tokio::time::sleep(Duration::from_secs(2)).await;
                continue;
            }
        };
        // A service that answers but fails these calls (another version, a broken setting)
        // would otherwise be retried in a tight loop at 100 % of a core.
        let mut events = match client.subscribe().await {
            Ok(e) => e,
            Err(e) => {
                set_disconnected(&weak, trf!("The SDM service didn't answer as expected ({}) — retrying…", e));
                tokio::time::sleep(Duration::from_secs(2)).await;
                continue;
            }
        };
        let resync = |client: Client, weak: slint::Weak<AppWindow>| async move {
            let list: Vec<DownloadInfo> = client.call("list", Value::Null).await?;
            let settings: Settings = client.call("settings.get", Value::Null).await?;
            let tools: ToolsStatus = client.call("tools.status", Value::Null).await.unwrap_or_default();
            let pending: Vec<DownloadInfo> = client.call("pending", Value::Null).await.unwrap_or_default();
            let rules: Vec<Rule> = client.call("rules.get", Value::Null).await.unwrap_or_default();
            let profiles: Vec<SiteProfile> = client.call("profiles.get", Value::Null).await.unwrap_or_default();
            let queues: Vec<Queue> = client.call("queues.get", Value::Null).await.unwrap_or_default();
            let history: u64 = client.call("history.count", Value::Null).await.unwrap_or(0);
            let grabs: Vec<sdm_proto::grab::Grab> = client.call("grab.pending", Value::Null).await.unwrap_or_default();
            let speed: Option<sdm_proto::live::SpeedHistory> = client.call("speed.history", json!({})).await.ok();
            let _ = weak.upgrade_in_event_loop(move |ui| {
                if let Some(h) = &speed {
                    seed_spark(&ui, h);
                }
                with_state(|st| st.history_count = history.min(i32::MAX as u64) as i32);
                // Settings first: reopened Link Grabber lists check links by the capture types.
                let finished = finished_paths(list.iter());
                apply_snapshot(&ui, list, settings, tools, pending);
                check_finished_files(&ui, finished);
                for g in grabs {
                    grab_pending(&ui, g);
                }
                set_rules(&ui, rules);
                set_profiles(&ui, profiles);
                set_queues(&ui, queues);
                request_history(&ui);
            });
            Ok::<(), IpcError>(())
        };
        if let Err(e) = resync(client.clone(), weak.clone()).await {
            set_disconnected(&weak, trf!("The SDM service didn't answer as expected ({}) — retrying…", e));
            tokio::time::sleep(Duration::from_secs(2)).await;
            continue;
        }
        // The details pane's visible tab, about once a second, and at once when it changes.
        let mut detail_tick = tokio::time::interval(Duration::from_secs(1));
        detail_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        let mut bar_tick = tokio::time::interval(Duration::from_secs(1));
        // Settings-type commands, one after another in the order given (see Cmd::ordered).
        let (ordered_tx, mut ordered_rx) = mpsc::unbounded_channel::<Cmd>();
        {
            let c = client.clone();
            let w = weak.clone();
            tokio::spawn(async move {
                while let Some(cmd) = ordered_rx.recv().await {
                    if let Err(e) = run_command(&c, cmd, &w).await {
                        status_msg(&w, e.to_string());
                    }
                }
            });
        }
        loop {
            tokio::select! {
                ev = events.recv() => match ev {
                    Ok(e) => { let _ = weak.upgrade_in_event_loop(move |ui| apply_event(&ui, e)); }
                    Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => {
                        if resync(client.clone(), weak.clone()).await.is_err() { break; }
                    }
                    Err(_) => break,
                },
                cmd = cmds.recv() => {
                    let Some(cmd) = cmd else { return };
                    if cmd.ordered() {
                        let _ = ordered_tx.send(cmd);
                        continue;
                    }
                    let c = client.clone();
                    let w = weak.clone();
                    tokio::spawn(async move {
                        if let Err(e) = run_command(&c, cmd, &w).await {
                            status_msg(&w, e.to_string());
                        }
                    });
                }
                _ = bar_tick.tick() => {
                    // A service from before the status bar answers with an error: nothing to show.
                    if let Ok(sb) = client.call::<sdm_proto::live::StatusBar>("status.bar", Value::Null).await {
                        let _ = weak.upgrade_in_event_loop(move |ui| apply_status_bar(&ui, &sb));
                    }
                }
                _ = detail_tick.tick() => {
                    let t = pane.target.lock().ok().and_then(|t| t.clone());
                    if let Some(t) = t {
                        details::poll(&client, &weak, t).await;
                    }
                }
                _ = pane.changed.notified() => {
                    detail_tick.reset();
                    let t = pane.target.lock().ok().and_then(|t| t.clone());
                    if let Some(t) = t {
                        details::poll(&client, &weak, t).await;
                    }
                }
            }
            if !client.is_connected() {
                break;
            }
        }
        set_disconnected(&weak, tr("Connection to SDM service lost — reconnecting…"));
    }
}

const PALETTE_ACTIONS: [(&str, &str, &str); 15] = [
    ("new", n_!("New download"), "Ctrl N"),
    ("grab-site", n_!("Grab a site…"), ""),
    ("pause-all", n_!("Pause all downloads"), ""),
    ("resume-all", n_!("Resume all downloads"), ""),
    ("filter:downloading", n_!("Show downloading"), ""),
    ("filter:unfinished", n_!("Show unfinished"), ""),
    ("filter:completed", n_!("Show completed"), ""),
    ("filter:failed", n_!("Show failed"), ""),
    ("filter:all", n_!("Show all downloads"), ""),
    ("filter:history", n_!("Show history"), ""),
    ("settings", n_!("Open settings"), "Ctrl ,"),
    ("theme:dark", n_!("Use dark theme"), ""),
    ("theme:light", n_!("Use light theme"), ""),
    ("toggle-sidebar", n_!("Collapse or show the sidebar"), "Ctrl B"),
    ("toggle-details", n_!("Hide or show details"), "Ctrl I"),
];

/// Commands plus matching downloads for the Ctrl+K palette.
fn palette_items(q: &str) -> Vec<PaletteItem> {
    let q = q.trim().to_lowercase();
    let mut out: Vec<PaletteItem> = PALETTE_ACTIONS
        .iter()
        // Typing the English name finds a command in any language.
        .filter(|(_, label, _)| q.is_empty() || tr(label).to_lowercase().contains(&q) || label.to_lowercase().contains(&q))
        .map(|(id, label, keys)| PaletteItem {
            id: (*id).into(),
            label: tr(label).into(),
            detail: SharedString::new(),
            keys: (*keys).into(),
        })
        .collect();
    if !q.is_empty() {
        with_state(|st| {
            let mut hits: Vec<&DownloadInfo> = st
                .all
                .values()
                .filter(|d| {
                    d.file_name.as_deref().is_some_and(|n| n.to_lowercase().contains(&q)) || d.url.to_lowercase().contains(&q)
                })
                .collect();
            hits.sort_by_key(|d| std::cmp::Reverse(d.created_at));
            for d in hits.into_iter().take(6) {
                out.push(PaletteItem {
                    id: format!("dl:{}", d.id).into(),
                    label: d.display_name().into(),
                    detail: format!("{} · {}", status_text(d.status), percent_of(d)).into(),
                    keys: SharedString::new(),
                });
            }
        });
    }
    out.truncate(PALETTE_ACTIONS.len());
    out
}

fn run_palette(ui: &AppWindow, id: &str, send: &impl Fn(Cmd)) {
    match id {
        "new" => ui.global::<App>().invoke_open_add(),
        "grab-site" => ui.invoke_open_site_grabber(SharedString::new()),
        "pause-all" => send(Cmd::PauseAll),
        "resume-all" => send(Cmd::ResumeAll),
        "settings" => ui.set_show_settings(true),
        "toggle-sidebar" | "toggle-details" => ui.global::<App>().invoke_act(id.into()),
        "theme:dark" | "theme:light" => {
            let mode = if id == "theme:dark" { 1 } else { 2 };
            with_state(|st| st.theme = mode);
            ui.invoke_set_scheme(mode);
            set_menu_theme(mode);
            let mut s = ui.get_settings();
            s.theme_index = mode;
            ui.set_settings(s);
            save_view(ui);
        }
        f if f.starts_with("filter:") => {
            ui.set_filter_key(f[7..].into());
            rebuild(ui);
            request_history(ui);
            save_view(ui);
        }
        d if d.starts_with("dl:") => {
            if let Ok(id) = d[3..].parse::<i64>() {
                ui.set_filter_key("all".into());
                ui.set_search(SharedString::new());
                rebuild(ui);
                row_pressed(ui, id, false, false, false);
            }
        }
        _ => {}
    }
}

/// Chinese display language → load the simplified-Chinese fallback by default.
fn windows_is_chinese() -> bool {
    #[cfg(windows)]
    {
        use windows_sys::Win32::Globalization::GetUserDefaultLocaleName;
        let mut buf = [0u16; 85];
        let n = unsafe { GetUserDefaultLocaleName(buf.as_mut_ptr(), buf.len() as i32) };
        n > 1 && String::from_utf16_lossy(&buf[..(n as usize - 1)]).to_ascii_lowercase().starts_with("zh")
    }
    #[cfg(not(windows))]
    false
}

/// Microsoft YaHei (simplified Chinese) ships with Windows; see ADR-0002.
fn cjk_fallback_font() -> Option<std::path::PathBuf> {
    let windir = std::env::var_os("WINDIR").map(std::path::PathBuf::from).unwrap_or_else(|| "C:\\Windows".into());
    ["msyh.ttc", "simsun.ttc"].iter().map(|f| windir.join("Fonts").join(f)).find(|p| p.is_file())
}

/// winit backend with a native title bar coloured to match the theme (Windows 11).
fn select_backend(dark: bool) {
    #[cfg(windows)]
    {
        use slint::winit_030::winit::platform::windows::{Color, CornerPreference, WindowAttributesExtWindows};
        let (bg, fg, border) = if dark {
            (Color::from_rgb(0x17, 0x17, 0x1A), Color::from_rgb(0xF2, 0xF2, 0xF5), Color::from_rgb(0x2A, 0x2A, 0x31))
        } else {
            (Color::from_rgb(0xEE, 0xEE, 0xF2), Color::from_rgb(0x1A, 0x1A, 0x1E), Color::from_rgb(0xD8, 0xD8, 0xDE))
        };
        let r = slint::BackendSelector::new()
            .backend_name("winit".into())
            .with_winit_window_attributes_hook(move |a| {
                // Frameless (our own title bar) but still a proper Windows 11 window:
                // shadow, rounded corners, thin themed border.
                a.with_title_background_color(Some(bg))
                    .with_title_text_color(fg)
                    .with_border_color(Some(border))
                    .with_undecorated_shadow(true)
                    .with_corner_preference(CornerPreference::Round)
            })
            .select();
        if let Err(e) = r {
            tracing::warn!(error = %e, "themed title bar unavailable");
        }
    }
    #[cfg(not(windows))]
    let _ = dark;
}

/// Our own title bar: move, minimize, maximize/restore, close.
fn wire_window_chrome(ui: &AppWindow) {
    let app = ui.global::<App>();
    let toggle = {
        let weak = ui.as_weak();
        move || {
            let Some(ui) = weak.upgrade() else { return };
            let w = ui.window();
            let max = !w.is_maximized();
            w.set_maximized(max);
            ui.global::<App>().set_maximized(max);
        }
    };
    app.on_toggle_maximize(toggle.clone());
    app.on_drag_window({
        let weak = ui.as_weak();
        let last = std::cell::Cell::new(None::<std::time::Instant>);
        move || {
            let Some(ui) = weak.upgrade() else { return };
            // Second press within the double-click time: maximize/restore, like a native caption.
            if last.get().is_some_and(|t| t.elapsed() < Duration::from_millis(double_click_ms())) {
                last.set(None);
                toggle();
                return;
            }
            last.set(Some(std::time::Instant::now()));
            use slint::winit_030::WinitWindowAccessor;
            ui.window().with_winit_window(|w| {
                if let Err(e) = w.drag_window() {
                    tracing::debug!(error = %e, "drag_window failed");
                }
            });
        }
    });
    app.on_resize_window({
        let weak = ui.as_weak();
        move |dir| {
            use slint::winit_030::WinitWindowAccessor;
            use slint::winit_030::winit::window::ResizeDirection as D;
            let d = match dir.as_str() {
                "n" => D::North,
                "s" => D::South,
                "e" => D::East,
                "w" => D::West,
                "ne" => D::NorthEast,
                "nw" => D::NorthWest,
                "se" => D::SouthEast,
                _ => D::SouthWest,
            };
            if let Some(ui) = weak.upgrade() {
                ui.window().with_winit_window(|w| {
                    if let Err(e) = w.drag_resize_window(d) {
                        tracing::debug!(error = %e, "drag_resize_window failed");
                    }
                });
            }
        }
    });
    app.on_minimize_window({
        let weak = ui.as_weak();
        move || {
            if let Some(ui) = weak.upgrade() {
                ui.window().set_minimized(true);
            }
        }
    });
    app.on_close_window({
        let weak = ui.as_weak();
        move || {
            if let Some(ui) = weak.upgrade() {
                // Same path as the system close button (saves view state, quits the UI).
                ui.window().dispatch_event(slint::platform::WindowEvent::CloseRequested);
            }
        }
    });
}

#[cfg(windows)]
fn double_click_ms() -> u64 {
    // SAFETY: plain query, no arguments.
    u64::from(unsafe { windows_sys::Win32::UI::Input::KeyboardAndMouse::GetDoubleClickTime() })
}

#[cfg(not(windows))]
fn double_click_ms() -> u64 {
    500
}

/// Only one window: a second launch asks the running UI (via the service) to come forward.
#[cfg(windows)]
fn another_instance_running() -> bool {
    use windows_sys::Win32::Foundation::{ERROR_ALREADY_EXISTS, GetLastError};
    use windows_sys::Win32::System::Threading::CreateMutexW;
    // Keyed like the service pipe, so separate profiles/test setups don't collide.
    let id = sdm_proto::pipe_name().rsplit('\\').next().unwrap_or("sdm").replace('.', "_");
    let name: Vec<u16> = format!("Local\\SuperDownloadManager.UI.{id}").encode_utf16().chain(Some(0)).collect();
    // The handle is intentionally leaked: it must live as long as the process.
    let h = unsafe { CreateMutexW(std::ptr::null(), 0, name.as_ptr()) };
    !h.is_null() && unsafe { GetLastError() } == ERROR_ALREADY_EXISTS
}

#[cfg(not(windows))]
fn another_instance_running() -> bool {
    false
}

// ------------------------------------------------------------------ language

/// Select the language of the `@tr` strings ("en" = the English source).
fn select_slint_language(code: &str) {
    if let Err(e) = slint::select_bundled_translation(if code == "en" { "" } else { code }) {
        tracing::warn!(language = code, error = ?e, "no bundled translation");
    }
}

/// Settings › Appearance › Language changed: the `.slint` strings switch at once; redo the
/// texts built in Rust that are on screen now (the rest follow with their next update).
fn switch_language(ui: &AppWindow, choice: &str) {
    let code = i18n::resolve(choice);
    i18n::set_language(code);
    select_slint_language(code);
    let (settings, rules, profiles, tools, cjk_missing) =
        with_state(|st| (st.settings.clone(), st.rules.clone(), st.profiles.clone(), st.tools.clone(), code == "zh-CN" && !st.cjk_loaded));
    ui.set_settings(with_state(|st| settings_to_ui(&settings, st.theme, st.cjk_font, &st.language)));
    set_rules(ui, rules);
    set_profiles(ui, profiles);
    set_tools(ui, &tools);
    rebuild(ui);
    ui.global::<App>().set_speed_presets(Rc::new(VecModel::from(status::presets())).into());
    if cjk_missing {
        ui.set_status_text(tr("Some Chinese characters may be missing until SDM's window is opened again (it loads the Chinese font then).").into());
    }
}

// ------------------------------------------------------------------ main

fn main() -> Result<(), slint::PlatformError> {
    if another_instance_running() {
        let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().expect("runtime");
        rt.block_on(async {
            if let Ok(c) = Client::connect().await {
                let _ = c.call::<Value>("show_window", Value::Null).await;
            }
        });
        return Ok(());
    }
    // Must happen before Slint initialises fonts or any thread starts.
    let view = load_view();
    let lang = i18n::resolve(&view.language);
    i18n::set_language(lang);
    // A Chinese UI needs the simplified-Chinese font whatever the setting says (ADR-0002).
    let cjk_on = view.cjk_font.unwrap_or_else(windows_is_chinese) || lang == "zh-CN";
    let cjk_font_path = cjk_fallback_font();
    if cjk_on && let Some(font) = &cjk_font_path {
        // SAFETY: single-threaded at this point (no other threads spawned yet).
        unsafe { std::env::set_var("SLINT_FONT_PATH", font) };
    }
    let dark = match view.theme {
        1 => true,
        2 => false,
        _ => sdm_platform::system_prefers_dark(),
    };
    select_backend(dark);
    sdm_platform::init_app_identity();
    let ui = AppWindow::new()?;
    // Bundled translations are attached to the first component; pick ours (Slint's own
    // guess from the system locale may differ from the setting).
    select_slint_language(lang);
    ui.invoke_set_scheme(view.theme);
    set_menu_theme(view.theme);
    ui.set_show_details(view.show_details);
    {
        let app = ui.global::<App>();
        app.set_sidebar_rail(view.sidebar_rail);
        app.set_sidebar_w(view.sidebar_width.clamp(180, 320) as f32);
        app.set_details_h(view.details_height.max(120) as f32);
        app.set_nav_hidden(format!(",{}", view.nav_hidden.iter().map(|k| format!("{k},")).collect::<String>()).into());
        let weak = ui.as_weak();
        app.on_nav_changed(move || {
            if let Some(ui) = weak.upgrade() {
                save_view(&ui);
            }
        });
    }
    if let Some((light2, dark1)) = sdm_platform::accent_palette() {
        let theme = ui.global::<Theme>();
        theme.set_accent_light2(slint::Color::from_rgb_u8(light2[0], light2[1], light2[2]));
        theme.set_accent_dark1(slint::Color::from_rgb_u8(dark1[0], dark1[1], dark1[2]));
    }
    let px = sdm_platform::icon::rgba(64);
    let buf = slint::SharedPixelBuffer::<slint::Rgba8Pixel>::clone_from_slice(&px, 64, 64);
    let icon = slint::Image::from_rgba8(buf);
    ui.set_app_icon(icon.clone());
    ui.global::<App>().set_app_icon(icon);
    wire_window_chrome(&ui);
    if let Some(g) = view.window {
        restore_window(&ui, g);
    }
    ui.window().on_close_requested({
        let weak = ui.as_weak();
        move || {
            if let Some(ui) = weak.upgrade() {
                if let Some(g) = window_geom(&ui) {
                    WINDOW_GEOM.set(Some(g));
                }
                save_view(&ui);
            }
            slint::CloseRequestResponse::HideWindow
        }
    });
    ui.set_filter_key(view.filter.as_str().into());
    ui.set_sort_key(view.sort_key.as_str().into());
    ui.set_sort_desc(view.sort_desc);

    let model = Rc::new(VecModel::<DownloadRow>::default());
    ui.set_rows(model.clone().into());
    STATE.with(|s| {
        *s.borrow_mut() = Some(State::new(model, &view, view.cjk_font.unwrap_or(cjk_on), cjk_on && cjk_font_path.is_some()));
    });
    details::wire(&ui, details::Prefs { dock: view.details_dock, width: view.details_width, tabs: view.details_tabs.clone() });

    {
        // The language list and the window's own settings are there before the service
        // answers (the rest of Settings follows it).
        let mut s = ui.get_settings();
        s.theme_index = view.theme;
        s.cjk_font = with_state(|st| st.cjk_font);
        s.language_index = i18n::choice_codes().iter().position(|c| *c == view.language).unwrap_or(0) as i32;
        s.language_labels = Rc::new(VecModel::from(i18n::choice_labels().into_iter().map(SharedString::from).collect::<Vec<_>>())).into();
        ui.set_settings(s);
    }
    let (tx, rx) = mpsc::unbounded_channel::<Cmd>();
    with_state(|st| st.tx = Some(tx.clone()));
    let pane = PollTarget::default();
    {
        let weak = ui.as_weak();
        let pane = pane.clone();
        std::thread::Builder::new()
            .name("sdm-ui-net".into())
            .spawn(move || {
                let rt = tokio::runtime::Builder::new_multi_thread().worker_threads(1).enable_all().build().expect("runtime");
                rt.block_on(net_loop(weak, rx, pane));
            })
            .expect("spawn net thread");
    }

    // The details pane polls what it shows: follow the selection, its tab and the docking.
    let sel_timer = slint::Timer::default();
    {
        let weak = ui.as_weak();
        let mut last: Option<details::Target> = None;
        // The window was moved or resized at this time: saved once it has been still for 1 s.
        let mut moved_at: Option<std::time::Instant> = None;
        sel_timer.start(slint::TimerMode::Repeated, Duration::from_millis(150), move || {
            let Some(ui) = weak.upgrade() else { return };
            let max = ui.window().is_maximized();
            if ui.global::<App>().get_maximized() != max {
                ui.global::<App>().set_maximized(max);
            }
            if let Some(g) = window_geom(&ui)
                && WINDOW_GEOM.get() != Some(g)
            {
                WINDOW_GEOM.set(Some(g));
                moved_at = Some(std::time::Instant::now());
            }
            if moved_at.is_some_and(|t| t.elapsed() >= Duration::from_secs(1)) {
                moved_at = None;
                save_view(&ui);
            }
            let t = details::target(&ui);
            if t != last {
                if let Ok(mut shared) = pane.target.lock() {
                    *shared = t.clone();
                }
                if t.is_some() {
                    pane.changed.notify_one();
                }
                last = t;
            }
        });
    }

    let send = {
        let tx = tx.clone();
        move |c: Cmd| {
            let _ = tx.send(c);
        }
    };

    ui.global::<App>().on_filter_changed({
        let weak = ui.as_weak();
        // Typing in the search box rebuilds once the typing pauses (100 ms), and doesn't
        // write ui.json (the search isn't kept); a new view applies and is saved at once.
        let typing = Rc::new(slint::Timer::default());
        let last_key = RefCell::new(ui.get_filter_key().to_string());
        move || {
            let Some(ui) = weak.upgrade() else { return };
            let key = ui.get_filter_key().to_string();
            if *last_key.borrow() == key {
                let weak = ui.as_weak();
                typing.start(slint::TimerMode::SingleShot, Duration::from_millis(100), move || {
                    if let Some(ui) = weak.upgrade() {
                        rebuild(&ui);
                        request_history(&ui);
                    }
                });
                return;
            }
            typing.stop();
            *last_key.borrow_mut() = key;
            rebuild(&ui);
            request_history(&ui);
            save_view(&ui);
        }
    });
    ui.global::<App>().on_sort_by({
        let weak = ui.as_weak();
        move |key| {
            if let Some(ui) = weak.upgrade() {
                if ui.get_sort_key() == key {
                    ui.set_sort_desc(!ui.get_sort_desc());
                } else {
                    // Text sorts ascending first; numbers and dates descending.
                    ui.set_sort_desc(!matches!(key.as_str(), "name" | "status" | "queue" | "category" | "host" | "folder"));
                    ui.set_sort_key(key);
                }
                rebuild(&ui);
                save_view(&ui);
            }
        }
    });
    ui.on_login_submit({
        let weak = ui.as_weak();
        move || {
            let Some(ui) = weak.upgrade() else { return };
            let cmd = Cmd::SignIn {
                host: ui.get_login_host().to_string(),
                user: ui.get_login_user().to_string(),
                password: ui.get_login_password().to_string(),
                remember: ui.get_login_remember(),
            };
            ui.set_login_password(SharedString::new());
            ui.set_show_login(false);
            with_state(|st| st.send(cmd));
        }
    });
    wire_columns(&ui);
    wire_grabber(&ui);
    wire_adding(&ui);
    let prefs = ui.global::<Prefs>();
    prefs.on_check_update({
        let send = send.clone();
        move || send(Cmd::CheckUpdate)
    });
    prefs.on_torrent_refresh_net({
        let send = send.clone();
        move || send(Cmd::TorrentNetwork)
    });
    prefs.on_torrent_allow_firewall({
        let send = send.clone();
        let weak = ui.as_weak();
        move || {
            if let Some(ui) = weak.upgrade() {
                ui.global::<Prefs>().set_t_firewall_busy(true);
            }
            send(Cmd::TorrentAllowFirewall)
        }
    });
    prefs.on_torrent_random_port(|| random_free_port().into());
    prefs.on_torrent_fresh_trackers({
        let send = send.clone();
        let weak = ui.as_weak();
        move || {
            if let Some(ui) = weak.upgrade() {
                ui.global::<Prefs>().set_t_trackers_busy(true);
            }
            send(Cmd::FreshTrackers)
        }
    });
    prefs.on_add_watch_folder({
        let weak = ui.as_weak();
        move || {
            let Some(ui) = weak.upgrade() else { return };
            let prefs = ui.global::<Prefs>();
            let picked = browse_folder("");
            if picked.is_empty() {
                return;
            }
            let mut d = prefs.get_staged();
            let mut list = lines(&d.watch_folders, true);
            if !list.iter().any(|f| f.eq_ignore_ascii_case(picked.as_str())) {
                list.push(picked.to_string());
            }
            d.watch_folders = list.join("\n").into();
            prefs.set_staged(d);
        }
    });
    prefs.on_browse_ip_filter(|current| {
        let mut d = rfd::FileDialog::new()
            .set_title(tr("Choose an IP filter file"))
            .add_filter(tr("IP filter lists"), &["dat", "p2p", "txt"])
            .add_filter(tr("All files"), &["*"]);
        if let Some(dir) = std::path::Path::new(current.as_str()).parent().filter(|p| p.is_dir()) {
            d = d.set_directory(dir);
        }
        d.pick_file().map(|p| p.to_string_lossy().into_owned()).unwrap_or_else(|| current.to_string()).into()
    });
    prefs.on_apply_update({
        let send = send.clone();
        move || send(Cmd::ApplyUpdate)
    });
    prefs.on_copy_text({
        let weak = ui.as_weak();
        move |text| {
            set_clipboard(&text);
            if let Some(ui) = weak.upgrade() {
                ui.set_status_text(tr("Copied").into());
            }
        }
    });
    ui.global::<App>().on_toggle_group({
        let weak = ui.as_weak();
        move |id| {
            if let Some(ui) = weak.upgrade() {
                toggle_group(&ui, id as i64);
            }
        }
    });
    ui.global::<App>().on_queue_run({
        let send = send.clone();
        move |id, run| {
            let list = with_state(|st| {
                let mut list = st.queues.clone();
                let q = list.iter_mut().find(|q| q.id == id.as_str())?;
                q.stopped = !run;
                Some(list)
            });
            if let Some(list) = list {
                send(Cmd::SetQueues(list));
            }
        }
    });
    ui.global::<App>().on_row_pressed({
        let weak = ui.as_weak();
        move |id, ctrl, shift, right| {
            if let Some(ui) = weak.upgrade() {
                row_pressed(&ui, id as i64, ctrl, shift, right);
            }
        }
    });
    ui.global::<App>().on_act({
        let weak = ui.as_weak();
        let send = send.clone();
        move |action| {
            let Some(ui) = weak.upgrade() else { return };
            let (ids, primary, urls) = with_state(|st| {
                let ids = st.expand_ids(st.selection.iter().copied());
                let urls: Vec<String> = ids.iter().filter_map(|id| st.find(*id).map(|d| d.url.clone())).collect();
                let primary = st.groups.get(&st.primary).and_then(|p| p.first().copied()).unwrap_or(st.primary);
                (ids, primary, urls)
            });
            match action.as_str() {
                "select-all" => {
                    with_state(|st| st.selection = st.visible.iter().copied().collect());
                    refresh_selection(&ui);
                }
                // History rows are finished; there is nothing to pause or resume.
                "resume" | "pause" if ui.get_filter_key() == "history" => {}
                "resume" => send(Cmd::Resume(ids)),
                "pause" => send(Cmd::Pause(ids)),
                "remove" => remove_with_undo(&ui, ids),
                "remove-confirmed" => {
                    let ids = with_state(|st| std::mem::take(&mut st.delete_targets));
                    if !ids.is_empty() {
                        remove_with_undo(&ui, ids);
                    }
                }
                // Delete in the command bar asks; Shift+Del and "Delete file…" ask with the
                // files ticked.
                "delete" | "remove-delete" if !ids.is_empty() => {
                    with_state(|st| st.delete_targets = ids.clone());
                    ui.global::<App>().set_delete_files(action == "remove-delete");
                    ui.set_show_delete(true);
                }
                "remove-delete-confirmed" => {
                    let ids = with_state(|st| std::mem::take(&mut st.delete_targets));
                    if ids.is_empty() {
                        return;
                    }
                    let n = ids.len();
                    with_state(|st| st.selection.clear());
                    send(Cmd::Remove(ids, true));
                    show_note(&ui, trn!("Deleted {n} download and its file", "Deleted {n} downloads and their files", n), None);
                }
                // Empty states and the InfoBar.
                "new" => adding_open(&ui, false),
                "search-history" => ui.global::<App>().invoke_set_filter("history".into()),
                "start-queues" => {
                    let list = with_state(|st| st.queues.iter().cloned().map(|mut q| {
                        q.stopped = false;
                        q
                    }).collect::<Vec<_>>());
                    send(Cmd::SetQueues(list));
                }
                m if m.starts_with("settings:") => {
                    ui.global::<Prefs>().invoke_open_at(m[9..].parse().unwrap_or(0));
                    ui.set_show_settings(true);
                }
                "paste" => paste_links(&ui),
                "torrent-file" => {
                    let picked = rfd::FileDialog::new().set_title(tr("Add torrent file")).add_filter(tr("Torrent files"), &["torrent"]).pick_file();
                    if let Some(url) = picked.as_deref().and_then(file_url) {
                        send(Cmd::Add(vec![AddRequest { url, start: true, source: Some("ui".into()), ..Default::default() }]));
                    }
                }
                "crawl" => ui.invoke_open_site_grabber(SharedString::new()),
                "import" => ui.global::<Prefs>().invoke_import_file(),
                "grabber" => {
                    ui.set_show_settings(false);
                    ui.global::<App>().set_page("grabber".into());
                }
                // The Link Grabber's "Add links": the Add dialog, sending every link there.
                "add-links" => adding_open(&ui, true),
                "close-add" => adding_close(&ui),
                m if m.starts_with("move-to:") && ui.get_filter_key() != "history" => {
                    if let Ok(i) = m[8..].parse::<i32>() {
                        ui.invoke_move_to_queue(i);
                    }
                }
                "toggle-sidebar" => {
                    let app = ui.global::<App>();
                    app.set_sidebar_rail(!app.get_sidebar_rail());
                    save_view(&ui);
                }
                "toggle-details" => details::toggle(&ui),
                "palette" => {
                    ui.global::<App>().invoke_palette_query(SharedString::new());
                    ui.set_show_palette(true);
                }
                "collapse" | "expand" => expand_set(&ui, action == "expand"),
                "open-download-folder" => {
                    let dir = with_state(|st| st.settings.download_dir.clone());
                    #[cfg(windows)]
                    if !dir.is_empty() {
                        let _ = std::process::Command::new("explorer.exe").arg(&dir).spawn();
                    }
                    #[cfg(not(windows))]
                    let _ = dir;
                }
                "resume-all" => send(Cmd::ResumeAll),
                "pause-all" => send(Cmd::PauseAll),
                "open" if primary >= 0 => send(Cmd::OpenFile(primary)),
                "folder" if primary >= 0 => send(Cmd::OpenFolder(primary)),
                "copy-url" => {
                    set_clipboard(&urls.join("\r\n"));
                    ui.set_status_text(trn!("Copied {n} address", "Copied {n} addresses", urls.len()).into());
                }
                "properties" if primary >= 0 => send(Cmd::Details(primary)),
                "move-queue" if !ids.is_empty() && ui.get_filter_key() != "history" => ui.global::<App>().set_show_move_queue(true),
                "refresh" if primary >= 0 => ui.set_show_refresh(true),
                "open-page" => {
                    let waiting: Vec<i64> = with_state(|st| ids.iter().copied().filter(|id| st.find(*id).is_some_and(|d| d.needs_link)).collect());
                    if !waiting.is_empty() {
                        send(Cmd::OpenPages(waiting));
                    }
                }
                "stop-pages" => send(Cmd::StopPages),
                "sign-in" if primary >= 0 => open_login_dialog(&ui, primary),
                "watch" if primary >= 0 => send(Cmd::Watch(primary)),
                // The torrent's files are a tab of the details pane.
                "torrent" if primary >= 0 => details::show_tab(&ui, "files"),
                m if m.starts_with("limit:") => {
                    let rate = m[6..].parse::<u64>().unwrap_or(0);
                    if !ids.is_empty() {
                        send(Cmd::SetLimit(ids, (rate > 0).then_some(rate)));
                    }
                }
                "recheck" => {
                    let torrents: Vec<DownloadInfo> = with_state(|st| ids.iter().filter_map(|id| st.find(*id).filter(|d| d.kind == "torrent").cloned()).collect());
                    // Files moved away: ask where they are now, then check them there.
                    let (moved, here): (Vec<_>, Vec<_>) = torrents.into_iter().partition(files_moved);
                    for d in &moved {
                        if let Some(dir) = locate_folder(d) {
                            send(Cmd::Locate(d.id, dir));
                        }
                    }
                    if !here.is_empty() {
                        send(Cmd::TorrentRecheck(here.iter().map(|d| d.id).collect()));
                    }
                }
                m @ ("reannounce" | "magnet") => {
                    let torrents: Vec<i64> = with_state(|st| ids.iter().copied().filter(|id| st.find(*id).is_some_and(|d| d.kind == "torrent")).collect());
                    if !torrents.is_empty() {
                        send(if m == "magnet" { Cmd::TorrentMagnet(torrents) } else { Cmd::TorrentReannounce(torrents) });
                    }
                }
                "export-torrent" if primary >= 0 => {
                    if let Some(d) = with_state(|st| st.find(primary).filter(|d| d.kind == "torrent").cloned()) {
                        let name = format!("{}.torrent", windows_file_name(&d.display_name()));
                        let mut f = rfd::FileDialog::new().set_title(tr("Save the torrent file")).set_file_name(&name).add_filter("Torrent", &["torrent"]);
                        if std::path::Path::new(&d.dest_dir).is_dir() {
                            f = f.set_directory(&d.dest_dir);
                        }
                        if let Some(p) = f.save_file() {
                            send(Cmd::TorrentExport(primary, p.to_string_lossy().into_owned()));
                        }
                    }
                }
                "again" => {
                    for id in ids.iter().copied().filter(|id| ROW_CTX.with(|c| c.borrow().missing.contains(id))) {
                        send(Cmd::DownloadAgain(id));
                    }
                }
                "locate" if primary >= 0 => {
                    if let Some(dir) = with_state(|st| st.find(primary).cloned()).as_ref().and_then(locate_folder) {
                        send(Cmd::Locate(primary, dir));
                    }
                }
                m if m.starts_with("seed:") => {
                    let torrents: Vec<i64> = with_state(|st| ids.iter().copied().filter(|id| st.find(*id).is_some_and(|d| d.kind == "torrent")).collect());
                    if !torrents.is_empty() {
                        send(Cmd::TorrentSetSeeding(torrents, m[5..].to_string()));
                    }
                }
                _ => {}
            }
        }
    });
    ui.global::<App>().on_open_add({
        let weak = ui.as_weak();
        move || {
            if let Some(ui) = weak.upgrade() {
                adding_open(&ui, false);
            }
        }
    });
    ui.on_open_site_grabber({
        let weak = ui.as_weak();
        move |text| {
            if let Some(ui) = weak.upgrade() {
                let first = |t: &str| t.split_whitespace().find(|w| w.starts_with("http://") || w.starts_with("https://")).map(str::to_string);
                let url = first(&text).or_else(|| clipboard_url().as_deref().and_then(first)).unwrap_or_default();
                ui.set_site_grab_url(url.into());
                ui.set_show_site_grab(true);
            }
        }
    });
    ui.on_site_grab_start({
        let weak = ui.as_weak();
        let send = send.clone();
        move |g| {
            let Some(ui) = weak.upgrade() else { return };
            let (url, opts) = crawl_options(&g);
            if url.is_empty() {
                return;
            }
            ui.set_show_site_grab(false);
            ui.set_status_text(trf!("Reading {}…", url).into());
            send(Cmd::GrabCrawl(url, opts));
        }
    });
    ui.on_refresh_url({
        let send = send.clone();
        move |id, url| send(Cmd::Refresh(id as i64, url.trim().to_string()))
    });
    let adding = ui.global::<Adding>();
    adding.on_confirm_download({
        let weak = ui.as_weak();
        let send = send.clone();
        move |id, name, folder, start| {
            let mut quality = None;
            if let Some(ui) = weak.upgrade() {
                quality = take_confirm_quality(&ui, id as i64);
                confirm_extras(&ui, id as i64, &send);
            }
            send(Cmd::Confirm { id: id as i64, name: name.to_string(), folder: folder.to_string(), start, dup: None, quality });
            if let Some(ui) = weak.upgrade() {
                finish_confirm(&ui);
            }
        }
    });
    adding.on_confirm_duplicate({
        let weak = ui.as_weak();
        let send = send.clone();
        move |id, name, folder, action| {
            let existing = with_state(|st| st.confirm_dup.map(|(eid, _)| eid));
            // Downloading it after all: the quality picked goes with it.
            let quality = match action.as_str() {
                "replace" | "again" => weak.upgrade().and_then(|ui| take_confirm_quality(&ui, id as i64)),
                _ => None,
            };
            let new_dl = |dup| Cmd::Confirm { id: id as i64, name: name.to_string(), folder: folder.to_string(), start: true, dup, quality: quality.clone() };
            match action.as_str() {
                // Keep the existing one; drop the new entry.
                "open-existing" | "resume-existing" => {
                    if let Some(eid) = existing {
                        send(if action == "open-existing" { Cmd::OpenFile(eid) } else { Cmd::Resume(vec![eid]) });
                    }
                    send(Cmd::Remove(vec![id as i64], false));
                }
                "replace" => send(new_dl(Some("overwrite"))),
                _ => send(new_dl(None)), // download again under a numbered name
            }
            if let Some(ui) = weak.upgrade() {
                if action == "replace" || action == "again" {
                    confirm_extras(&ui, id as i64, &send);
                }
                finish_confirm(&ui);
            }
        }
    });
    adding.on_cancel_confirm({
        let weak = ui.as_weak();
        let send = send.clone();
        move |id| {
            send(Cmd::Remove(vec![id as i64], false));
            if let Some(ui) = weak.upgrade() {
                finish_confirm(&ui);
            }
        }
    });
    let start_transfer = |ui: &AppWindow, cmd: Cmd, send: &dyn Fn(Cmd)| {
        ui.set_transfer_busy(true);
        ui.set_transfer_result(tr("Working…").into());
        send(cmd);
    };
    prefs.on_import_idm({
        let send = send.clone();
        let weak = ui.as_weak();
        move || {
            if let Some(ui) = weak.upgrade() {
                start_transfer(&ui, Cmd::ImportIdm, &send);
            }
        }
    });
    prefs.on_import_file({
        let send = send.clone();
        let weak = ui.as_weak();
        move || {
            let Some(ui) = weak.upgrade() else { return };
            let picked = rfd::FileDialog::new()
                .set_title(tr("Import downloads from a file"))
                .add_filter(tr("Download lists"), &["txt", "session", "aria2", "lst", "list", "html", "htm", "csv", "json"])
                .add_filter(tr("All files"), &["*"])
                .pick_file();
            if let Some(p) = picked {
                start_transfer(&ui, Cmd::ImportFile(p.to_string_lossy().into_owned()), &send);
            }
        }
    });
    prefs.on_backup_save({
        let send = send.clone();
        let weak = ui.as_weak();
        move || {
            let Some(ui) = weak.upgrade() else { return };
            let picked = rfd::FileDialog::new()
                .set_title(tr("Back up SDM settings"))
                .set_file_name("SDM settings.sdmbackup.json")
                .add_filter(tr("SDM backup"), &["json"])
                .save_file();
            if let Some(p) = picked {
                start_transfer(&ui, Cmd::BackupExport(p.to_string_lossy().into_owned()), &send);
            }
        }
    });
    prefs.on_backup_restore({
        let send = send.clone();
        let weak = ui.as_weak();
        move || {
            let Some(ui) = weak.upgrade() else { return };
            let picked = rfd::FileDialog::new().set_title(tr("Restore SDM settings")).add_filter(tr("SDM backup"), &["json"]).pick_file();
            if let Some(p) = picked {
                start_transfer(&ui, Cmd::BackupImport(p.to_string_lossy().into_owned()), &send);
            }
        }
    });
    ui.global::<App>().on_manage_queues({
        let weak = ui.as_weak();
        move || {
            let Some(ui) = weak.upgrade() else { return };
            let prefs = ui.global::<Prefs>();
            prefs.invoke_open_at(1);
            prefs.set_queue_sel(-1);
            prefs.set_queue_error(SharedString::new());
            prefs.set_jump_queues(true);
            ui.set_show_settings(true);
        }
    });
    // Queues: the editor saves one queue; the whole list goes to the service.
    prefs.on_queue_save({
        let send = send.clone();
        let weak = ui.as_weak();
        move |i, edit| {
            let mut rows: Vec<QueueEdit> = with_state(|st| st.queues.iter().map(queue_to_edit).collect());
            match rows.get_mut(i.max(0) as usize) {
                Some(row) if i >= 0 => *row = edit,
                _ => rows.push(edit),
            }
            match rows.iter().map(edit_to_queue).collect::<Result<Vec<_>, _>>() {
                Ok(list) => send(Cmd::SetQueues(list)),
                Err(msg) => {
                    if let Some(ui) = weak.upgrade() {
                        ui.set_queue_error(msg.into());
                    }
                }
            }
        }
    });
    prefs.on_queue_remove({
        let send = send.clone();
        move |i| {
            let mut list = with_state(|st| st.queues.clone());
            // The main queue can't be deleted.
            if (i as usize) < list.len() && list[i as usize].id != sdm_proto::MAIN_QUEUE {
                list.remove(i as usize);
                send(Cmd::SetQueues(list));
            }
        }
    });
    prefs.on_queue_set_running({
        let weak = ui.as_weak();
        move |i, on| {
            let Some(ui) = weak.upgrade() else { return };
            if let Some(id) = with_state(|st| st.queues.get(i.max(0) as usize).map(|q| q.id.clone())) {
                ui.global::<App>().invoke_queue_run(id.into(), on);
            }
        }
    });
    ui.on_move_to_queue({
        let send = send.clone();
        let weak = ui.as_weak();
        move |i| {
            let Some(ui) = weak.upgrade() else { return };
            let (ids, queue) = with_state(|st| (st.expand_ids(st.selection.iter().copied()), st.queues.get(i.max(0) as usize).map(|q| (q.id.clone(), q.name.clone()))));
            ui.global::<App>().set_show_move_queue(false);
            let Some((q, name)) = queue else { return };
            // Undo puts each download back in its own queue.
            let before: Vec<(i64, String)> = with_state(|st| ids.iter().filter_map(|id| st.all.get(id)).filter(|d| d.queue != q).map(|d| (d.id, d.queue.clone())).collect());
            if before.is_empty() {
                return;
            }
            let n = before.len();
            send(Cmd::MoveToQueue(ids, q));
            show_note(&ui, trn!("Moved {n} download to {queue}", "Moved {n} downloads to {queue}", n, queue = name), Some(Undo::Move(before)));
        }
    });
    prefs.on_sites_add({
        let weak = ui.as_weak();
        move || {
            if let Some(ui) = weak.upgrade() {
                ui.set_site_edit(profile_to_edit(-1, &SiteProfile::default()));
                ui.set_site_error(SharedString::new());
                ui.set_show_site_editor(true);
            }
        }
    });
    prefs.on_sites_edit({
        let weak = ui.as_weak();
        move |i| {
            let Some(ui) = weak.upgrade() else { return };
            if let Some(p) = with_state(|st| st.profiles.get(i as usize).cloned()) {
                ui.set_site_edit(profile_to_edit(i, &p));
                ui.set_site_error(SharedString::new());
                ui.set_show_site_editor(true);
            }
        }
    });
    prefs.on_sites_remove({
        let send = send.clone();
        move |i| {
            let mut list = with_state(|st| st.profiles.clone());
            if (i as usize) < list.len() {
                list.remove(i as usize);
                send(Cmd::SetProfiles(list, false));
            }
        }
    });
    prefs.on_sites_toggle({
        let send = send.clone();
        move |i, on| {
            let mut list = with_state(|st| st.profiles.clone());
            if let Some(p) = list.get_mut(i as usize) {
                p.enabled = on;
                send(Cmd::SetProfiles(list, false));
            }
        }
    });
    prefs.on_site_save({
        let send = send.clone();
        let weak = ui.as_weak();
        move |e| {
            let mut list = with_state(|st| st.profiles.clone());
            match edit_to_profile(&e) {
                Ok(p) => {
                    match list.get_mut(e.index.max(0) as usize).filter(|_| e.index >= 0) {
                        Some(slot) => *slot = p,
                        None => list.push(p),
                    }
                    send(Cmd::SetProfiles(list, true));
                }
                Err(msg) => {
                    if let Some(ui) = weak.upgrade() {
                        ui.set_site_error(msg.into());
                    }
                }
            }
        }
    });
    prefs.on_rules_add({
        let weak = ui.as_weak();
        move || {
            if let Some(ui) = weak.upgrade() {
                ui.set_rule_edit(rule_to_edit(-1, &Rule::default()));
                ui.set_rule_error(SharedString::new());
                ui.set_rule_test_result(SharedString::new());
                ui.set_show_rule_editor(true);
            }
        }
    });
    prefs.on_rules_edit({
        let weak = ui.as_weak();
        move |i| {
            let Some(ui) = weak.upgrade() else { return };
            if let Some(r) = with_state(|st| st.rules.get(i as usize).cloned()) {
                ui.set_rule_edit(rule_to_edit(i, &r));
                ui.set_rule_error(SharedString::new());
                ui.set_rule_test_result(SharedString::new());
                ui.set_show_rule_editor(true);
            }
        }
    });
    prefs.on_rules_remove({
        let send = send.clone();
        move |i| {
            let mut rules = with_state(|st| st.rules.clone());
            if (i as usize) < rules.len() {
                rules.remove(i as usize);
                send(Cmd::SetRules(rules, false));
            }
        }
    });
    prefs.on_rules_move({
        let send = send.clone();
        move |a, b| {
            let mut rules = with_state(|st| st.rules.clone());
            if a >= 0 && b >= 0 && (a as usize) < rules.len() && (b as usize) < rules.len() {
                rules.swap(a as usize, b as usize);
                send(Cmd::SetRules(rules, false));
            }
        }
    });
    prefs.on_rules_toggle({
        let send = send.clone();
        move |i, on| {
            let mut rules = with_state(|st| st.rules.clone());
            if let Some(r) = rules.get_mut(i as usize) {
                r.enabled = on;
                send(Cmd::SetRules(rules, false));
            }
        }
    });
    prefs.on_rule_save({
        let send = send.clone();
        let weak = ui.as_weak();
        move |e| {
            let mut rules = with_state(|st| st.rules.clone());
            let base = (e.index >= 0).then(|| rules.get(e.index as usize).cloned()).flatten();
            match edit_to_rule(&e, base.as_ref()) {
                Ok(r) => {
                    match rules.get_mut(e.index.max(0) as usize).filter(|_| e.index >= 0) {
                        Some(slot) => *slot = r,
                        None => rules.push(r),
                    }
                    send(Cmd::SetRules(rules, true));
                }
                Err(msg) => {
                    if let Some(ui) = weak.upgrade() {
                        ui.set_rule_error(msg.into());
                    }
                }
            }
        }
    });
    prefs.on_rule_test({
        let send = send.clone();
        let weak = ui.as_weak();
        move |e, url, name| {
            let base = with_state(|st| (e.index >= 0).then(|| st.rules.get(e.index as usize).cloned()).flatten());
            match edit_to_rule(&e, base.as_ref()) {
                Ok(r) => send(Cmd::TestRule(r, url.trim().to_string(), name.trim().to_string())),
                Err(msg) => {
                    if let Some(ui) = weak.upgrade() {
                        ui.set_rule_test_result(msg.into());
                    }
                }
            }
        }
    });
    ui.on_compute_hash({
        let send = send.clone();
        move |id| send(Cmd::Hash(id as i64))
    });
    prefs.on_clear_history({
        let send = send.clone();
        move || send(Cmd::ClearHistory)
    });
    prefs.on_install_ffmpeg({
        let send = send.clone();
        move || send(Cmd::InstallFfmpeg)
    });
    prefs.on_browse_folder(|current| browse_folder(&current));
    prefs.on_save({
        let weak = ui.as_weak();
        move |data| {
            let language = i18n::choice_codes().get(data.language_index.max(0) as usize).copied().unwrap_or("").to_string();
            let (base, language_changed) = with_state(|st| {
                st.theme = data.theme_index;
                st.cjk_font = data.cjk_font;
                let changed = st.language != language;
                st.language = language.clone();
                (st.settings.clone(), changed)
            });
            if let Some(ui) = weak.upgrade() {
                ui.invoke_set_scheme(data.theme_index);
                set_menu_theme(data.theme_index);
                let mut cur = ui.get_settings();
                cur.theme_index = data.theme_index;
                cur.cjk_font = data.cjk_font;
                cur.language_index = data.language_index;
                ui.set_settings(cur);
                save_view(&ui);
                if language_changed {
                    switch_language(&ui, &language);
                }
            }
            let s = settings_from_ui(&base, &data);
            with_state(|st| st.send_settings(s));
        }
    });
    ui.global::<App>().on_view_changed({
        let weak = ui.as_weak();
        move || {
            if let Some(ui) = weak.upgrade() {
                save_view(&ui);
            }
        }
    });
    ui.global::<App>().on_palette_query({
        let weak = ui.as_weak();
        move |q| {
            if let Some(ui) = weak.upgrade() {
                ui.set_palette_items(Rc::new(VecModel::from(palette_items(&q))).into());
            }
        }
    });
    ui.on_palette_run({
        let weak = ui.as_weak();
        let send = send.clone();
        move |id| {
            let Some(ui) = weak.upgrade() else { return };
            run_palette(&ui, id.as_str(), &send);
        }
    });
    wire_status(&ui);

    let r = ui.run();
    // A removal whose Undo hadn't run out yet still happens.
    flush_pending_remove();
    r
}

/// The status bar's flyouts, the InfoBar's button and Undo.
fn wire_status(ui: &AppWindow) {
    let app = ui.global::<App>();
    app.set_speed_presets(Rc::new(VecModel::from(status::presets())).into());
    app.on_speed_set(|limit_kb, alt| {
        let change = sdm_proto::live::SpeedLimitChange {
            limit: (limit_kb >= 0).then_some(limit_kb as u64 * 1024),
            alt: (alt >= 0).then_some(alt == 1),
            ..Default::default()
        };
        with_state(|st| st.send_speed(change));
    });
    app.on_set_kill_switch(|on| with_state(|st| st.update_settings(|s| s.kill_switch = on)));
    app.on_remote_off({
        let weak = ui.as_weak();
        move || {
            with_state(|st| st.update_settings(|s| s.web_enabled = false));
            if let Some(ui) = weak.upgrade() {
                show_note(&ui, tr("Remote control turned off"), None);
            }
        }
    });
    app.on_info_action({
        let weak = ui.as_weak();
        move |key| {
            if let Some(ui) = weak.upgrade() {
                ui.global::<App>().invoke_act(key);
            }
        }
    });
    app.on_undo({
        let weak = ui.as_weak();
        move || {
            if let Some(ui) = weak.upgrade() {
                undo_last(&ui);
            }
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_quality_picked_in_the_browser_stays_picked_in_the_dialog() {
        let c = |key: &str, label: &str| sdm_proto::MediaChoice { key: key.into(), label: label.into(), ..Default::default() };
        let list = vec![c("h1080", "1080p"), c("h720", "720p"), c("audio", "Audio only")];
        let menu = |current: Option<&str>| quality_menu(sdm_proto::MediaChoices { choices: list.clone(), current: current.map(str::to_string), ..Default::default() }).unwrap();
        // Nothing picked: the Settings default, as before.
        assert_eq!(menu(None).2, 0);
        // Picked on the page: shown picked, and "Start" sends it.
        let (labels, keys, i) = menu(Some("h720"));
        assert_eq!((labels[i].as_str(), keys[i].as_str()), ("720p", "h720"));
        let mut q = QualityPick::default();
        q.set(7, keys);
        q.index = i;
        assert_eq!(q.take_for(7).map(|t| t.0).as_deref(), Some("h720"), "Start keeps the browser's pick");
        // A pick the list doesn't offer ("Best quality" on the page) is added for it.
        let (labels, keys, i) = menu(Some("best"));
        assert_eq!((i, keys[1].as_str(), labels.len()), (1, "best", 5));
        assert_eq!(menu(Some("h1440")).0[1], "1440p");
        // Nothing offered and nothing picked: no list.
        assert!(quality_menu(sdm_proto::MediaChoices::default()).is_none());
    }

    #[test]
    fn settings_patch_has_only_the_changed_fields() {
        let old = Settings { bind_adapter: Some("ProtonVPN".into()), archive_passwords: vec!["a".into()], ..Settings::default() };
        assert!(settings_patch(&old, &old.clone()).is_empty(), "nothing changed: nothing to send");
        // One field: just that one, as the service's settings.update takes it.
        let new = Settings { kill_switch: !old.kill_switch, ..old.clone() };
        assert_eq!(Value::Object(settings_patch(&old, &new)), json!({ "kill_switch": !old.kill_switch }));
        // Several kinds: a number, a list (sent whole), an option turned off (null).
        let new = Settings { media_max_height: 720, archive_passwords: vec!["a".into(), "b".into()], bind_adapter: None, ..old.clone() };
        let patch = settings_patch(&old, &new);
        assert_eq!(Value::Object(patch.clone()), json!({ "media_max_height": 720, "archive_passwords": ["a", "b"], "bind_adapter": null }));
        // Laid over the old settings, the patch gives the new ones.
        let mut merged = serde_json::to_value(&old).unwrap();
        merged.as_object_mut().unwrap().extend(patch);
        assert_eq!(serde_json::from_value::<Settings>(merged).unwrap(), new);
    }

    #[test]
    fn an_old_service_gets_the_whole_settings() {
        assert!(method_missing(&IpcError::Rpc { code: sdm_proto::rpc::METHOD_NOT_FOUND, message: "unknown method settings.update".into() }));
        assert!(!method_missing(&IpcError::Rpc { code: sdm_proto::rpc::INVALID_PARAMS, message: "bad".into() }));
    }

    #[test]
    fn disk_images_get_their_own_icon() {
        assert_eq!(icon_kind("ubuntu-26.04.ISO", "Programs"), "disk");
        assert_eq!(icon_kind("sd-card.img", "General"), "disk");
        assert_eq!(icon_kind("film.mkv", "Video"), "Video");
        assert_eq!(icon_kind("iso", "General"), "General");
        assert_eq!(icon_kind("notes.iso.txt", "Documents"), "Documents");
    }

    #[test]
    fn old_view_files_still_load() {
        // Files from before: the layout choice and the density are ignored.
        let v: ViewState = serde_json::from_str(r#"{"layout":2,"density":0,"sidebar_rail":true,"details_tab":3}"#).unwrap();
        assert!(v.sidebar_rail && v.show_details);
        let out = serde_json::to_string(&v).unwrap();
        assert!(!out.contains("layout") && !out.contains("density"), "{out}");
    }

    fn d(id: i64, name: &str, total: u64, created: i64, status: Status) -> DownloadInfo {
        DownloadInfo {
            id,
            url: format!("https://x/{name}"),
            file_name: Some(name.into()),
            file_path: None,
            dest_dir: String::new(),
            status,
            total: Some(total),
            downloaded: total / 2,
            speed: 0.0,
            eta_secs: None,
            connections: 0,
            resumable: true,
            error: None,
            category: "General".into(),
            created_at: created,
            completed_at: None,
            source: None,
            kind: "http".into(),
            queue: "main".into(),
            needs_link: false,
            page_url: None,
            needs_login: None,
            speed_limit: None,
        }
    }

    #[test]
    fn sites_for_logins_drop_user_and_port() {
        assert_eq!(site_of("https://User:pw@Files.Example.com:8443/a?b"), "files.example.com");
        assert_eq!(site_of("http://127.0.0.1:5000/x"), "127.0.0.1");
        assert_eq!(site_of("http://[::1]:80/x"), "::1");
    }

    #[test]
    fn duplicates_are_found_by_link_name_or_file() {
        let dir = std::env::temp_dir().join(format!("sdm-dup-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let folder = dir.to_string_lossy().into_owned();
        let mut done = d(1, "a.zip", 100, 1, Status::Completed);
        done.dest_dir = folder.clone();
        done.completed_at = Some(1);
        let mut part = d(2, "b.iso", 100, 1, Status::Paused);
        part.dest_dir = folder.clone();
        let all: BTreeMap<i64, DownloadInfo> = [(1, done.clone()), (2, part.clone())].into_iter().collect();

        let mut new = d(9, "zzz", 100, 5, Status::Paused);
        new.url = format!("{}#frag", done.url);
        new.dest_dir = folder.clone();
        let disk = |p: &std::path::Path| p.is_file();
        assert_eq!(find_duplicate(&all, &new, disk).0, 1, "same link");
        assert_eq!(find_duplicate(&all, &new, disk).2, Some(1));

        let mut new = d(9, "B.ISO", 100, 5, Status::Paused);
        new.url = "https://other/b.iso".into();
        new.dest_dir = format!("{folder}\\");
        let (k, text, id) = find_duplicate(&all, &new, disk);
        assert_eq!((k, id), (2, Some(2)), "same name, any case, trailing slash");
        assert!(text.contains("paused at 50%"), "{text}");

        std::fs::write(dir.join("c.pdf"), b"x").unwrap();
        let mut new = d(9, "c.pdf", 100, 5, Status::Paused);
        new.dest_dir = folder.clone();
        assert_eq!(find_duplicate(&all, &new, disk).0, 3, "file on disk");
        new.file_name = Some("d.pdf".into());
        assert_eq!(find_duplicate(&all, &new, disk).0, 0);

        // On the UI thread the disk isn't touched: an unknown path is queued for the worker
        // and counts as absent; the worker's answer is used after that.
        let mut seen = HashMap::new();
        let mut queued = Vec::new();
        new.file_name = Some("c.pdf".into());
        assert_eq!(find_duplicate(&all, &new, |p| on_disk(&mut seen, p, &mut queued)).0, 0);
        assert_eq!(queued, vec![dir.join("c.pdf")]);
        assert_eq!(find_duplicate(&all, &new, |p| on_disk(&mut seen, p, &mut queued)).0, 0, "pending: asked once");
        assert_eq!(queued.len(), 1);
        seen.insert(dir.join("c.pdf"), DiskSeen::Known(true, std::time::Instant::now()));
        assert_eq!(find_duplicate(&all, &new, |p| on_disk(&mut seen, p, &mut queued)).0, 3);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn history_choices_map_both_ways() {
        assert_eq!(history_index(0), 0);
        assert_eq!(history_index(30), 3);
        assert_eq!(history_index(14), 3, "custom values show the next longer choice");
        assert_eq!(history_index(5000), 5);
        let mut base = Settings { history_after_days: 14, ..Settings::default() };
        let mut d = settings_to_ui(&base, 0, false, "");
        assert_eq!(settings_from_ui(&base, &d).history_after_days, 14, "untouched custom value is kept");
        d.history_index = 0;
        assert_eq!(settings_from_ui(&base, &d).history_after_days, 0);
        base.history_after_days = 30;
        d.history_index = 1;
        assert_eq!(settings_from_ui(&base, &d).history_after_days, 1);
    }

    #[test]
    fn search_box_uses_the_query_language() {
        let d = DownloadInfo {
            id: 1,
            url: "https://releases.ubuntu.com/x.iso".into(),
            file_name: Some("ubuntu.iso".into()),
            file_path: None,
            dest_dir: String::new(),
            status: Status::Completed,
            total: Some(5 << 30),
            downloaded: 5 << 30,
            speed: 0.0,
            eta_secs: None,
            connections: 0,
            resumable: true,
            error: None,
            category: "Programs".into(),
            created_at: now_ms(),
            completed_at: None,
            source: None,
            kind: "http".into(),
            queue: "main".into(),
            needs_link: false,
            page_url: None,
            needs_login: None,
            speed_limit: None,
        };
        let f = |key: &str, q: &str| Filter { key: key.into(), query: Query::parse(q, now_ms()) };
        assert!(matches(&f("all", "ubuntu size:>1GB"), &d));
        assert!(!matches(&f("all", "ubuntu size:>10GB"), &d));
        assert!(matches(&f("completed", "site:ubuntu.com"), &d));
        assert!(!matches(&f("failed", ""), &d));
        assert!(!matches(&f("history", ""), &d), "History rows come from the service");
    }

    #[test]
    fn rule_form_round_trip_and_summary() {
        let r = Rule {
            name: "Disk images".into(),
            enabled: false,
            when: RuleMatch {
                host: Some("*.example.com".into()),
                name: Some("*.iso;*.img".into()),
                min_size: Some(100 * 1_048_576),
                source: Some("browser".into()),
                referrer: Some("forum".into()), // not on the form: must survive editing
                ..Default::default()
            },
            then: RuleActions {
                folder: Some("ISOs/{host}".into()),
                category: Some("Programs".into()),
                start_paused: Some(true),
                on_duplicate: Some("skip".into()),
                replace: vec![("_".into(), " ".into())], // not on the form
                ..Default::default()
            },
            stop: true,
        };
        let e = rule_to_edit(3, &r);
        assert_eq!(e.min_mb, "100");
        assert_eq!((e.source_index, e.category_index, e.dup_index), (1, 2, 2));
        assert_eq!(edit_to_rule(&e, Some(&r)).unwrap(), r);
        assert_eq!(
            rule_summary(&r),
            "Site *.example.com, name *.iso;*.img, over 100 MB, from browser → ISOs/{host}, category Programs, paused, duplicates: skip, stop"
        );
        assert_eq!(rule_summary(&Rule::default()), "Every download (no actions)");

        let mut e = rule_to_edit(-1, &Rule::default());
        e.min_mb = "1,5".into();
        let new = edit_to_rule(&e, None).unwrap();
        assert!(new.enabled, "new rules start enabled");
        assert_eq!(new.when.min_size, Some(1_572_864));
        e.max_mb = "lots".into();
        assert!(edit_to_rule(&e, None).unwrap_err().contains("At most"));

        // Sizes the box rounds (to 0.1 MB) are saved unchanged unless edited.
        let odd = Rule { when: RuleMatch { min_size: Some(1_000_000), max_size: Some(5_555_555), ..Default::default() }, ..Default::default() };
        let mut e = rule_to_edit(0, &odd);
        assert_eq!(edit_to_rule(&e, Some(&odd)).unwrap().when.min_size, Some(1_000_000));
        assert_eq!(edit_to_rule(&e, Some(&odd)).unwrap().when.max_size, Some(5_555_555));
        e.min_mb = "2".into();
        assert_eq!(edit_to_rule(&e, Some(&odd)).unwrap().when.min_size, Some(2 * 1_048_576));
    }

    #[test]
    fn post_actions_on_the_rule_form() {
        let r = Rule {
            name: "Archives".into(),
            then: RuleActions {
                post: vec![
                    PostAction::Extract { delete_archive: true },
                    PostAction::Move { folder: "Sorted/{category}".into() },
                    PostAction::Copy { folder: "Backup".into() }, // not on the form: kept
                    PostAction::Open,
                    PostAction::Run { program: r"C:\Tools\scan.exe".into(), args: vec!["--file".into(), "{path}".into(), "two words".into(), "".into()] },
                    PostAction::Webhook { url: "https://hooks.example.com/x".into() },
                ],
                ..Default::default()
            },
            ..Default::default()
        };
        let e = rule_to_edit(0, &r);
        assert!(e.post_extract && e.post_delete_archive && e.post_open);
        assert_eq!(e.post_args, r#"--file {path} "two words" """#);
        assert_eq!(edit_to_rule(&e, Some(&r)).unwrap(), r, "round trip keeps order and the Copy");
        assert_eq!(
            rule_summary(&r),
            "Every download → when done: extract (delete archive), move to Sorted/{category}, copy to Backup, open, run scan.exe, notify hooks.example.com"
        );
        let mut e = e;
        e.post_extract = false;
        e.post_run = "".into();
        let r2 = edit_to_rule(&e, Some(&r)).unwrap();
        assert!(!r2.then.post.iter().any(|a| matches!(a, PostAction::Extract { .. } | PostAction::Run { .. })));
        assert_eq!(split_args(r#"  -a  "b c"  d"#), ["-a", "b c", "d"]);
    }

    #[test]
    fn adapter_choices_list_vpns_first_and_keep_a_missing_one() {
        use sdm_platform::Adapter;
        let a = |name: &str, up: bool, vpn: bool| Adapter {
            name: name.into(),
            description: String::new(),
            up,
            addrs: vec!["10.0.0.2".parse().unwrap()],
            vpn,
        };
        let list = [a("Wi-Fi", true, false), a("ProtonVPN", true, true), a("Ethernet", false, false)];
        let c = adapter_choices(None, &list);
        assert_eq!(c.iter().map(|(n, _)| n.as_str()).collect::<Vec<_>>(), ["ProtonVPN", "Wi-Fi"]);
        assert_eq!(c[0].1, "ProtonVPN (VPN) · 10.0.0.2");
        let c = adapter_choices(Some("WireGuard Home"), &list);
        assert_eq!(c.last().unwrap(), &("WireGuard Home".to_string(), "WireGuard Home (not connected)".to_string()));
        // Round trip through the form keeps the choice even while it's disconnected.
        let s = Settings { bind_adapter: Some("No Such Adapter 42".into()), ..Settings::default() };
        let d = settings_to_ui(&s, 0, false, "");
        assert!(d.adapter_index > 0);
        assert_eq!(settings_from_ui(&s, &d).bind_adapter.as_deref(), Some("No Such Adapter 42"));
        let mut d = d;
        d.adapter_index = 0;
        assert_eq!(settings_from_ui(&s, &d).bind_adapter, None);
    }

    #[test]
    fn queue_form_round_trip() {
        let q = Queue { id: "night".into(), name: "Night".into(), max_active: 2, speed_limit: Some(256 * 1024), stopped: true };
        let e = queue_to_edit(&q);
        assert_eq!((e.max_active.as_str(), e.speed_kb.as_str(), e.running), ("2", "256", false));
        assert_eq!(edit_to_queue(&e).unwrap(), q);
        let blank = QueueEdit { name: "  ".into(), ..Default::default() };
        assert!(edit_to_queue(&blank).is_err());
        let open = QueueEdit { name: "Any".into(), running: true, ..Default::default() };
        assert_eq!(edit_to_queue(&open).unwrap().max_active, 0, "blank = no limit");
        let bad = QueueEdit { name: "X".into(), max_active: "0".into(), ..Default::default() };
        assert!(edit_to_queue(&bad).unwrap_err().contains("1 to 64"));
    }

    #[test]
    fn import_summaries() {
        use sdm_proto::ImportReport;
        assert_eq!(import_summary(&ImportReport::default()), "No downloads found there.");
        assert_eq!(import_summary(&ImportReport { found: 5, added: 5, ..Default::default() }), "Found 5: added 5 (paused).");
        let r = ImportReport { found: 9, added: 4, duplicates: 2, failed: vec!["a: x".into(), "b: y".into(), "c: z".into()] };
        assert_eq!(import_summary(&r), "Found 9: added 4 (paused), 2 already here, 3 skipped (a: x; b: y).");
    }

    #[test]
    fn site_form_round_trip_and_summary() {
        let p = SiteProfile {
            site: "example.com".into(),
            enabled: false,
            max_connections: Some(4),
            per_server: Some(6),
            speed_limit: Some(512 * 1024),
            proxy: Some("socks5://127.0.0.1:9050".into()),
            http2: Some(false),
            user_agent: Some("UA/1".into()),
            headers: vec![("X-Token".into(), "a: b".into())],
            folder: Some("Sites\\example".into()),
            learned: false,
        };
        let e = profile_to_edit(2, &p);
        assert_eq!((e.proxy_mode, e.http2, e.speed_kb.as_str()), (2, 2, "512"));
        assert_eq!(edit_to_profile(&e).unwrap(), p);
        assert_eq!(
            profile_summary(&p),
            "Proxy socks5://127.0.0.1:9050, 4 connections per download, 6 to the site in total, 512 KB/s, HTTP/2 off, custom User-Agent, 1 header, folder Sites\\example"
        );
        let direct = SiteProfile { proxy: Some("direct".into()), ..SiteProfile::default() };
        assert_eq!(profile_to_edit(0, &direct).proxy_mode, 1);
        let mut bad = e.clone();
        bad.max_conn = "99".into();
        assert!(edit_to_profile(&bad).unwrap_err().contains("1 to 32"));
        let mut bad = e.clone();
        bad.headers = "no colon here".into();
        assert!(edit_to_profile(&bad).is_err());
        let mut bad = e;
        bad.proxy = " ".into();
        assert!(edit_to_profile(&bad).unwrap_err().contains("proxy address"));
        // A learned profile becomes the user's once edited.
        let learned = SiteProfile { site: "cdn.test".into(), per_server: Some(2), learned: true, ..SiteProfile::default() };
        assert!(!edit_to_profile(&profile_to_edit(0, &learned)).unwrap().learned);
    }

    #[test]
    fn archive_settings_lines() {
        let base = Settings::default();
        let mut d = settings_to_ui(&base, 0, false, "");
        d.extract_archives = true;
        d.archive_passwords = "pass one\r\n\n  spaced \nlast".into();
        d.allowed_programs = "\"C:\\Tools\\a.exe\"\n\n  C:\\b.exe  ".into();
        let s = settings_from_ui(&base, &d);
        assert!(s.extract_archives);
        assert_eq!(s.archive_passwords, ["pass one", "  spaced ", "last"], "passwords keep their spaces");
        assert_eq!(s.allowed_programs, [r"C:\Tools\a.exe", r"C:\b.exe"]);
        assert_eq!(settings_to_ui(&s, 0, false, "").archive_passwords, "pass one\n  spaced \nlast");
    }

    #[test]
    fn disk_full_pause_is_explained() {
        let mut x = d(1, "big.iso", 10, 1, Status::Paused);
        x.error = Some("not enough disk space: 3.0 GB needed, 512.0 MB free".into());
        let r = to_row(&x, false);
        assert_eq!((r.status.as_str(), r.tone, r.glyph, r.bar_tone), ("Waiting for disk space", 3, 1, 3));
        assert!(r.subtitle.contains("512.0 MB free"));
        assert!(r.status_tip.contains("512.0 MB free"), "the tooltip has the whole message");
        assert_eq!(to_row(&d(2, "a", 10, 1, Status::Paused), false).status, "Paused");
    }

    /// Text first; colour and a glyph only for states that need attention (§3.5).
    #[test]
    fn status_vocabulary() {
        let row = |f: &dyn Fn(&mut DownloadInfo)| {
            let mut x = d(1, "a.iso", 100, 40, Status::Paused);
            f(&mut x);
            let r = to_row(&x, false);
            (r.status.to_string(), r.tone, r.glyph)
        };
        assert_eq!(row(&|_| {}), ("Paused".into(), 1, 0), "paused is grey, not amber");
        assert_eq!(row(&|x| x.status = Status::Downloading), ("Downloading".into(), 0, 0));
        assert_eq!(row(&|x| x.status = Status::Completed), ("Done".into(), 2, 0));
        assert_eq!(row(&|x| x.status = Status::Queued), ("Queued".into(), 1, 0));
        assert_eq!(
            row(&|x| {
                x.status = Status::Queued;
                x.error = Some("Waiting for E: (it isn't available)".into());
            })
            .0,
            "Waiting for E:"
        );
        assert_eq!(row(&|x| x.needs_login = Some("h".into())), ("Needs sign-in".into(), 3, 2));
        assert_eq!(row(&|x| x.needs_link = true), ("Open page in browser".into(), 3, 3));
        let failed = |x: &mut DownloadInfo| {
            x.status = Status::Failed;
            x.error = Some("The server answered 403 Forbidden".into());
        };
        assert_eq!(row(&failed), ("Error: 403 Forbidden".into(), 4, 4));
        let torrent = |x: &mut DownloadInfo| {
            x.status = Status::Downloading;
            x.kind = "torrent".into();
            x.connections = 34;
        };
        assert_eq!(row(&torrent).0, "Downloading · 34 peers");
        // A finished download leaves Progress empty; numbers have three digits.
        let mut x = d(1, "a.iso", 6_120_000_000, 0, Status::Completed);
        x.speed = 5.0;
        let r = to_row(&x, false);
        assert!(!r.show_bar && r.percent.is_empty() && r.speed.is_empty());
        assert_eq!(r.size, "5.70 GB");
        assert_eq!(to_row(&d(2, "b", 0, 0, Status::Queued), false).size, fmt::DASH, "unknown size");
    }

    #[test]
    fn short_errors_keep_the_http_status() {
        assert_eq!(short_error("The server answered 403 Forbidden"), "403 Forbidden");
        assert_eq!(short_error("HTTP 404 Not Found (after 3 redirects)"), "404 Not Found");
        assert_eq!(short_error("Connection reset by the server (tried 5 times)"), "Connection reset by the server (tried 5 times)");
        assert_eq!(short_error("disk 1200 MB"), "disk 1200 MB");
    }

    #[test]
    fn sorting() {
        let a = d(1, "beta", 10, 300, Status::Paused);
        let b = d(2, "Alpha", 30, 100, Status::Downloading);
        let c = d(3, "gamma", 20, 200, Status::Completed);
        let mut v = vec![&a, &b, &c];
        sort_rows(&mut v, "name", false);
        assert_eq!(v.iter().map(|x| x.id).collect::<Vec<_>>(), [2, 1, 3]);
        sort_rows(&mut v, "size", true);
        assert_eq!(v.iter().map(|x| x.id).collect::<Vec<_>>(), [2, 3, 1]);
        sort_rows(&mut v, "added", true);
        assert_eq!(v.iter().map(|x| x.id).collect::<Vec<_>>(), [1, 3, 2]);
        sort_rows(&mut v, "status", false);
        assert_eq!(v[0].id, 2);
        assert_eq!(v[2].id, 3);
    }

    #[test]
    fn settings_roundtrip() {
        let s = Settings { finish_action: "hibernate".into(), media_max_height: 720, capture_min_size: 2048 * 1024, ..Settings::default() };
        let ui = settings_to_ui(&s, 1, true, "");
        assert_eq!(ui.finish_index, 2);
        let mut ui2 = ui.clone();
        ui2.extensions = " .ZIP, iso;mp4 ".into();
        let back = settings_from_ui(&s, &ui2);
        assert_eq!(back.finish_action, "hibernate");
        assert_eq!(back.media_max_height, 720);
        assert_eq!(back.capture_min_size, 2048 * 1024);
        assert_eq!(back.capture_extensions, ["zip", "iso", "mp4"]);
        assert_eq!(ui.theme_index, 1);
        assert!(ui.cjk_font);
    }

    #[test]
    fn file_links_for_local_and_network_paths() {
        assert_eq!(file_url_of(r"\\?\C:\Users\me\My file#1.zip"), "file:///C:/Users/me/My%20file%231.zip");
        assert_eq!(file_url_of(r"\\?\UNC\nas\share\dir\a b.iso"), "file://nas/share/dir/a%20b.iso");
        assert_eq!(file_url_of(r"\\nas\share\x.iso"), "file://nas/share/x.iso");
        assert_eq!(file_url_of(r"D:\x.iso"), "file:///D:/x.iso");
    }

    #[test]
    fn a_saved_window_is_put_back_on_screen() {
        let area = sdm_proto::live::ScreenRect { x: 0, y: 0, width: 1920, height: 1040 };
        let g = WindowGeom { x: 100, y: 80, width: 1280, height: 820, maximized: false };
        assert_eq!(fit_window(g, area), g, "already on screen: unchanged");
        // Left on a monitor that's gone (far right), and larger than this one.
        let off = WindowGeom { x: 3000, y: -500, width: 2560, height: 1400, maximized: true };
        assert_eq!(fit_window(off, area), WindowGeom { x: 0, y: 0, width: 1920, height: 1040, maximized: true });
        let right = WindowGeom { x: 1800, y: 900, width: 1000, height: 600, maximized: false };
        assert_eq!(fit_window(right, area), WindowGeom { x: 920, y: 440, width: 1000, height: 600, maximized: false });
        // A second monitor to the left (negative coordinates) works the same.
        let left = sdm_proto::live::ScreenRect { x: -1600, y: 0, width: 1600, height: 860 };
        assert_eq!(fit_window(WindowGeom { x: -1700, y: 10, width: 800, height: 600, maximized: false }, left).x, -1600);
    }

    #[test]
    fn settings_the_form_cant_show_survive_a_save() {
        // Values set elsewhere (the CLI, an import) that the page rounds or can't list.
        let s = Settings {
            media_max_height: 900,
            web_port: 80,
            web_bind: "192.168.1.20".into(),
            global_speed_limit: 1500,
            capture_min_size: 100_000,
            torrent_upload_limit: 3000,
            torrent_port: 443,
            torrent_seed_ratio: 1.234,
            finish_action: "restart".into(),
            ..Settings::default()
        };
        let ui = settings_to_ui(&s, 0, false, "");
        let back = settings_from_ui(&s, &ui);
        assert_eq!(back.media_max_height, 900);
        assert_eq!((back.web_port, back.web_bind.as_str()), (80, "192.168.1.20"));
        assert_eq!((back.global_speed_limit, back.capture_min_size, back.torrent_upload_limit), (1500, 100_000, 3000));
        assert_eq!(back.torrent_port, 443);
        assert_eq!(back.torrent_seed_ratio, 1.234);
        assert_eq!(back.finish_action, "restart");
        // A field the user changes takes the form's value.
        let mut ui2 = ui.clone();
        ui2.max_height_index = 3;
        ui2.speed_limit_kb = 10;
        ui2.web_lan = false;
        ui2.web_port = 8080;
        let back = settings_from_ui(&s, &ui2);
        assert_eq!((back.media_max_height, back.global_speed_limit), (1080, 10 * 1024));
        assert_eq!((back.web_port, back.web_bind.as_str()), (8080, "127.0.0.1"));
    }

    #[test]
    fn torrent_settings_roundtrip() {
        // Every torrent setting survives Settings → page → Settings unchanged.
        let s = Settings {
            torrent_boost: false,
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
            torrent_seed: false,
            torrent_seed_ratio: 2.5,
            torrent_seed_minutes: 90,
            torrent_ip_filter: Some(r"C:\lists\level1.p2p".into()),
            torrent_anonymous: true,
            torrent_extra_trackers: vec!["udp://a.example:1337/announce".into(), "https://b.example/announce".into()],
            ..Settings::default()
        };
        let ui = settings_to_ui(&s, 0, false, "");
        assert!(ui.t_fixed_port && ui.t_port == 51413 && ui.t_enc_index == 1 && ui.t_seed_ratio == "2.5");
        let back = settings_from_ui(&Settings::default(), &ui);
        let t = |s: &Settings| {
            (
                (s.torrent_boost, s.torrent_port, s.torrent_upnp, s.torrent_natpmp, s.torrent_dht, s.torrent_pex, s.torrent_lsd),
                (s.torrent_encryption.clone(), s.torrent_utp, s.torrent_max_connections, s.torrent_upload_limit, s.torrent_upload_auto),
                (s.torrent_seed, s.torrent_seed_ratio, s.torrent_seed_minutes, s.torrent_ip_filter.clone(), s.torrent_anonymous),
                s.torrent_extra_trackers.clone(),
            )
        };
        assert_eq!(t(&back), t(&s));
        // The defaults too, and "fixed port" off means the automatic port.
        let d = Settings::default();
        let ui = settings_to_ui(&d, 0, false, "");
        assert!(!ui.t_fixed_port && ui.t_seed_ratio == "1.0");
        assert_eq!(t(&settings_from_ui(&d, &ui)), t(&d));
        let mut off = settings_to_ui(&s, 0, false, "");
        off.t_fixed_port = false;
        off.t_seed_ratio = "lots".into();
        let back = settings_from_ui(&s, &off);
        assert_eq!(back.torrent_port, 0);
        assert_eq!(back.torrent_seed_ratio, 2.5, "a ratio that isn't a number keeps the saved one");
    }

    #[test]
    fn fresh_trackers_join_the_staged_list_once() {
        let (text, n) = merge_tracker_lines("udp://a:1/announce

  udp://b:2/announce  ", &["UDP://a:1/announce/".into(), "udp://c:3/announce".into()]);
        assert_eq!(text, "udp://a:1/announce
udp://b:2/announce
udp://c:3/announce");
        assert_eq!(n, 1);
        assert_eq!(merge_tracker_lines("", &["udp://c:3/announce".into()]), ("udp://c:3/announce".into(), 1));
    }

    #[test]
    fn seeding_ratio_text() {
        assert_eq!((ratio_text(1.0), ratio_text(2.5), ratio_text(1.25), ratio_text(0.0)), ("1.0".into(), "2.5".into(), "1.25".into(), "0".into()));
        assert_eq!(parse_ratio(" 1,5 "), Some(1.5));
        assert_eq!(parse_ratio("0"), Some(0.0));
        assert_eq!(parse_ratio("-1"), None);
        assert_eq!(parse_ratio("x"), None);
        assert_eq!(parse_ratio("1e9"), Some(1000.0));
    }

    #[test]
    fn torrent_status_line() {
        use sdm_proto::live::TorrentNetwork;
        let s = Settings::default();
        let n = |reach: &str, fw: &str| TorrentNetwork {
            running: true,
            listen_port: Some(51413),
            reachability: reach.into(),
            firewall: fw.into(),
            ..Default::default()
        };
        let v = torrent_net_view(&TorrentNetwork { firewall: "allowed".into(), ..Default::default() }, &s);
        assert_eq!((v.severity.as_str(), v.firewall_fix), ("info", false));

        let v = torrent_net_view(&TorrentNetwork { mapped_by: Some("NAT-PMP".into()), external_port: Some(51413), ..n("mapped", "allowed") }, &s);
        assert_eq!(v.severity, "success");
        assert!(v.text.contains("51413") && v.text.contains("NAT-PMP") && !v.text.contains("outside"), "{}", v.text);

        let v = torrent_net_view(&TorrentNetwork { mapped_by: Some("UPnP".into()), external_port: Some(51413), ..n("mapped_unreached", "allowed") }, &s);
        assert!(v.text.contains("no peer has connected in") && v.hint.contains("CGNAT"), "{:?}", v.text);
        let v = torrent_net_view(&n("not_reachable", "allowed"), &s);
        assert_eq!(v.severity, "warning");
        assert!(v.hint.contains("router's settings"), "{}", v.hint);
        let off = Settings { torrent_upnp: false, torrent_natpmp: false, ..Settings::default() };
        assert!(torrent_net_view(&n("not_reachable", "allowed"), &off).hint.contains("above"));

        // The firewall: blocked is a warning with the fix button; no rule offers the fix too.
        let v = torrent_net_view(&n("unknown", "blocked"), &s);
        assert!(v.firewall_fix && v.severity == "warning" && v.hint.contains("Firewall"), "{v:?}");
        let v = torrent_net_view(&n("reachable", "no_rule"), &s);
        assert!(v.firewall_fix && v.severity == "success");
        assert!(!torrent_net_view(&n("reachable", "off"), &s).firewall_fix);

        let v = torrent_net_view(&TorrentNetwork { listen_error: Some("address in use".into()), ..n("unknown", "allowed") }, &s);
        assert!(v.severity == "error" && v.text.contains("address in use"));
    }

    #[test]
    fn secrets_hidden_in_properties() {
        let det = Details {
            info: d(1, "a.bin", 1, 0, Status::Completed),
            headers: vec![("Cookie".into(), "session=secret".into()), ("Referer".into(), "https://x/".into())],
            checksum: None,
            state_path: None,
        };
        let p = props_from(&det);
        assert!(!p.headers.contains("secret"));
        assert!(p.headers.contains("Referer: https://x/"));
    }
}

#[cfg(test)]
mod ui_tests {
    use super::*;
    use i_slint_backend_testing::ElementHandle;
    use std::cell::Cell;

    /// Render screens with the real software renderer to PNGs (visual review without
    /// driving the desktop). It sets the platform, so run it alone:
    /// `cargo test -p sdm-ui -- --ignored --exact ui_tests::snapshots`.
    /// Output: $SDM_SNAPSHOT_DIR (default target/ui-snapshots). `list-<theme>.png`
    /// is the seeded demo list (`seed_demo`) with the details pane open.
    #[test]
    #[ignore]
    fn snapshots() {
        // The demo list has Chinese names: load the fallback font, as the app does for them.
        if let Some(font) = cjk_fallback_font() {
            // SAFETY: set before the platform starts; this test runs alone.
            unsafe { std::env::set_var("SLINT_FONT_PATH", font) };
        }
        slint::platform::set_platform(Box::new(i_slint_backend_testing::TestingBackend::new(
            i_slint_backend_testing::TestingBackendOptions {
                threading: true,
                renderer_name: Some("software".into()),
                ..Default::default()
            },
        )))
        .unwrap();
        let out = std::env::var_os("SDM_SNAPSHOT_DIR")
            .map(std::path::PathBuf::from)
            .unwrap_or_else(|| std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../target/ui-snapshots"));
        std::fs::create_dir_all(&out).unwrap();
        // SDM_SNAPSHOT_ONLY=status,empty renders only the shots whose names contain one of those.
        let only: Vec<String> = std::env::var("SDM_SNAPSHOT_ONLY").map(|v| v.split(',').map(str::to_string).collect()).unwrap_or_default();
        let save = |ui: &AppWindow, name: &str| {
            if !only.is_empty() && !only.iter().any(|o| name.contains(o.as_str())) {
                return;
            }
            let shot = ui.window().take_snapshot().unwrap();
            let f = std::fs::File::create(out.join(format!("{name}.png"))).unwrap();
            let mut enc = png::Encoder::new(std::io::BufWriter::new(f), shot.width(), shot.height());
            enc.set_color(png::ColorType::Rgba);
            enc.set_depth(png::BitDepth::Eight);
            enc.write_header().unwrap().write_image_data(shot.as_bytes()).unwrap();
        };
        // The populated list with the details pane open, light and dark.
        for (dark, tag) in [(false, "light"), (true, "dark")] {
            let ui = AppWindow::new().unwrap();
            ui.invoke_set_scheme(if dark { 1 } else { 2 });
            seed_demo(&ui);
            ui.show().unwrap();
            ui.window().set_size(slint::PhysicalSize::new(1280, 820));
            save(&ui, &format!("list-{tag}"));
            // The sidebar as a rail (Ctrl+B), the details collapsed to their tab strip.
            ui.global::<App>().set_sidebar_rail(true);
            ui.set_show_details(false);
            save(&ui, &format!("list-rail-{tag}"));
            ui.global::<App>().set_sidebar_rail(false);
            ui.set_show_details(true);
            // Nothing selected: "Resume all" / "Pause all", the details pane's empty state.
            with_state(|st| st.selection.clear());
            refresh_selection(&ui);
            save(&ui, &format!("list-no-selection-{tag}"));
            // The column chooser: right-click on the header.
            let at = slint::LogicalPosition::new(700.0, 94.0);
            let button = slint::platform::PointerEventButton::Right;
            ui.window().dispatch_event(slint::platform::WindowEvent::PointerMoved { position: at });
            ui.window().dispatch_event(slint::platform::WindowEvent::PointerPressed { position: at, button });
            ui.window().dispatch_event(slint::platform::WindowEvent::PointerReleased { position: at, button });
            save(&ui, &format!("column-chooser-{tag}"));
            ui.window().dispatch_event(slint::platform::WindowEvent::KeyPressed { text: slint::platform::Key::Escape.into() });
            ui.window().dispatch_event(slint::platform::WindowEvent::KeyReleased { text: slint::platform::Key::Escape.into() });
            // The narrowest window: commands collapse to icons, Added and Size drop out.
            ui.window().set_size(slint::PhysicalSize::new(960, 640));
            save(&ui, &format!("list-narrow-{tag}"));
            // (No 150 % shot: the testing backend's take_snapshot sizes its buffer without the
            // scale factor and panics.)
            ui.hide().unwrap();
        }
        // The details pane: every tab with live data, each docking mode, light and dark.
        for (dark, tag) in [(false, "light"), (true, "dark")] {
            let ui = AppWindow::new().unwrap();
            ui.invoke_set_scheme(if dark { 1 } else { 2 });
            seed_demo(&ui);
            ui.show().unwrap();
            ui.window().set_size(slint::PhysicalSize::new(1280, 820));
            let pane = ui.global::<DetailsView>();
            let tab = |key: &str| pane.set_tab(key.into());
            // A running HTTP download with 16 connections (id 1, selected by seed_demo).
            details::apply_connections(&ui, &demo_connections());
            details::apply_speed(&ui, &demo_history(12.4, 7), &SpeedHistory { samples: demo_speed(12.4, 7).iter().zip(demo_speed(15.0, 3)).map(|(a, b)| a + b).collect(), ..Default::default() });
            details::apply_headers(&ui, demo_headers());
            details::apply_log(&ui, &demo_log(false));
            for key in ["general", "segments", "speed", "headers", "log"] {
                tab(key);
                save(&ui, &format!("details-{key}-{tag}"));
            }
            // The torrent (id 4): why it may be slow, files, peers, trackers.
            select(&ui, 4);
            details::apply_torrent(&ui, &demo_torrent());
            details::apply_peers(&ui, &demo_peers());
            details::apply_speed(&ui, &demo_history(2.6, 11), &demo_history(28.0, 5));
            details::apply_log(&ui, &demo_log(false)[..3]);
            for key in ["general", "files", "peers", "trackers", "speed"] {
                tab(key);
                save(&ui, &format!("details-torrent-{key}-{tag}"));
            }
            // An unsaved file choice: Save and Undo changes light up.
            tab("files");
            pane.invoke_toggle_file(3);
            save(&ui, &format!("details-torrent-files-changed-{tag}"));
            // A finished download (id 20): only what applies (no speed, no resume support,
            // no progress strip); then the same with its file gone.
            select(&ui, 20);
            tab("general");
            save(&ui, &format!("details-done-general-{tag}"));
            ROW_CTX.with(|c| c.borrow_mut().missing.insert(20));
            rebuild(&ui);
            select(&ui, 20);
            save(&ui, &format!("details-missing-general-{tag}"));
            ROW_CTX.with(|c| c.borrow_mut().missing.remove(&20));
            rebuild(&ui);
            // A failed download (id 12) with its log.
            select(&ui, 12);
            details::apply_log(&ui, &demo_log(true));
            for key in ["general", "log"] {
                tab(key);
                save(&ui, &format!("details-failed-{key}-{tag}"));
            }
            // A multi-part set row: its parts summary and its parts.
            let set = with_state(|st| st.groups.keys().copied().next()).expect("the demo set");
            select(&ui, set);
            for key in ["general", "files"] {
                tab(key);
                save(&ui, &format!("details-set-{key}-{tag}"));
            }
            // Several downloads.
            with_state(|st| st.selection = BTreeSet::from([1, 3, 4, 9]));
            refresh_selection(&ui);
            save(&ui, &format!("details-multi-{tag}"));
            // Docked on the right: General and Segments of the ISO, then collapsed to its strip.
            select(&ui, 1);
            details::apply_connections(&ui, &demo_connections());
            pane.set_dock(1);
            for key in ["general", "segments"] {
                tab(key);
                save(&ui, &format!("details-right-{key}-{tag}"));
            }
            select(&ui, 4);
            details::apply_torrent(&ui, &demo_torrent());
            tab("general");
            save(&ui, &format!("details-right-torrent-{tag}"));
            ui.set_show_details(false);
            save(&ui, &format!("details-right-collapsed-{tag}"));
            // Collapsed at the bottom: just the tab strip. Hidden: no pane at all.
            pane.set_dock(0);
            save(&ui, &format!("details-bottom-collapsed-{tag}"));
            ui.set_show_details(true);
            pane.set_dock(2);
            save(&ui, &format!("details-hidden-{tag}"));
            ui.hide().unwrap();
        }
        // The logical sizes real windows have (take_snapshot can't scale, so 125 % and 150 %
        // are their logical sizes): 1280×720, 1024×700, 1280×820 at 150 %, 1366×768 at 125 %.
        // Every details tab, nothing selected, and Settings, in each. Light only: dark has
        // the same geometry.
        for (w, h) in [(1280, 720), (1024, 700), (853, 547), (1097, 640)] {
            let ui = AppWindow::new().unwrap();
            ui.invoke_set_scheme(2);
            seed_demo(&ui);
            ui.show().unwrap();
            ui.window().set_size(slint::PhysicalSize::new(w, h));
            let size = format!("{w}x{h}");
            let pane = ui.global::<DetailsView>();
            details::apply_connections(&ui, &demo_connections());
            details::apply_speed(&ui, &demo_history(12.4, 7), &demo_history(30.0, 3));
            details::apply_headers(&ui, demo_headers());
            details::apply_log(&ui, &demo_log(false));
            for key in ["general", "segments", "speed", "headers", "log"] {
                pane.set_tab(key.into());
                save(&ui, &format!("size-{size}-{key}"));
            }
            select(&ui, 4);
            details::apply_torrent(&ui, &demo_torrent());
            details::apply_peers(&ui, &demo_peers());
            for key in ["general", "files", "peers", "trackers"] {
                pane.set_tab(key.into());
                save(&ui, &format!("size-{size}-torrent-{key}"));
            }
            with_state(|st| st.selection.clear());
            refresh_selection(&ui);
            save(&ui, &format!("size-{size}-no-selection"));
            ui.hide().unwrap();
        }
        // The pages and the Add dialog (R5, R6) at every size of the matrix, light and dark:
        // the Link Grabber, each Settings section (and its editors, a search,
        // unsaved changes), and the Add dialog's states.
        for (w, h) in [(1280, 720), (1024, 700), (853, 547), (1097, 640)] {
            for (dark, tag) in [(false, "light"), (true, "dark")] {
                let size = format!("{w}x{h}-{tag}");
                let ui = AppWindow::new().unwrap();
                ui.invoke_set_scheme(if dark { 1 } else { 2 });
                seed_demo(&ui);
                ui.show().unwrap();
                ui.window().set_size(slint::PhysicalSize::new(w, h));
                let app = ui.global::<App>();

                // ------------------------------------------------ Link Grabber
                seed_grabber(&ui);
                app.set_page("grabber".into());
                save(&ui, &format!("grabber-{size}"));
                // A second list (a site crawl still reading): packages with headings; the set open.
                let key = ui.global::<Grabber>().get_rows().row_data(0).map(|r| r.key).unwrap_or(0);
                with_state(|st| st.grabs[0].expand(key));
                apply_event(&ui, Event::Grab { grab: demo_crawl() });
                app.set_page("grabber".into());
                save(&ui, &format!("grabber-packages-{size}"));
                with_state(|st| st.grabs.clear());
                grab_refresh(&ui);
                save(&ui, &format!("grabber-empty-{size}"));

                // ------------------------------------------------ Settings
                seed_settings(&ui);
                let prefs = ui.global::<Prefs>();
                ui.set_show_settings(true);
                for (i, name) in ["general", "downloads", "network", "torrents", "automation", "media", "remote"].iter().enumerate() {
                    prefs.invoke_open_at(i as i32);
                    save(&ui, &format!("settings-{name}-{size}"));
                }
                // The editors beside (or under) their tables, found by a search.
                prefs.set_queue_edit(prefs.get_queues().row_data(1).unwrap());
                prefs.set_queue_sel(1);
                prefs.set_query("queue".into());
                save(&ui, &format!("settings-queue-editor-{size}"));
                prefs.set_queue_sel(-1);
                prefs.set_query("site".into());
                ui.set_show_site_editor(true);
                save(&ui, &format!("settings-site-editor-{size}"));
                ui.set_show_site_editor(false);
                prefs.invoke_open_at(4);
                ui.set_show_rule_editor(true);
                save(&ui, &format!("settings-rule-editor-{size}"));
                ui.set_show_rule_editor(false);
                prefs.set_query("limit".into());
                save(&ui, &format!("settings-search-{size}"));
                prefs.invoke_open_at(1);
                let mut staged = prefs.get_staged();
                staged.max_active = 6;
                prefs.set_staged(staged);
                save(&ui, &format!("settings-unsaved-{size}"));
                prefs.invoke_reset();
                ui.set_show_settings(false);

                // ------------------------------------------------ Add download
                let a = ui.global::<Adding>();
                demo_add_single(&ui);
                ui.set_show_add(true);
                save(&ui, &format!("add-single-{size}"));
                a.set_more(true);
                save(&ui, &format!("add-more-{size}"));
                a.set_more(false);
                a.set_dup_kind(1);
                a.set_dup_text("You downloaded this file 2 days ago (5.70 GB).".into());
                save(&ui, &format!("add-duplicate-{size}"));
                demo_add_media(&ui);
                save(&ui, &format!("add-media-{size}"));
                demo_add_many(&ui);
                save(&ui, &format!("add-many-{size}"));
                ui.set_show_add(false);
                // A download the browser handed over (the old "Download info").
                ui.set_confirm_data(ConfirmData {
                    id: 1,
                    url: "https://releases.example.com/ubuntu-26.04-desktop-amd64.iso".into(),
                    name: "ubuntu-26.04-desktop-amd64.iso".into(),
                    size: "5.70 GB".into(),
                    category: "Programs".into(),
                    resumable: "Supported".into(),
                    note: tr("The server supports resuming, so you can pause at any time.").into(),
                    captured: true,
                    ..Default::default()
                });
                a.set_name(SharedString::new());
                ui.set_confirm_folder(r"C:\Users\you\Downloads\Programs".into());
                ui.set_show_confirm(true);
                save(&ui, &format!("add-confirm-{size}"));
                ui.set_show_confirm(false);
                // The site crawl's options (its results go to the Link Grabber).
                ui.set_site_grab_url("https://example.com/downloads/".into());
                ui.set_show_site_grab(true);
                save(&ui, &format!("crawl-{size}"));
                ui.set_show_site_grab(false);

                // ------------------------------------------------ status bar (R7)
                // Every flyout, with a schedule holding downloads.
                app.set_page("".into());
                let mut sb = demo_status();
                sb.schedule = Some(sdm_proto::live::ScheduleState { start: "01:00".into(), stop: "07:00".into(), next_start: Some(now_ms() + 3_600_000), next_stop: Some(now_ms() + 7_200_000) });
                sb.speed_limit = sdm_proto::live::SpeedLimit { limit: 5 << 20, alt_limit: 1 << 20, alt: false, effective: 5 << 20 };
                seed_spark(&ui, &demo_history(20.0, 9));
                apply_status_bar(&ui, &sb);
                for name in ["speed", "quota", "adapter", "remote", "schedule"] {
                    ui.invoke_show_status_flyout(name.into());
                    save(&ui, &format!("status-{name}-{size}"));
                    escape(&ui);
                }
                // An action's result with Undo; then the kill switch holding (the InfoBar).
                remove_with_undo(&ui, vec![9]);
                save(&ui, &format!("status-undo-{size}"));
                undo_last(&ui);
                sb.adapter = Some(sdm_proto::live::AdapterState { name: "ProtonVPN".into(), up: false, kill_switch: true, holding: true });
                apply_status_bar(&ui, &sb);
                save(&ui, &format!("infobar-held-{size}"));
                apply_status_bar(&ui, &demo_status());

                // ------------------------------------------------ empty states (§3.14)
                let view = |key: &str| {
                    ui.global::<App>().invoke_set_filter(key.into());
                    rebuild(&ui);
                };
                view("cat:Images");
                save(&ui, &format!("empty-filter-{size}"));
                ui.set_search("ubuntu size:>100GB".into());
                view("all");
                save(&ui, &format!("empty-search-{size}"));
                ui.set_search(SharedString::new());
                view("history");
                save(&ui, &format!("empty-history-{size}"));
                with_state(|st| st.all.clear());
                view("all");
                save(&ui, &format!("empty-first-run-{size}"));
                ui.hide().unwrap();
            }
        }
        // History, and the sidebar with one queue / several.
        for (dark, tag) in [(true, "dark"), (false, "light")] {
            let ui = AppWindow::new().unwrap();
            ui.invoke_set_scheme(if dark { 1 } else { 2 });
            ui.set_connected(true);
            ui.set_status_text(SharedString::new());
            wire_columns(&ui);
            ui.set_counts(Counts { all: 12, completed: 8, history: 1234, ..Default::default() });
            // History view with a filtered search.
            let hist = |id, name: &str, size: &str, added: &str| DownloadRow {
                id,
                name: name.into(),
                size: size.into(),
                kind: 3,
                status: tr("Done").into(),
                tone: 2,
                progress: 1.0,
                category: "Programs".into(),
                added: added.into(),
                ..Default::default()
            };
            ui.set_rows(Rc::new(VecModel::from(vec![
                hist(41, "ubuntu-26.04-desktop-amd64.iso", "5.70 GB", "Oct 12"),
                hist(17, "ubuntu-24.04.3-live-server-amd64.iso", "3.10 GB", "Aug 30"),
                hist(9, "ubuntu-22.04-desktop-amd64.iso", "4.70 GB", "2025-03-02"),
            ]))
            .into());
            ui.set_filter_key("history".into());
            apply_columns(&ui);
            ui.set_search("ubuntu size:>1GB".into());
            ui.show().unwrap();
            ui.window().set_size(slint::PhysicalSize::new(1280, 820));
            save(&ui, &format!("history-{tag}"));
            ui.set_rows(Rc::new(VecModel::<DownloadRow>::default()).into());
            ui.set_search("ubuntu size:>100GB".into());
            save(&ui, &format!("history-nomatch-{tag}"));
            ui.set_filter_key("all".into());
            apply_columns(&ui);
            ui.set_search(SharedString::new());
            // The usual case: only the Main queue. The "Manage queues" button must show.
            ui.global::<App>().set_queues(Rc::new(VecModel::from(vec![queue_views().remove(0)])).into());
            save(&ui, &format!("sidebar-main-only-{tag}"));
            ui.global::<App>().set_queues(Rc::new(VecModel::from(queue_views())).into());
            save(&ui, &format!("sidebar-queues-{tag}"));
            ui.hide().unwrap();
        }
    }

    /// The Link Grabber with links from a release page: a 12-part set on a file host (some
    /// parts still being checked), files on other hosts, a download page, a dead mirror, a
    /// video page and a file outside the size limits.
    fn seed_grabber(ui: &AppWindow) {
        use sdm_proto::grab::{Grab, GrabInfo, GrabLink};
        wire_grabber(ui);
        with_state(|st| st.settings.capture_extensions = ["rar", "zip", "zst", "iso", "mp3", "mkv", "pdf"].iter().map(|s| s.to_string()).collect());
        let link = |url: &str| GrabLink { url: url.into(), kind: "link".into(), ..Default::default() };
        let mut links: Vec<GrabLink> = (1..=12).map(|i| link(&format!("https://files.host.test/rel/Movie.2026.2160p.part{i:02}.rar"))).collect();
        links.push(link("https://mirror.example.net/data/dataset-2026-q3.tar.zst"));
        links.push(link("https://example.com/samples/sample-videos-1080p.mkv"));
        links.push(GrabLink { url: "https://uploads.filehost.test/f/8Jq2".into(), name: Some("installer-pack.zip".into()), kind: "link".into(), ..Default::default() });
        links.push(link("https://dead.example/old/old-mirror.zip"));
        links.push(GrabLink { url: "https://www.youtube.com/watch?v=dQw4".into(), name: Some("Lecture 07 – Distributed systems".into()), text: "48:12".into(), kind: "media".into(), ..Default::default() });
        links.push(link("https://cdn.audio.test/podcast/podcast-episode-212.mp3"));
        links.push(link("https://example.com/samples/tiny-preview.zip"));
        let grab = Grab { id: 1, page: Some("https://example.com/releases/movie-2026".into()), title: Some("Movie.2026 release".into()), source: "browser".into(), links, ..Default::default() };
        grab_arrived(ui, grab, true);
        let file = |index, size: u64| GrabInfo { index, state: "file".into(), size: Some(size), ..Default::default() };
        let mut infos: Vec<GrabInfo> = (0..9).map(|i| file(i, 1_200_000_000)).collect();
        infos.extend([
            file(12, 48_000_000_000),
            GrabInfo { index: 14, state: "page".into(), ..Default::default() },
            GrabInfo { index: 15, state: "offline".into(), ..Default::default() },
            file(16, 1_310_000_000),
            GrabInfo { index: 18, state: "skipped".into(), size: Some(400_000), note: Some("smaller than 1.0 MB".into()), ..Default::default() },
        ]);
        apply_event(ui, Event::GrabInfo { id: 1, infos });
    }

    /// A site crawl still reading pages: a second list on the page.
    fn demo_crawl() -> sdm_proto::grab::Grab {
        let link = |u: &str| sdm_proto::grab::GrabLink { url: u.into(), kind: "link".into(), ..Default::default() };
        sdm_proto::grab::Grab {
            id: 2,
            page: Some("https://docs.example.org/manuals/".into()),
            title: Some("docs.example.org/manuals".into()),
            source: "ui".into(),
            links: vec![link("https://docs.example.org/manuals/admin-guide.pdf"), link("https://docs.example.org/manuals/user-guide.pdf")],
            busy: Some("Reading 12 of 200 pages…".into()),
            ..Default::default()
        }
    }

    /// Settings with something in every list: adapters, rules, sites, archive passwords, an
    /// import result, the tools line.
    fn seed_settings(ui: &AppWindow) {
        let base = Settings { extract_archives: true, kill_switch: true, archive_passwords: vec!["hunter2".into(), "forum-2026".into()], allowed_programs: vec![r"C:\Tools\scan.exe".into()], ..Settings::default() };
        let mut s = settings_to_ui(&base, 0, false, "");
        s.language_labels = Rc::new(VecModel::from(vec![SharedString::from("Follow Windows"), "English".into(), "Deutsch".into()])).into();
        s.adapter_labels = Rc::new(VecModel::from(vec![SharedString::from("Any adapter (normal)"), "ProtonVPN (VPN) · 10.2.0.2".into(), "Wi-Fi · 192.168.1.20".into()])).into();
        s.adapter_names = Rc::new(VecModel::from(vec![SharedString::from("ProtonVPN"), "Wi-Fi".into()])).into();
        s.adapter_index = 1;
        ui.set_settings(s);
        ui.global::<Prefs>().invoke_reset();
        // Settings › Torrents: a port the router didn't forward, no firewall rule yet.
        let net = sdm_proto::live::TorrentNetwork {
            running: true,
            listen_port: Some(51413),
            reachability: "not_reachable".into(),
            firewall: "no_rule".into(),
            ..Default::default()
        };
        apply_torrent_network(ui, &net);
        let rules = [
            Rule {
                name: "Disk images".into(),
                when: RuleMatch { name: Some("*.iso;*.img".into()), min_size: Some(100 * 1_048_576), ..Default::default() },
                then: RuleActions { folder: Some("ISOs/{host}".into()), ..Default::default() },
                ..Default::default()
            },
            Rule {
                name: "Lecture videos".into(),
                when: RuleMatch { host: Some("*.university.test".into()), mime: Some("video/".into()), ..Default::default() },
                then: RuleActions { folder: Some("Lectures/{date:%Y-%m}".into()), rename: Some("{date} {name}.{ext}".into()), post: vec![PostAction::Extract { delete_archive: false }, PostAction::Webhook { url: "https://hooks.example.com/sdm".into() }], ..Default::default() },
                ..Default::default()
            },
            Rule { name: "Big files at night".into(), enabled: false, when: RuleMatch { min_size: Some(2048 * 1_048_576), ..Default::default() }, then: RuleActions { start_paused: Some(true), ..Default::default() }, ..Default::default() },
        ];
        set_rules(ui, rules.to_vec());
        ui.set_rule_edit(rule_to_edit(1, &rules[1]));
        ui.set_rule_test_result(describe_outcome(&RuleOutcome { matched: vec!["Lecture videos".into()], folder: Some(r"C:\Users\you\Downloads\Lectures\2026-11".into()), file_name: Some("2026-11-28 week3.mp4".into()), ..Default::default() }).into());
        let sites = vec![
            SiteProfile { site: "files.example.com".into(), proxy: Some("socks5://127.0.0.1:9050".into()), max_connections: Some(4), speed_limit: Some(2 << 20), ..SiteProfile::default() },
            SiteProfile { site: "cdn.mirror.test".into(), per_server: Some(2), max_connections: Some(2), learned: true, ..SiteProfile::default() },
            SiteProfile { site: "intranet.local".into(), proxy: Some("direct".into()), http2: Some(true), folder: Some("Work".into()), ..SiteProfile::default() },
        ];
        ui.set_site_edit(profile_to_edit(0, &sites[0]));
        set_profiles(ui, sites);
        ui.set_transfer_result("Found 214: added 198 (paused), 16 already here.".into());
        ui.set_tools_text(tools_text(&ToolsStatus::default()).into());
        ui.set_ffmpeg_missing(true);
    }

    fn demo_add_single(ui: &AppWindow) {
        let a = ui.global::<Adding>();
        a.set_to_grabber(false);
        a.set_address("https://releases.example.com/ubuntu-26.04-desktop-amd64.iso".into());
        a.set_links(1);
        a.set_list_kind(SharedString::new());
        a.set_media(false);
        a.set_probing(false);
        a.set_found_name("ubuntu-26.04-desktop-amd64.iso".into());
        a.set_size("5.70 GB".into());
        a.set_facts("releases.example.com · Resumable · Programs".into());
        a.set_category("Programs".into());
        a.set_default_folder(r"C:\Users\you\Downloads".into());
        a.set_folder(SharedString::new());
        a.set_name(SharedString::new());
        a.set_dup_kind(0);
    }

    fn demo_add_media(ui: &AppWindow) {
        let a = ui.global::<Adding>();
        a.set_address("https://www.youtube.com/watch?v=dQw4w9WgXcQ".into());
        a.set_media(true);
        a.set_dup_kind(0);
        a.set_found_name("Lecture 07 – Distributed systems (full lecture)".into());
        a.set_size(SharedString::new());
        a.set_facts("www.youtube.com · Video page".into());
        a.set_qualities(Rc::new(VecModel::from(vec![
            SharedString::from(tr("Default (as in Settings)")),
            "2160p · VP9 · 2.10 GB".into(),
            "1080p · H.264 · 1.21 GB".into(),
            "720p · H.264 · 640 MB".into(),
            "Audio only · M4A · 58 MB".into(),
        ]))
        .into());
        a.set_quality_index(2);
    }

    fn demo_add_many(ui: &AppWindow) {
        let a = ui.global::<Adding>();
        a.set_address("https://files.host.test/rel/Movie.2026.part[01:12].rar\nhttps://mirror.example.net/data/dataset.tar.zst\nhttps://example.com/readme.pdf".into());
        a.set_links(14);
        a.set_media(false);
        a.set_dup_kind(0);
    }

    /// The Slint test platform is installed once per process and bound to its
    /// thread, so all UI checks run in this one test.
    #[test]
    fn ui_suite() {
        i_slint_backend_testing::init_integration_test_with_system_time();
        // The checks look for English labels whatever this machine's language is (Slint
        // picks a bundled language from the system locale when the first window is made).
        drop(AppWindow::new().unwrap());
        select_slint_language("en");
        confirm_dialog_buttons_send_the_right_flag();
        rows_are_40px();
        navigation_goes_through_the_app_global();
        row_menu_survives_progress_updates();
        window_controls_reach_the_app_global();
        duplicate_dialog_offers_the_right_choices();
        rules_tab_and_editor();
        settings_page_stages_changes();
        add_dialog_one_link_or_many();
        dialogs_take_and_give_back_the_keyboard();
        grabber_page_collects_checks_and_adds();
        history_view_and_clear();
        sites_tab_and_editor();
        import_and_backup_tab();
        torrents_section();
        sidebar_choices();
        queues_in_sidebar_and_dialogs();
        shell_and_table();
        header_takes_the_keyboard();
        details_pane_follows_the_selection();
        bundled_translations_switch_at_runtime();
    }

    /// The `.po` catalogs are compiled in; switching changes the labels at once, no restart.
    fn bundled_translations_switch_at_runtime() {
        let ui = AppWindow::new().unwrap();
        sample_rows(&ui);
        ui.set_counts(Counts { all: 2, history: 5, ..Default::default() });
        ui.show().unwrap();
        ui.window().set_size(slint::LogicalSize::new(1280.0, 820.0));
        assert!(has(&ui, "Settings"));
        select_slint_language("de");
        assert!(has(&ui, "Einstellungen"), "the Settings item in German");
        assert!(!has(&ui, "Settings"));
        // Same catalogs on the Rust side.
        i18n::set_language("de");
        assert_eq!(tr("Settings"), "Einstellungen");
        for code in i18n::LANGUAGES.iter().map(|l| l.code) {
            select_slint_language(code);
            i18n::set_language(code);
            let label = tr("Settings");
            assert_ne!(label, "Settings", "{code}");
            assert!(has(&ui, &label), "{code}: no {label:?}");
        }
        select_slint_language("en");
        i18n::set_language("en");
        assert!(has(&ui, "Settings"));
        ui.hide().unwrap();
    }

    /// One set of screenshots per language, to check for clipped or overflowing text.
    /// Run alone: `cargo test -p sdm-ui language_snapshots -- --ignored`.
    /// Output: $SDM_SNAPSHOT_DIR (default target/ui-snapshots/lang).
    #[test]
    #[ignore]
    fn language_snapshots() {
        // As in the app for a Chinese UI: the simplified-Chinese fallback font (ADR-0002).
        if let Some(font) = cjk_fallback_font() {
            // SAFETY: set before the platform starts; this test runs alone.
            unsafe { std::env::set_var("SLINT_FONT_PATH", font) };
        }
        slint::platform::set_platform(Box::new(i_slint_backend_testing::TestingBackend::new(
            i_slint_backend_testing::TestingBackendOptions {
                threading: true,
                renderer_name: Some("software".into()),
                ..Default::default()
            },
        )))
        .unwrap();
        let out = std::env::var_os("SDM_SNAPSHOT_DIR")
            .map(std::path::PathBuf::from)
            .unwrap_or_else(|| std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../target/ui-snapshots/lang"));
        std::fs::create_dir_all(&out).unwrap();
        // SDM_SNAPSHOT_ONLY=status,empty renders only the shots whose names contain one of those.
        let only: Vec<String> = std::env::var("SDM_SNAPSHOT_ONLY").map(|v| v.split(',').map(str::to_string).collect()).unwrap_or_default();
        let save = |ui: &AppWindow, name: &str| {
            if !only.is_empty() && !only.iter().any(|o| name.contains(o.as_str())) {
                return;
            }
            let shot = ui.window().take_snapshot().unwrap();
            let f = std::fs::File::create(out.join(format!("{name}.png"))).unwrap();
            let mut enc = png::Encoder::new(std::io::BufWriter::new(f), shot.width(), shot.height());
            enc.set_color(png::ColorType::Rgba);
            enc.set_depth(png::BitDepth::Eight);
            enc.write_header().unwrap().write_image_data(shot.as_bytes()).unwrap();
        };
        let now = now_ms();
        let dl = |id: i64, name: &str, total: u64, done: u64, status: Status, category: &str| DownloadInfo {
            id,
            url: format!("https://files.example.com/{name}"),
            file_name: Some(name.into()),
            file_path: None,
            dest_dir: r"C:\Users\you\Downloads".into(),
            status,
            total: Some(total),
            downloaded: done,
            speed: if status == Status::Downloading { 6.5 * 1_048_576.0 } else { 0.0 },
            eta_secs: (status == Status::Downloading).then_some(372.0),
            connections: if status == Status::Downloading { 8 } else { 0 },
            resumable: true,
            error: (status == Status::Failed).then(|| "The server answered 404".into()),
            category: category.into(),
            created_at: now - 3 * 86_400_000,
            completed_at: (status == Status::Completed).then_some(now - 7_200_000),
            source: None,
            kind: "http".into(),
            queue: "main".into(),
            needs_link: false,
            page_url: None,
            needs_login: None,
            speed_limit: None,
        };
        let downloads = [
            dl(1, "ubuntu-26.04-desktop-amd64.iso", 6_120_000_000, 2_480_000_000, Status::Downloading, "Programs"),
            dl(2, "Lecture 07 - Distributed systems.mp4", 912_000_000, 912_000_000, Status::Completed, "Video"),
            dl(3, "dataset-2026-q3.tar.zst", 48_000_000_000, 12_000_000_000, Status::Paused, "Compressed"),
            dl(4, "annual-report.pdf", 4_200_000, 0, Status::Failed, "Documents"),
            dl(5, "podcast-episode-212.mp3", 61_000_000, 0, Status::Queued, "Music"),
        ];
        let rules = [Rule {
            name: "Disk images".into(),
            when: RuleMatch { name: Some("*.iso;*.img".into()), min_size: Some(100 * 1_048_576), ..Default::default() },
            then: RuleActions { folder: Some("ISOs/{host}".into()), start_paused: Some(true), ..Default::default() },
            ..Default::default()
        }];
        let codes: Vec<&str> = std::iter::once("en").chain(i18n::LANGUAGES.iter().map(|l| l.code)).collect();
        for code in codes {
            let ui = AppWindow::new().unwrap();
            select_slint_language(code);
            i18n::set_language(code);
            ui.invoke_set_scheme(2);
            ui.set_connected(true);
            ui.set_status_text(SharedString::new());
            let rows: Vec<DownloadRow> = downloads.iter().map(|d| to_row(d, d.id == 1)).collect();
            let model = Rc::new(VecModel::from(rows));
            ui.set_rows(model.clone().into());
            STATE.with(|s| *s.borrow_mut() = Some(State::new(model, &ViewState::default(), false, false)));
            // Header titles in this language, columns laid out.
            wire_columns(&ui);
            ui.set_counts(Counts { all: 5, downloading: 1, completed: 1, unfinished: 4, failed: 1, history: 37 });
            ui.set_category_counts(Rc::new(VecModel::from(vec![1, 1, 1, 1, 1, 0, 0, 1])).into());
            ui.set_selected_id(1);
            ui.set_selected_count(1);
            ui.set_selected_row(to_row(&downloads[0], true));
            apply_status_bar(&ui, &demo_status());
            ui.global::<App>().set_queues(Rc::new(VecModel::from(queue_views())).into());
            let views: Vec<RuleView> = rules.iter().map(|r| RuleView { name: rule_title(r).into(), enabled: r.enabled, summary: rule_summary(r).into() }).collect();
            ui.set_rules_list(Rc::new(VecModel::from(views)).into());
            ui.show().unwrap();
            ui.window().set_size(slint::PhysicalSize::new(1280, 820));
            save(&ui, &format!("{code}-main"));
            ui.set_settings(settings_to_ui(&Settings::default(), 0, false, code));
            let prefs = ui.global::<Prefs>();
            prefs.invoke_reset();
            ui.set_show_settings(true);
            for (i, name) in ["general", "downloads", "network", "torrents", "automation", "media", "remote"].iter().enumerate() {
                prefs.invoke_open_at(i as i32);
                save(&ui, &format!("{code}-settings-{name}"));
            }
            prefs.invoke_open_at(4);
            ui.set_rule_edit(rule_to_edit(0, &rules[0]));
            ui.set_rule_test_result(describe_outcome(&RuleOutcome {
                matched: vec!["Disk images".into()],
                folder: Some(r"C:\Users\you\Downloads\ISOs\releases.example.com".into()),
                start_paused: Some(true),
                ..Default::default()
            }).into());
            ui.set_show_rule_editor(true);
            save(&ui, &format!("{code}-rule-editor"));
            ui.set_show_rule_editor(false);
            ui.set_show_settings(false);
            // The pages.
            seed_grabber(&ui);
            ui.global::<App>().set_page("grabber".into());
            save(&ui, &format!("{code}-grabber"));
            ui.global::<App>().set_page("".into());
            ui.set_confirm_data(ConfirmData {
                id: 1,
                url: "https://releases.example.com/ubuntu-26.04-desktop-amd64.iso".into(),
                name: "ubuntu-26.04-desktop-amd64.iso".into(),
                size: human(6_120_000_000.0).into(),
                category: "Programs".into(),
                resumable: tr("Supported").into(),
                note: tr("The server supports resuming, so you can pause at any time.").into(),
                ..Default::default()
            });
            ui.set_confirm_folder(r"C:\Users\you\Downloads\Programs".into());
            ui.set_show_confirm(true);
            save(&ui, &format!("{code}-new-download"));
            ui.set_show_confirm(false);
            ui.hide().unwrap();
        }
        select_slint_language("en");
        i18n::set_language("en");
    }

    /// 10,000 rows: how long a rebuild, a progress tick and a frame take, on the software
    /// renderer (the CPU path). Prints the times; run alone:
    /// `cargo test -p sdm-ui --release -- --ignored --exact ui_tests::table_10k_rows --nocapture`.
    #[test]
    #[ignore]
    fn table_10k_rows() {
        use std::time::Instant;
        slint::platform::set_platform(Box::new(i_slint_backend_testing::TestingBackend::new(
            i_slint_backend_testing::TestingBackendOptions { threading: true, renderer_name: Some("software".into()), ..Default::default() },
        )))
        .unwrap();
        let ui = AppWindow::new().unwrap();
        let model = Rc::new(VecModel::<DownloadRow>::default());
        ui.set_rows(model.clone().into());
        STATE.with(|s| *s.borrow_mut() = Some(State::new(model, &ViewState::default(), false, false)));
        let now = now_ms();
        let list: Vec<DownloadInfo> = (0..10_000i64)
            .map(|id| DownloadInfo {
                id,
                url: format!("https://files.example.com/pub/file-{id}.bin"),
                file_name: Some(format!("file-{id:05}.bin")),
                file_path: None,
                dest_dir: r"C:\D".into(),
                status: [Status::Downloading, Status::Queued, Status::Paused, Status::Completed][(id % 4) as usize],
                total: Some(1_000_000_000),
                downloaded: (id as u64 * 7919) % 1_000_000_000,
                speed: if id % 4 == 0 { 3_000_000.0 } else { 0.0 },
                eta_secs: Some(300.0),
                connections: 8,
                resumable: true,
                error: None,
                category: "General".into(),
                created_at: now - id * 60_000,
                completed_at: None,
                source: None,
                kind: "http".into(),
                queue: "main".into(),
                needs_link: false,
                page_url: None,
                needs_login: None,
                speed_limit: None,
            })
            .collect();
        with_state(|st| st.all = list.iter().cloned().map(|d| (d.id, d)).collect());
        ui.set_connected(true);
        wire_columns(&ui);
        ui.show().unwrap();
        ui.window().set_size(slint::PhysicalSize::new(1280, 820));
        let t = Instant::now();
        rebuild(&ui);
        println!("rebuild 10k: {:?}", t.elapsed());
        let t = Instant::now();
        let _ = ui.window().take_snapshot().unwrap();
        println!("first frame: {:?}", t.elapsed());
        // A tick: 30 running downloads move on (as the service sends them every 500 ms).
        let tick: Vec<DownloadInfo> = list.iter().filter(|d| d.status == Status::Downloading).take(30).map(|d| DownloadInfo { downloaded: d.downloaded + 1_000_000, ..d.clone() }).collect();
        let t = Instant::now();
        apply_event(&ui, Event::Updated { downloads: tick });
        println!("tick of 30 rows: {:?}", t.elapsed());
        let t = Instant::now();
        let _ = ui.window().take_snapshot().unwrap();
        println!("frame after the tick: {:?}", t.elapsed());
        // Scroll a page at a time (keyboard), rendering each frame.
        let page = slint::platform::Key::PageDown;
        let t = Instant::now();
        for _ in 0..20 {
            ui.window().dispatch_event(slint::platform::WindowEvent::KeyPressed { text: page.into() });
            ui.window().dispatch_event(slint::platform::WindowEvent::KeyReleased { text: page.into() });
            let _ = ui.window().take_snapshot().unwrap();
        }
        println!("20 pages scrolled and drawn: {:?} ({:?} a frame)", t.elapsed(), t.elapsed() / 20);
        assert!(with_state(|st| st.index.get(&st.primary).copied()).unwrap_or(0) > 100, "Page Down moved the cursor");
    }

    fn queue_views() -> Vec<QueueView> {
        vec![
            QueueView { id: "main".into(), name: "Main".into(), count: 9, stopped: false },
            QueueView { id: "night".into(), name: "Night".into(), count: 3, stopped: true },
            QueueView { id: "isos".into(), name: "Big ISOs".into(), count: 2, stopped: false },
        ]
    }

    /// A populated window for screenshots: about 30 rows in every state (running, queued,
    /// paused, failed, waiting for the browser, needing a sign-in, out of disk space), an
    /// expanded 12-part set, a torrent, a stream, and CJK and RTL names. It goes through the
    /// real state and list code (`rebuild`, selection), with the first download selected.
    fn seed_demo(ui: &AppWindow) {
        const MB: u64 = 1_000_000;
        const GB: u64 = 1_000_000_000;
        let model = Rc::new(VecModel::<DownloadRow>::default());
        ui.set_rows(model.clone().into());
        STATE.with(|s| *s.borrow_mut() = Some(State::new(model, &ViewState::default(), false, false)));
        details::wire(ui, details::Prefs { dock: 0, width: 360, tabs: BTreeMap::new() });
        let now = now_ms();
        let downloads = r"C:\Users\you\Downloads";
        let dl = |id: i64, name: &str, total: Option<u64>, done: u64, status: Status, category: &str, minutes_ago: i64| {
            let running = status == Status::Downloading;
            let total_done = if status == Status::Completed { total.unwrap_or(done) } else { done };
            DownloadInfo {
                id,
                url: format!("https://files.example.com/pub/{}", name.replace(' ', "%20")),
                file_name: Some(name.into()),
                file_path: Some(format!(r"{downloads}\{category}\{name}")),
                dest_dir: format!(r"{downloads}\{category}"),
                status,
                total,
                downloaded: total_done,
                speed: 0.0,
                eta_secs: None,
                connections: if running { 8 } else { 0 },
                resumable: true,
                error: None,
                category: category.into(),
                created_at: now - minutes_ago * 60_000,
                completed_at: (status == Status::Completed).then_some(now - (minutes_ago - 5) * 60_000),
                source: None,
                kind: "http".into(),
                queue: "main".into(),
                needs_link: false,
                page_url: None,
                needs_login: None,
                speed_limit: None,
            }
        };
        let speed = |mut d: DownloadInfo, mb_s: f64, conns: u32| {
            d.speed = mb_s * 1_048_576.0;
            d.connections = conns;
            d.eta_secs = d.total.map(|t| (t - d.downloaded) as f64 / d.speed);
            d
        };
        let mut list = vec![
            speed(dl(1, "ubuntu-26.04-desktop-amd64.iso", Some(6_120 * MB), 3_860 * MB, Status::Downloading, "Programs", 2), 12.4, 16),
            speed(dl(3, "東京の夜景 4K.mp4", Some(912 * MB), 310 * MB, Status::Downloading, "Video", 6), 3.2, 8),
            {
                let mut d = speed(dl(4, "debian-13.2.0-amd64-DVD-1.iso", Some(3_900 * MB), 1_100 * MB, Status::Downloading, "Programs", 9), 2.6, 34);
                d.kind = "torrent".into();
                d.url = "magnet:?xt=urn:btih:4a1b9c2d&dn=debian-13.2.0-amd64-DVD-1.iso".into();
                d
            },
            {
                let mut d = speed(dl(5, "Lecture 07 – Distributed systems.mp4", None, 240 * MB, Status::Downloading, "Video", 12), 1.8, 1);
                d.kind = "hls".into();
                d.url = "https://media.university.test/cs/lecture07/master.m3u8".into();
                d
            },
            {
                let mut d = dl(6, "report-q3-2026.pdf", Some(2_410_000), 0, Status::Queued, "Documents", 15);
                d.queue = "night".into();
                d
            },
            dl(7, "podcast-episode-212.mp3", Some(61 * MB), 0, Status::Queued, "Music", 18),
            dl(19, "한국어-강의-03.mp4", Some(488 * MB), 0, Status::Queued, "Video", 20),
            dl(9, "setup-x64.exe", Some(118 * MB), 52 * MB, Status::Paused, "Programs", 25),
            dl(10, "dataset-2026-q3.tar.zst", Some(48 * GB), 12 * GB, Status::Paused, "Compressed", 40),
            {
                let mut d = dl(11, "backup-2026-11.vhdx", Some(120 * GB), 80 * GB, Status::Paused, "General", 55);
                d.error = Some("Not enough disk space on C: (needs 40 GB more)".into());
                d
            },
            {
                let mut d = dl(12, "conference-keynote.mp4", Some(1_400 * MB), 0, Status::Failed, "Video", 70);
                d.error = Some("The server answered 403 Forbidden".into());
                d
            },
            {
                let mut d = dl(13, "annual-report.pdf", Some(4_200_000), 1_100_000, Status::Failed, "Documents", 90);
                d.error = Some("Connection reset by the server (tried 5 times)".into());
                d
            },
            {
                let mut d = dl(14, "installer-pack.zip", Some(830 * MB), 0, Status::Paused, "Compressed", 100);
                d.needs_link = true;
                d.page_url = Some("https://files.host.test/f/8Jq2".into());
                d
            },
            {
                let mut d = dl(15, "private-build-1842.zip", None, 0, Status::Paused, "Compressed", 120);
                d.needs_login = Some("intranet.local".into());
                d.url = "https://intranet.local/builds/private-build-1842.zip".into();
                d
            },
            dl(18, "שיר-חדש.mp3", Some(7_400_000), 2_200_000, Status::Paused, "Music", 27),
            dl(16, "数据集-2026-第三季度.zip", Some(230 * MB), 0, Status::Completed, "Compressed", 30),
            dl(17, "تقرير-سنوي-2026.pdf", Some(5_200_000), 0, Status::Completed, "Documents", 32),
            dl(20, "windows-11-25h2.img", Some(7_100 * MB), 0, Status::Completed, "Programs", 1_500),
        ];
        // A 12-part set: five parts done, two running, five queued.
        for i in 1..=12u64 {
            let status = match i {
                1..=5 => Status::Completed,
                6 | 7 => Status::Downloading,
                _ => Status::Queued,
            };
            let mut d = dl(100 + i as i64, &format!("Movie.2026.2160p.part{i:02}.rar"), Some(1_200 * MB), if status == Status::Downloading { 400 * MB } else { 0 }, status, "Compressed", 200);
            if status == Status::Downloading {
                d = speed(d, 4.1, 8);
            }
            list.push(d);
        }
        let set_key = groups::set_of(&list[list.len() - 1]).expect("a multi-part name").0;
        with_state(|st| {
            st.settings.download_dir = downloads.into();
            st.all = list.into_iter().map(|d| (d.id, d)).collect();
            st.history_count = 1234;
            st.expanded.insert(set_key);
            st.selection = BTreeSet::from([1]);
            st.primary = 1;
            st.anchor = Some(1);
        });
        ui.set_connected(true);
        ui.set_status_text(SharedString::new());
        wire_columns(ui);
        // (Rebuilds the list: rows show queue names.)
        set_queues(
            ui,
            vec![
                Queue { id: "main".into(), name: "Main".into(), ..Default::default() },
                Queue { id: "night".into(), name: "Night".into(), stopped: true, ..Default::default() },
                Queue { id: "isos".into(), name: "Big ISOs".into(), ..Default::default() },
            ],
        );
        ui.global::<App>().set_speed_presets(Rc::new(VecModel::from(status::presets())).into());
        apply_status_bar(ui, &demo_status());
        refresh_selection(ui);
        let segs: Vec<Segment> = demo_connections().iter().map(|c| Segment { start: c.start, end: c.end, done: c.done, active: c.state == ConnState::Active }).collect();
        details::apply_segments(ui, &segs);
    }

    use sdm_proto::live::{ConnState, Connection, HeadersInfo, LogEntry, LogKind, SpeedHistory, TorrentPeer};

    /// The running ISO (id 1): 16 connections, three of them finished.
    fn demo_connections() -> Vec<Connection> {
        let total: u64 = 6_120_000_000;
        (0..16u64)
            .map(|i| {
                let (start, end) = (total * i / 16, total * (i + 1) / 16);
                let part = [100, 100, 100, 92, 85, 77, 70, 64, 60, 58, 55, 51, 47, 40, 35, 30][i as usize];
                let state = if part == 100 { ConnState::Done } else { ConnState::Active };
                let speed = if part == 100 { 0 } else { [0, 0, 0, 702, 811, 905, 640, 777, 830, 560, 912, 698, 845, 733, 790, 620][i as usize] * 1024 };
                Connection { index: i as u32 + 1, host: "files.example.com".into(), start, end, done: start + (end - start) * part / 100, speed, state }
            })
            .collect()
    }

    /// Five minutes of speed: a ramp, a dip, a steady run with some noise (bytes/s).
    fn demo_speed(base: f64, seed: u64) -> Vec<u64> {
        let mut x = seed;
        (0..300)
            .map(|i| {
                x = x.wrapping_mul(6_364_136_223_846_793_005).wrapping_add(1_442_695_040_888_963_407);
                let noise = ((x >> 33) % 1000) as f64 / 1000.0 - 0.5;
                let ramp = (i as f64 / 25.0).min(1.0);
                let dip = if (140..170).contains(&i) { 0.45 } else { 1.0 };
                ((base * ramp * dip * (1.0 + 0.18 * noise)).max(0.0) * 1_048_576.0) as u64
            })
            .collect()
    }

    fn demo_history(base: f64, seed: u64) -> SpeedHistory {
        SpeedHistory { interval_ms: 1000, end_ms: now_ms(), samples: demo_speed(base, seed) }
    }

    fn demo_headers() -> HeadersInfo {
        let h = |k: &str, v: &str| (k.to_string(), v.to_string());
        HeadersInfo {
            request: vec![
                h("GET", "/pub/ubuntu-26.04-desktop-amd64.iso HTTP/1.1"),
                h("Host", "files.example.com"),
                h("User-Agent", "Mozilla/5.0 (Windows NT 10.0; Win64; x64) SDM/0.4"),
                h("Accept", "*/*"),
                h("Range", "bytes=0-"),
                h("Referer", "https://example.com/download/desktop"),
            ],
            response: vec![
                h("HTTP/1.1", "206 Partial Content"),
                h("Content-Type", "application/x-iso9660-image"),
                h("Content-Length", "6120000000"),
                h("Content-Range", "bytes 0-6119999999/6120000000"),
                h("Accept-Ranges", "bytes"),
                h("Last-Modified", "Thu, 23 Apr 2026 17:02:11 GMT"),
                h("ETag", "\"16cc1a000-64f1e0a3b2f40\""),
                h("Server", "nginx"),
            ],
            final_url: Some("https://mirror.example.net/ubuntu/26.04/ubuntu-26.04-desktop-amd64.iso".into()),
        }
    }

    fn demo_log(failed: bool) -> Vec<LogEntry> {
        let now = now_ms();
        let e = |s: i64, kind, msg: &str, error| LogEntry { at: now - s * 1000, kind, message: msg.into(), error };
        if failed {
            vec![
                e(4_210, LogKind::Added, "Added from the browser: cdn.conference.test", false),
                e(4_208, LogKind::Started, "Started with 8 connections", false),
                e(4_207, LogKind::Connected, "1.37 GB, resumable, conference-keynote.mp4", false),
                e(3_610, LogKind::Failed, "The server answered 403 Forbidden", true),
                e(3_550, LogKind::Retried, "Trying again after: 403 Forbidden", false),
                e(3_549, LogKind::Failed, "The server answered 403 Forbidden", true),
                e(3_400, LogKind::Info, "The link may have expired: Change address… gives it a new one", false),
            ]
        } else {
            vec![
                e(118, LogKind::Added, "Added from the browser: files.example.com", false),
                e(117, LogKind::Started, "Started with 16 connections", false),
                e(116, LogKind::Connected, "5.70 GB, resumable, ubuntu-26.04-desktop-amd64.iso", false),
                e(95, LogKind::ServerLimit, "The server accepts only 16 connection(s)", false),
                e(61, LogKind::LinkRefreshed, "New address on mirror.example.net", false),
            ]
        }
    }

    /// The torrent (id 4) as `torrent.details` describes it.
    fn demo_torrent() -> Value {
        json!({
            "status": {
                "peers": 34, "seeds": 3, "ratio": 0.42,
                "files": [
                    { "path": "debian-13.2.0-amd64-DVD-1/debian-13.2.0-amd64-DVD-1.iso", "size": 3_900_000_000u64, "done": 1_100_000_000u64, "priority": "normal" },
                    { "path": "debian-13.2.0-amd64-DVD-1/SHA256SUMS", "size": 1_204, "done": 1_204, "priority": "high" },
                    { "path": "debian-13.2.0-amd64-DVD-1/SHA256SUMS.sign", "size": 833, "done": 833, "priority": "normal" },
                    { "path": "debian-13.2.0-amd64-DVD-1/README.html", "size": 18_400, "done": 0, "priority": "skip" },
                    { "path": "debian-13.2.0-amd64-DVD-1/firmware/firmware.tar.gz", "size": 412_000_000u64, "done": 0, "priority": "skip" }
                ],
                "trackers": [
                    { "url": "http://bttracker.debian.org:6969/announce", "tier": 0, "source": "torrent", "working": true, "updating": false, "fails": 0, "message": "", "seeds": 3, "peers": 212 },
                    { "url": "udp://tracker.opentrackr.org:1337/announce", "tier": 1, "source": "extra", "working": true, "updating": false, "fails": 0, "message": "", "seeds": 2, "peers": 87 },
                    { "url": "udp://open.demonii.com:1337/announce", "tier": 1, "source": "extra", "working": false, "updating": true, "fails": 0, "message": "", "seeds": null, "peers": null },
                    { "url": "udp://tracker.example.invalid:80/announce", "tier": 2, "source": "extra", "working": false, "updating": false, "fails": 4, "message": "host not found", "seeds": null, "peers": null }
                ]
            },
            "slow": [
                { "reason": "few_seeds", "seeds": 3 },
                { "reason": "not_reachable" },
                { "reason": "download_limited", "limit": 2_097_152 }
            ],
            "reachable": false
        })
    }

    fn demo_peers() -> Vec<TorrentPeer> {
        let p = |addr: &str, client: &str, utp, encrypted, incoming, seed, down_kb: u64, up_kb: u64, progress| TorrentPeer {
            addr: addr.into(),
            client: client.into(),
            utp,
            encrypted,
            incoming,
            seed,
            web_seed: false,
            download_rate: down_kb * 1024,
            upload_rate: up_kb * 1024,
            progress,
        };
        vec![
            p("185.21.216.140:51413", "Transmission 4.0.6", false, true, false, true, 812, 0, 1.0),
            p("94.130.18.7:6881", "qBittorrent 5.1.2", true, true, false, true, 655, 12, 1.0),
            p("[2a01:4f8:c17:8f1::2]:6881", "qBittorrent 5.0.4", true, false, false, false, 402, 38, 0.71),
            p("82.64.155.20:49160", "libtorrent 2.0.11", true, true, true, false, 238, 64, 0.43),
            p("151.80.42.103:51413", "Transmission 3.0", false, false, false, true, 190, 0, 1.0),
            p("73.158.12.9:6881", "Deluge 2.1.1", true, true, true, false, 96, 20, 0.28),
            p("5.189.140.66:40001", "BiglyBT 3.7", false, true, false, false, 41, 8, 0.12),
            p("203.0.113.24:51820", "µTorrent 3.6", true, false, false, false, 0, 4, 0.05),
        ]
    }

    /// Press Escape (closes a menu or flyout).
    fn escape(ui: &AppWindow) {
        ui.window().dispatch_event(slint::platform::WindowEvent::KeyPressed { text: slint::platform::Key::Escape.into() });
        ui.window().dispatch_event(slint::platform::WindowEvent::KeyReleased { text: slint::platform::Key::Escape.into() });
    }

    /// Select a row the way a click does.
    fn select(ui: &AppWindow, id: i64) {
        row_pressed(ui, id, false, false, false);
    }

    /// A status bar with the optional items: bound to a VPN, a daily quota, the web UI on.
    fn demo_status() -> sdm_proto::live::StatusBar {
        use sdm_proto::live::{AdapterState, QuotaState, RemoteState, StatusBar};
        StatusBar {
            active: 6,
            total: 30,
            speed: (28.2 * 1_048_576.0) as u64,
            quota: Some(QuotaState { day_used: 1_288_490_188, day_limit: 5 << 30, ..Default::default() }),
            adapter: Some(AdapterState { name: "ProtonVPN".into(), up: true, kill_switch: true, holding: false }),
            remote: Some(RemoteState { bind: "127.0.0.1".into(), port: 7878 }),
            free_space: Some(412 << 30),
            ..Default::default()
        }
    }

    /// The details pane (R4): tabs that apply to what's selected, the tab remembered per kind
    /// of download, collapsing, docking, and a list that never moves on selection.
    fn details_pane_follows_the_selection() {
        let ui = AppWindow::new().unwrap();
        seed_demo(&ui);
        ui.show().unwrap();
        ui.window().set_size(slint::LogicalSize::new(1280.0, 820.0));
        let pane = ui.global::<DetailsView>();
        let tabs = |ui: &AppWindow| ui.global::<DetailsView>().get_tabs().iter().map(|s| s.to_string()).collect::<Vec<_>>();
        // The table: the biggest element named after the view ("All downloads").
        let list = |ui: &AppWindow| {
            let e = ElementHandle::find_by_accessible_label(ui, "All downloads").max_by(|a, b| a.size().height.total_cmp(&b.size().height)).expect("the list");
            (e.absolute_position(), e.size())
        };
        // A running HTTP download.
        assert_eq!(pane.get_mode(), 1);
        assert_eq!(tabs(&ui), ["general", "segments", "speed", "headers", "log"]);
        let at_first = list(&ui);
        // A tab is clicked: it opens, and is remembered for HTTP downloads.
        ElementHandle::find_by_accessible_label(&ui, "Log").next().expect("the Log tab").invoke_accessible_default_action();
        assert_eq!(pane.get_tab(), "log");
        assert_eq!(details::target(&ui).map(|t| (t.id, t.tab)), Some((1, "log".to_string())));
        // A torrent: its own tabs, and General until a tab is chosen for torrents.
        select(&ui, 4);
        assert_eq!(tabs(&ui), ["general", "speed", "files", "peers", "trackers", "log"]);
        assert_eq!(pane.get_tab(), "general");
        pane.invoke_pick("peers".into());
        // Another HTTP download gets the HTTP tab back; the torrent its own.
        select(&ui, 3);
        assert_eq!(pane.get_tab(), "log");
        select(&ui, 4);
        assert_eq!(pane.get_tab(), "peers");
        // Answers update the models in place.
        details::apply_peers(&ui, &demo_peers());
        let peers = pane.get_peers();
        details::apply_peers(&ui, &demo_peers()[..3]);
        assert_eq!(pane.get_peers().row_count(), 3);
        assert_eq!(peers.row_count(), 3, "the same model, updated in place");
        // Unsaved file choices survive the next answer.
        details::apply_torrent(&ui, &demo_torrent());
        pane.invoke_toggle_file(0);
        details::apply_torrent(&ui, &demo_torrent());
        assert!(pane.get_files_changed());
        assert!(!pane.get_files().row_data(0).unwrap().wanted);
        // The row menu's "Torrent files" opens the Files tab.
        details::show_tab(&ui, "files");
        assert_eq!(pane.get_tab(), "files");
        // Clicking the open tab collapses the pane: nothing is polled then.
        pane.invoke_pick("files".into());
        assert!(!ui.get_show_details());
        assert_eq!(details::target(&ui), None);
        pane.invoke_pick("files".into());
        assert!(ui.get_show_details());
        // A set: its parts; several downloads: a summary and General only.
        let set = with_state(|st| st.groups.keys().copied().next()).unwrap();
        select(&ui, set);
        assert_eq!((pane.get_mode(), tabs(&ui)), (2, vec!["general".to_string(), "files".to_string()]));
        assert_eq!(pane.get_files().row_count(), 12);
        assert!(pane.get_summary().starts_with("5 of 12 done"), "{}", pane.get_summary());
        assert_eq!(details::target(&ui), None, "a set has nothing to poll");
        with_state(|st| st.selection = BTreeSet::from([1, 3, 9]));
        refresh_selection(&ui);
        assert_eq!((pane.get_mode(), tabs(&ui)), (3, vec!["general".to_string()]));
        assert!(pane.get_summary().starts_with("3 downloads selected"), "{}", pane.get_summary());
        // Nothing selected.
        with_state(|st| st.selection.clear());
        refresh_selection(&ui);
        assert_eq!(pane.get_mode(), 0);
        // None of it moved the list.
        assert_eq!(list(&ui), at_first);
        // Docking: right, hidden (Ctrl+I brings it back at the bottom), and it is saved.
        details::set_dock(&ui, 1);
        assert_eq!(details::prefs(&ui).dock, 1);
        assert!(has(&ui, "Details pane options"));
        details::set_dock(&ui, 2);
        assert!(!has(&ui, "Details pane options"), "hidden: no pane");
        select(&ui, 1);
        assert_eq!(details::target(&ui), None, "hidden: nothing is polled");
        details::toggle(&ui);
        assert_eq!((pane.get_dock(), ui.get_show_details()), (0, true));
        assert_eq!(details::prefs(&ui).tabs.get("torrent").map(String::as_str), Some("files"));
        ui.hide().unwrap();
    }

    /// The window shell and the table (R2/R3): contextual Resume/Pause, the keyboard, the
    /// sidebar rail, and columns that header and rows share.
    fn shell_and_table() {
        let ui = AppWindow::new().unwrap();
        let model = Rc::new(VecModel::<DownloadRow>::default());
        ui.set_rows(model.clone().into());
        STATE.with(|s| *s.borrow_mut() = Some(State::new(model, &ViewState::default(), false, false)));
        let dl = |id: i64, status: Status| DownloadInfo {
            id,
            url: format!("https://h/{id}.iso"),
            file_name: Some(format!("{id}.iso")),
            file_path: None,
            dest_dir: String::new(),
            status,
            total: Some(100),
            downloaded: 40,
            speed: 0.0,
            eta_secs: None,
            connections: 0,
            resumable: true,
            error: None,
            category: "Programs".into(),
            created_at: 10 - id,
            completed_at: None,
            source: None,
            kind: "http".into(),
            queue: "main".into(),
            needs_link: false,
            page_url: None,
            needs_login: None,
            speed_limit: None,
        };
        with_state(|st| st.all = [dl(1, Status::Downloading), dl(2, Status::Paused), dl(3, Status::Completed)].into_iter().map(|d| (d.id, d)).collect());
        ui.set_connected(true);
        wire_columns(&ui);
        let acts: Rc<RefCell<Vec<String>>> = Rc::default();
        let a = acts.clone();
        ui.global::<App>().on_act(move |id| a.borrow_mut().push(id.to_string()));
        ui.global::<App>().on_row_pressed({
            let weak = ui.as_weak();
            move |id, c, s, r| row_pressed(&weak.unwrap(), id as i64, c, s, r)
        });
        ui.show().unwrap();
        ui.window().set_size(slint::LogicalSize::new(1280.0, 820.0));
        rebuild(&ui);
        // Nothing selected: the commands act on everything.
        assert!(has(&ui, "Resume all") && has(&ui, "Pause all"));
        let key = |text: SharedString| {
            ui.window().dispatch_event(slint::platform::WindowEvent::KeyPressed { text: text.clone() });
            ui.window().dispatch_event(slint::platform::WindowEvent::KeyReleased { text });
        };
        // Down selects the first row; the commands now say what they do to it.
        key(slint::platform::Key::DownArrow.into());
        assert_eq!(ui.get_selected_id(), 1);
        assert!(ui.global::<App>().get_kb_nav(), "keyboard moves show the focus outline");
        assert!(has(&ui, "Resume") && has(&ui, "Pause") && !has(&ui, "Resume all"));
        assert!(!ui.global::<App>().get_can_resume(), "a running download has nothing to resume");
        key(slint::platform::Key::DownArrow.into());
        assert_eq!(ui.get_selected_id(), 2);
        assert!(ui.global::<App>().get_can_resume());
        key(slint::platform::Key::End.into());
        assert_eq!(ui.get_selected_id(), 3);
        // Ctrl+B and Ctrl+I go to Rust (which saves them in ui.json).
        ui.window().dispatch_event(slint::platform::WindowEvent::KeyPressed { text: slint::platform::Key::Control.into() });
        key("b".into());
        key("i".into());
        ui.window().dispatch_event(slint::platform::WindowEvent::KeyReleased { text: slint::platform::Key::Control.into() });
        assert_eq!(*acts.borrow(), ["toggle-sidebar", "toggle-details"]);
        // Columns: header and rows read one layout; a shown column gets a header cell.
        let app = ui.global::<App>();
        assert!(!has(&ui, "Sort by Downloaded"));
        app.invoke_column_toggle("downloaded".into());
        assert!(has(&ui, "Sort by Downloaded"));
        app.invoke_column_resize("size".into(), 120.0);
        let (cols, header) = (app.get_cols(), app.get_header());
        assert_eq!(cols.size_w, 120.0);
        for h in header.iter() {
            let (x, w) = match h.key.as_str() {
                "name" => (cols.name_x, cols.name_w),
                "size" => (cols.size_x, cols.size_w),
                "downloaded" => (cols.downloaded_x, cols.downloaded_w),
                "status" => (cols.status_x, cols.status_w),
                _ => continue,
            };
            assert_eq!((h.x, h.w), (x, w), "{}: header and cells share x and width", h.key);
        }
        let cell = ElementHandle::find_by_accessible_label(&ui, "Sort by Size").next().expect("Size header");
        assert_eq!(cell.size().width, 120.0);
        // A narrow table drops Added first.
        app.invoke_table_resized(700.0);
        assert_eq!(app.get_cols().added_w, 0.0);
        assert!(app.get_cols().speed_w > 0.0 && app.get_cols().status_w > 0.0);
        app.invoke_columns_reset();
        assert!(!has(&ui, "Sort by Downloaded"));
        // A real click on Add reaches it through the menu area laid over the button.
        let added = Rc::new(Cell::new(0));
        let a = added.clone();
        app.on_open_add(move || a.set(a.get() + 1));
        let add = ElementHandle::find_by_accessible_label(&ui, "Add").next().expect("Add");
        let (pos, size) = (add.absolute_position(), add.size());
        let at = slint::LogicalPosition::new(pos.x + size.width / 2.0, pos.y + size.height / 2.0);
        let button = slint::platform::PointerEventButton::Left;
        ui.window().dispatch_event(slint::platform::WindowEvent::PointerMoved { position: at });
        ui.window().dispatch_event(slint::platform::WindowEvent::PointerPressed { position: at, button });
        ui.window().dispatch_event(slint::platform::WindowEvent::PointerReleased { position: at, button });
        assert_eq!(added.get(), 1);
        ui.hide().unwrap();
    }

    /// The table header is one Tab stop: Left/Right choose a column (with the focus ring on
    /// it), Enter and Space sort by it as a click does, Down gives the keyboard back to the
    /// list. Dragging a column's edge still resizes it; a double-click there resets it.
    fn header_takes_the_keyboard() {
        let ui = AppWindow::new().unwrap();
        let model = Rc::new(VecModel::<DownloadRow>::default());
        ui.set_rows(model.clone().into());
        STATE.with(|s| *s.borrow_mut() = Some(State::new(model, &ViewState::default(), false, false)));
        ui.set_connected(true);
        wire_columns(&ui);
        let app = ui.global::<App>();
        let sorted: Rc<RefCell<Vec<String>>> = Rc::default();
        let s = sorted.clone();
        app.on_sort_by(move |k| s.borrow_mut().push(k.to_string()));
        ui.show().unwrap();
        ui.window().set_size(slint::LogicalSize::new(1280.0, 820.0));
        let key = |text: SharedString| {
            ui.window().dispatch_event(slint::platform::WindowEvent::KeyPressed { text: text.clone() });
            ui.window().dispatch_event(slint::platform::WindowEvent::KeyReleased { text });
        };
        // The ring is drawn only on the header's keyboard column while the header has focus.
        let ring = || ElementHandle::find_by_element_id(&ui, "HeaderCellView::kb-ring").next();
        assert!(ring().is_none());
        let mut tabs = 0;
        while ring().is_none() && tabs < 200 {
            key(slint::platform::Key::Tab.into());
            tabs += 1;
        }
        let header: Vec<HeaderCell> = app.get_header().iter().collect();
        assert!(header.len() >= 3, "{header:?}");
        let on = |i: usize| {
            let r = ring().expect("the header has the keyboard");
            assert_eq!(r.size().width, header[i].w, "the ring is on {}", header[i].key);
            r.absolute_position().x
        };
        let x0 = on(0);
        key(slint::platform::Key::RightArrow.into());
        assert!(on(1) > x0);
        key(slint::platform::Key::Return.into());
        key(" ".into());
        assert_eq!(*sorted.borrow(), [header[1].key.to_string(), header[1].key.to_string()]);
        key(slint::platform::Key::End.into());
        on(header.len() - 1);
        key(slint::platform::Key::RightArrow.into());
        on(header.len() - 1);
        key(slint::platform::Key::Home.into());
        key(slint::platform::Key::LeftArrow.into());
        assert_eq!(on(0), x0);
        key(slint::platform::Key::DownArrow.into());
        assert!(ring().is_none(), "Down gives the keyboard back to the list");

        // The mouse still sorts, resizes and resets.
        let size_w = app.get_cols().size_w;
        let cell = ElementHandle::find_by_accessible_label(&ui, "Sort by Size").find(|e| e.size().width == size_w).expect("Size header");
        let (pos, size) = (cell.absolute_position(), cell.size());
        let button = slint::platform::PointerEventButton::Left;
        let press = |at: slint::LogicalPosition| {
            ui.window().dispatch_event(slint::platform::WindowEvent::PointerMoved { position: at });
            ui.window().dispatch_event(slint::platform::WindowEvent::PointerPressed { position: at, button });
        };
        let release = |at| ui.window().dispatch_event(slint::platform::WindowEvent::PointerReleased { position: at, button });
        let middle = slint::LogicalPosition::new(pos.x + size.width / 2.0, pos.y + size.height / 2.0);
        press(middle);
        release(middle);
        assert_eq!(sorted.borrow().last().map(String::as_str), Some("size"));
        assert!(ring().is_none(), "a click doesn't take the keyboard from the list");
        let edge = slint::LogicalPosition::new(pos.x + size.width - 1.0, middle.y);
        let dragged = slint::LogicalPosition::new(edge.x + 40.0, edge.y);
        press(edge);
        ui.window().dispatch_event(slint::platform::WindowEvent::PointerMoved { position: dragged });
        release(dragged);
        assert_eq!(app.get_cols().size_w, size_w + 40.0, "dragging the edge resizes");
        let edge = slint::LogicalPosition::new(edge.x + 40.0, edge.y);
        for _ in 0..2 {
            press(edge);
            release(edge);
        }
        assert_eq!(app.get_cols().size_w, size_w, "a double-click on the edge resets the width");
        ui.hide().unwrap();
    }

    fn queues_in_sidebar_and_dialogs() {
        {
            let ui = AppWindow::new().unwrap();
            sample_rows(&ui);
            ui.global::<App>().set_queues(Rc::new(VecModel::from(queue_views())).into());
            let managed = Rc::new(Cell::new(0));
            let m = managed.clone();
            ui.global::<App>().on_manage_queues(move || m.set(m.get() + 1));
            ui.show().unwrap();
            ui.window().set_size(slint::LogicalSize::new(1280.0, 820.0));
            click(&ui, "Night (stopped), 3");
            assert_eq!(ui.get_filter_key(), "queue:night");
            click(&ui, "Manage queues");
            assert_eq!(managed.get(), 1);
            ui.hide().unwrap();
        }
        // Settings › Downloads: the table and its editor. Main can't be deleted, others can;
        // Save goes to Rust.
        let ui = AppWindow::new().unwrap();
        ui.set_queue_rows(
            Rc::new(VecModel::from(vec![
                QueueEdit { id: "main".into(), name: "Main".into(), running: true, ..Default::default() },
                QueueEdit { id: "night".into(), name: "Night".into(), max_active: "1".into(), ..Default::default() },
            ]))
            .into(),
        );
        let prefs = ui.global::<Prefs>();
        let log: Rc<RefCell<Vec<String>>> = Rc::default();
        let l = log.clone();
        prefs.on_queue_remove(move |i| l.borrow_mut().push(format!("remove {i}")));
        let l = log.clone();
        prefs.on_queue_save(move |i, e| l.borrow_mut().push(format!("save {i} {} {}", e.name, e.max_active)));
        let l = log.clone();
        ui.on_move_to_queue(move |i| l.borrow_mut().push(format!("move {i}")));
        prefs.invoke_open_at(1);
        ui.set_show_settings(true);
        ui.show().unwrap();
        ui.window().set_size(slint::LogicalSize::new(1280.0, 1100.0));
        click(&ui, "Queue Main");
        assert_eq!(prefs.get_queue_sel(), 0);
        assert!(!has(&ui, "Delete queue Main"));
        click(&ui, "Queue Night");
        assert_eq!(prefs.get_queue_edit().name, "Night", "the row opens in the editor");
        click(&ui, "Delete queue Night");
        click(&ui, "Save");
        // A new queue: the editor opens empty-handed at the end of the list.
        click(&ui, "Add queue");
        assert_eq!((prefs.get_queue_sel(), prefs.get_queue_edit().running), (2, true));
        ui.set_show_settings(false);
        ui.global::<App>().set_queue_names(Rc::new(VecModel::from(vec![SharedString::from("Main"), "Night".into()])).into());
        ui.global::<App>().set_show_move_queue(true);
        click(&ui, "Move");
        assert_eq!(*log.borrow(), ["remove 1", "save 1 Night 1", "move 0"]);
    }

    fn import_and_backup_tab() {
        let ui = AppWindow::new().unwrap();
        let hits = Rc::new(Cell::new(0));
        let h = hits.clone();
        let prefs = ui.global::<Prefs>();
        prefs.on_import_idm(move || h.set(h.get() + 1));
        prefs.invoke_open_at(6);
        ui.set_show_settings(true);
        ui.show().unwrap();
        ui.window().set_size(slint::LogicalSize::new(1280.0, 820.0));
        click(&ui, "From Internet Download Manager");
        assert_eq!(hits.get(), 1);
        ui.set_transfer_busy(true);
        click(&ui, "From Internet Download Manager");
        assert_eq!(hits.get(), 1, "disabled while busy");
    }

    fn sidebar_choices() {
        let ui = AppWindow::new().unwrap();
        ui.show().unwrap();
        ui.window().set_size(slint::LogicalSize::new(1280.0, 1000.0));
        let app = ui.global::<App>();
        let has = |label: &str| ElementHandle::find_by_accessible_label(&ui, label).next().is_some();
        assert!(has("Torrents") && has("Link Grabber"));
        let full = ui.get_min_height_probe();
        // Hiding items in Settings › General › Sidebar removes them and lowers the
        // window's smallest height; showing them again brings both back.
        app.invoke_nav_set("cat:Torrents".into(), false);
        app.invoke_nav_set("grabber".into(), false);
        assert!(!app.invoke_nav_shown("grabber".into()) && app.invoke_nav_shown("history".into()));
        assert!(!has("Link Grabber"));
        let smaller = ui.get_min_height_probe();
        assert!(smaller <= full - 60.0, "{full} → {smaller}");
        app.invoke_nav_set("grabber".into(), true);
        app.invoke_nav_set("cat:Torrents".into(), true);
        assert_eq!(app.get_nav_hidden(), ",");
        // (Looking them up also creates them: the test backend builds items lazily.)
        assert!(has("Torrents") && has("Link Grabber"), "shown again");
        let again = ui.get_min_height_probe();
        assert_eq!(again, full);
    }

    fn torrents_section() {
        let ui = AppWindow::new().unwrap();
        let prefs = ui.global::<Prefs>();
        let polls = Rc::new(Cell::new(0));
        let p = polls.clone();
        prefs.on_torrent_refresh_net(move || p.set(p.get() + 1));
        let fw = Rc::new(Cell::new(0));
        let f = fw.clone();
        prefs.on_torrent_allow_firewall(move || f.set(f.get() + 1));
        ui.set_settings(settings_to_ui(&Settings::default(), 0, false, ""));
        prefs.invoke_reset();
        prefs.invoke_open_at(3);
        ui.set_show_settings(true);
        ui.show().unwrap();
        ui.window().set_size(slint::LogicalSize::new(1280.0, 820.0));
        assert!(polls.get() >= 1, "the section asks for the port status when it opens");

        // The automatic port shows the one in use, and that isn't an unsaved change.
        let net = sdm_proto::live::TorrentNetwork { running: true, listen_port: Some(51413), reachability: "unknown".into(), firewall: "blocked".into(), ..Default::default() };
        apply_torrent_network(&ui, &net);
        assert_eq!(prefs.get_staged().t_port, 51413);
        assert!(!prefs.get_dirty());
        click(&ui, "Allow in Windows Firewall");
        assert_eq!(fw.get(), 1);

        // Turning on "fixed" keeps that port; changing it is an unsaved change.
        let mut d = prefs.get_staged();
        d.t_fixed_port = true;
        prefs.set_staged(d);
        assert!(prefs.get_dirty());
        assert_eq!(settings_from_ui(&Settings::default(), &prefs.get_staged()).torrent_port, 51413);
    }

    fn sites_tab_and_editor() {
        let ui = AppWindow::new().unwrap();
        let list = [
            SiteProfile { site: "example.com".into(), max_connections: Some(4), ..SiteProfile::default() },
            SiteProfile { site: "cdn.test".into(), per_server: Some(2), learned: true, ..SiteProfile::default() },
        ];
        let views: Vec<SiteView> = list
            .iter()
            .map(|p| SiteView { site: p.site.clone().into(), enabled: p.enabled, summary: profile_summary(p).into(), learned: p.learned })
            .collect();
        ui.set_sites_list(Rc::new(VecModel::from(views)).into());
        let prefs = ui.global::<Prefs>();
        let log: Rc<RefCell<Vec<String>>> = Rc::default();
        let l = log.clone();
        prefs.on_sites_edit(move |i| l.borrow_mut().push(format!("edit {i}")));
        let l = log.clone();
        prefs.on_sites_remove(move |i| l.borrow_mut().push(format!("remove {i}")));
        let l = log.clone();
        prefs.on_sites_add(move || l.borrow_mut().push("add".into()));
        let l = log.clone();
        prefs.on_sites_toggle(move |i, on| l.borrow_mut().push(format!("toggle {i} {on}")));
        let l = log.clone();
        prefs.on_site_save(move |e| l.borrow_mut().push(format!("save {} {}", e.index, e.site)));
        prefs.invoke_open_at(2);
        ui.set_show_settings(true);
        ui.show().unwrap();
        ui.window().set_size(slint::LogicalSize::new(1280.0, 820.0));
        click(&ui, "Site cdn.test");
        click(&ui, "Enable example.com");
        click(&ui, "Add site");
        assert_eq!(*log.borrow(), ["edit 1", "toggle 0 false", "add"]);
        log.borrow_mut().clear();
        // The editor beside the table.
        ui.set_site_edit(profile_to_edit(0, &list[0]));
        ui.set_show_site_editor(true);
        // Tall enough for the whole form (elements scrolled out of view can't be clicked).
        ui.window().set_size(slint::LogicalSize::new(1280.0, 2400.0));
        assert!(has(&ui, "Edit example.com"));
        click(&ui, "Save site");
        click(&ui, "Delete example.com");
        assert_eq!(*log.borrow(), ["save 0 example.com", "remove 0"]);
    }

    fn history_view_and_clear() {
        // The sidebar items announce their count.
        {
            let ui = AppWindow::new().unwrap();
            sample_rows(&ui);
            ui.set_counts(Counts { history: 3, ..Default::default() });
            ui.show().unwrap();
            ui.window().set_size(slint::LogicalSize::new(1280.0, 820.0));
            click(&ui, "History, 3");
            assert_eq!(ui.get_filter_key(), "history");
            ui.hide().unwrap();
        }
        let ui = AppWindow::new().unwrap();
        let cleared = Rc::new(Cell::new(false));
        ui.global::<Prefs>().on_clear_history({
            let cleared = cleared.clone();
            move || cleared.set(true)
        });
        ui.set_counts(Counts { history: 3, ..Default::default() });
        ui.global::<Prefs>().invoke_open_at(0);
        ui.set_show_settings(true);
        ui.show().unwrap();
        ui.window().set_size(slint::LogicalSize::new(1280.0, 820.0));
        click(&ui, "Clear history (3)");
        assert!(cleared.get());
    }

    fn click(ui: &AppWindow, label: &str) {
        let b: Vec<_> = ElementHandle::find_by_accessible_label(ui, label).collect();
        assert!(!b.is_empty(), "no element labelled {label:?}");
        b[0].invoke_accessible_default_action();
    }

    /// A download held for the Add dialog: Download starts it, Add paused doesn't.
    fn confirm_dialog_buttons_send_the_right_flag() {
        let ui = AppWindow::new().unwrap();
        let got: Rc<Cell<Option<(i32, bool)>>> = Rc::new(Cell::new(None));
        ui.global::<Adding>().on_confirm_download({
            let got = got.clone();
            move |id, _name, _folder, start| got.set(Some((id, start)))
        });
        ui.set_confirm_data(ConfirmData { id: 7, name: "a.zip".into(), ..Default::default() });
        ui.set_show_confirm(true);
        ui.show().unwrap();
        // Conditional elements are instantiated when the window lays itself out.
        ui.window().set_size(slint::PhysicalSize::new(1280, 800));
        click(&ui, "Download");
        assert_eq!(got.get(), Some((7, true)));
        got.set(None);
        click(&ui, "Add paused");
        assert_eq!(got.get(), Some((7, false)));
    }

    /// A link typed in the Add dialog: its answers go to Rust with the dialog's choices;
    /// several links go to the Link Grabber instead.
    fn add_dialog_one_link_or_many() {
        let ui = AppWindow::new().unwrap();
        let a = ui.global::<Adding>();
        let got: Rc<RefCell<Vec<String>>> = Rc::default();
        let g = got.clone();
        a.on_submit(move |start, dup| g.borrow_mut().push(format!("submit {start} {dup}")));
        let g = got.clone();
        a.on_open_existing(move || g.borrow_mut().push("open".into()));
        a.set_address("https://releases.example.com/ubuntu.iso".into());
        a.set_links(1);
        a.set_found_name("ubuntu.iso".into());
        ui.set_show_add(true);
        ui.show().unwrap();
        ui.window().set_size(slint::LogicalSize::new(1280.0, 820.0));
        assert!(has(&ui, "Name") && has(&ui, "More options"));
        click(&ui, "Add paused");
        // A file you have: one InfoBar with one action; Download means "again".
        a.set_dup_kind(1);
        a.set_dup_text("You downloaded this file 2 days ago (5.70 GB).".into());
        click(&ui, "Open existing");
        click(&ui, "Download");
        // Several links: no name or quality, the button says where they go.
        a.set_dup_kind(0);
        a.set_links(3);
        assert!(!has(&ui, "Name") && !has(&ui, "Add paused"));
        click(&ui, "Open in Link Grabber");
        assert_eq!(*got.borrow(), ["submit false ", "open", "submit true again", "submit true "]);
        ui.hide().unwrap();
    }

    /// A dialog takes the focus when it opens (Enter answers it, Esc closes it from inside a
    /// field) and gives the keyboard back to the window when it closes.
    fn dialogs_take_and_give_back_the_keyboard() {
        let ui = AppWindow::new().unwrap();
        let app = ui.global::<App>();
        let got: Rc<RefCell<Vec<String>>> = Rc::default();
        let g = got.clone();
        app.on_act(move |a| g.borrow_mut().push(a.to_string()));
        let g = got.clone();
        app.on_open_add(move || g.borrow_mut().push("open-add".into()));
        let g = got.clone();
        ui.on_refresh_url(move |id, url| g.borrow_mut().push(format!("refresh {id} {url}")));
        ui.set_selected_id(4);
        ui.set_selected_row(DownloadRow { id: 4, url: "https://old.example/f.iso".into(), ..Default::default() });
        ui.show().unwrap();
        ui.window().set_size(slint::LogicalSize::new(1280.0, 820.0));
        let key = |text: SharedString| {
            ui.window().dispatch_event(slint::platform::WindowEvent::KeyPressed { text: text.clone() });
            ui.window().dispatch_event(slint::platform::WindowEvent::KeyReleased { text });
        };
        let ctrl_n = || {
            ui.window().dispatch_event(slint::platform::WindowEvent::KeyPressed { text: slint::platform::Key::Control.into() });
            key("n".into());
            ui.window().dispatch_event(slint::platform::WindowEvent::KeyReleased { text: slint::platform::Key::Control.into() });
        };

        // Change address: the field has the focus; Enter continues with what it holds.
        app.set_show_refresh(true);
        assert!(has(&ui, "New address"));
        key(slint::platform::Key::Return.into());
        assert!(!app.get_show_refresh(), "Enter in the address answers the dialog");
        assert_eq!(got.borrow().last().map(String::as_str), Some("refresh 4 https://old.example/f.iso"));
        // The window has the keyboard again: its shortcuts work.
        ctrl_n();
        assert_eq!(got.borrow().last().map(String::as_str), Some("open-add"));

        // Esc from inside the field closes it; the keyboard comes back too.
        app.set_show_refresh(true);
        key("x".into());
        let values: Vec<_> = ElementHandle::find_by_accessible_label(&ui, "New address").filter_map(|e| e.accessible_value()).collect();
        assert_eq!(values, ["x"], "typing goes to the field (its text was selected)");
        key(slint::platform::Key::Escape.into());
        assert!(!app.get_show_refresh(), "Esc inside the dialog closes it");
        got.borrow_mut().clear();
        ctrl_n();
        assert_eq!(*got.borrow(), ["open-add"]);

        // The Add dialog: the address box has the focus, Esc in it closes the dialog.
        app.set_show_add(true);
        key("h".into());
        assert_eq!(ui.global::<Adding>().get_address(), "h", "the address box has the focus");
        key(slint::platform::Key::Escape.into());
        assert_eq!(got.borrow().last().map(String::as_str), Some("close-add"));
        app.set_show_add(false);

        // A held download caught from the browser: the check box has its own row, so all
        // four buttons fit in the 560 px card (Cancel isn't pushed out).
        ui.set_confirm_data(ConfirmData { id: 9, name: "a.zip".into(), captured: true, dup_kind: 1, dup_text: "You have it.".into(), ..Default::default() });
        ui.set_show_confirm(true);
        let cancel = ElementHandle::find_by_accessible_label(&ui, "Cancel").next().expect("Cancel");
        let right = cancel.absolute_position().x + cancel.size().width;
        assert!(right <= (1280.0 + 560.0) / 2.0, "Cancel ends at {right}, past the card");
        ui.set_show_confirm(false);
        ui.hide().unwrap();
    }

    fn has(ui: &AppWindow, label: &str) -> bool {
        ElementHandle::find_by_accessible_label(ui, label).next().is_some()
    }

    fn sample_rows(ui: &AppWindow) {
        let row = DownloadRow {
            id: 1,
            name: "a.zip".into(),
            kind: 1,
            progress: 0.4,
            percent: "40%".into(),
            status: "Downloading".into(),
            category: "Compressed".into(),
            ..Default::default()
        };
        let rows = vec![row.clone(), DownloadRow { id: 2, kind: 3, name: "b.mp4".into(), status: "Completed".into(), percent: "100%".into(), ..row }];
        ui.set_rows(Rc::new(VecModel::from(rows)).into());
        ui.set_connected(true);
    }

    /// Label of sample_rows' first row.
    const ROW_A: &str = "a.zip, Downloading, 40%";

    /// The one look: 40 px rows, and the window doesn't grow from its content.
    fn rows_are_40px() {
        let ui = AppWindow::new().unwrap();
        sample_rows(&ui);
        ui.show().unwrap();
        ui.window().set_size(slint::LogicalSize::new(1280.0, 820.0));
        assert!(has(&ui, "All downloads"));
        assert!(has(&ui, "Add"));
        let row: Vec<_> = ElementHandle::find_by_accessible_label(&ui, ROW_A).collect();
        assert_eq!(row.len(), 1, "one row labelled {ROW_A:?}");
        assert_eq!(row[0].size().height, 40.0, "row height");
        let h = ui.window().size().height;
        assert!(h < 2000, "the window grew to {h}px");
        ui.hide().unwrap();
    }

    /// Right-click selects the row and opens the one row menu; its items are fixed while it's
    /// open, so a progress update can't rebuild them under the mouse.
    fn row_menu_survives_progress_updates() {
        let ui = AppWindow::new().unwrap();
        sample_rows(&ui);
        let pressed: Rc<RefCell<Vec<(i32, bool)>>> = Rc::default();
        let p = pressed.clone();
        ui.global::<App>().on_row_pressed(move |id, _c, _s, right| p.borrow_mut().push((id, right)));
        let acts: Rc<RefCell<Vec<String>>> = Rc::default();
        let a = acts.clone();
        ui.global::<App>().on_act(move |id| a.borrow_mut().push(id.to_string()));
        ui.show().unwrap();
        ui.window().set_size(slint::LogicalSize::new(1280.0, 820.0));
        let row = ElementHandle::find_by_accessible_label(&ui, ROW_A).next().expect("row a.zip");
        let (pos, size) = (row.absolute_position(), row.size());
        let at = slint::LogicalPosition::new(pos.x + size.width / 3.0, pos.y + size.height / 2.0);
        let count = |ui: &AppWindow, label: &str| ElementHandle::find_by_accessible_label(ui, label).count();
        let before = (count(&ui, "Pause"), count(&ui, "Resume"), count(&ui, "Open"));
        let button = slint::platform::PointerEventButton::Right;
        ui.window().dispatch_event(slint::platform::WindowEvent::PointerMoved { position: at });
        ui.window().dispatch_event(slint::platform::WindowEvent::PointerPressed { position: at, button });
        ui.window().dispatch_event(slint::platform::WindowEvent::PointerReleased { position: at, button });
        assert_eq!(*pressed.borrow(), [(1, true)]);
        // Only the menu says "Copy address" (nothing is selected, so no details pane).
        let item = ElementHandle::find_by_accessible_label(&ui, "Copy address").next().expect("the row menu is open");
        // A downloading row: Pause is offered, Resume and Open aren't (the command bar has them too).
        assert_eq!(count(&ui, "Pause"), before.0 + 1);
        assert_eq!((count(&ui, "Resume"), count(&ui, "Open")), (before.1, before.2));
        // A progress tick (it even finishes pausing) while the menu is open...
        let rows = ui.get_rows();
        let mut r = rows.row_data(0).unwrap();
        r.progress = 0.5;
        r.kind = 2;
        rows.set_row_data(0, r);
        // ...and the item under the mouse still works. (Positions in a popup are relative to
        // it; the menu opens where the row was clicked.)
        let (pos, size) = (item.absolute_position(), item.size());
        let at = slint::LogicalPosition::new(at.x + pos.x + size.width / 2.0, at.y + pos.y + size.height / 2.0);
        let button = slint::platform::PointerEventButton::Left;
        ui.window().dispatch_event(slint::platform::WindowEvent::PointerMoved { position: at });
        ui.window().dispatch_event(slint::platform::WindowEvent::PointerPressed { position: at, button });
        ui.window().dispatch_event(slint::platform::WindowEvent::PointerReleased { position: at, button });
        assert_eq!(*acts.borrow(), ["copy-url"]);
        ui.hide().unwrap();
    }

    fn navigation_goes_through_the_app_global() {
        let ui = AppWindow::new().unwrap();
        sample_rows(&ui);
        let hits = Rc::new(Cell::new(0));
        ui.global::<App>().on_filter_changed({
            let hits = hits.clone();
            move || hits.set(hits.get() + 1)
        });
        ui.show().unwrap();
        ui.window().set_size(slint::LogicalSize::new(1280.0, 820.0));
        click(&ui, "Completed");
        assert_eq!(ui.get_filter_key(), "completed");
        assert_eq!(hits.get(), 1);
        // Ctrl+F goes to the search box: typing then searches.
        let key = |text: SharedString, down: bool| {
            ui.window().dispatch_event(if down {
                slint::platform::WindowEvent::KeyPressed { text }
            } else {
                slint::platform::WindowEvent::KeyReleased { text }
            })
        };
        key(slint::platform::Key::Control.into(), true);
        key("f".into(), true);
        key("f".into(), false);
        key(slint::platform::Key::Control.into(), false);
        key("i".into(), true);
        key("i".into(), false);
        key("s".into(), true);
        key("s".into(), false);
        key("o".into(), true);
        key("o".into(), false);
        assert_eq!(ui.get_search(), "iso");
        assert_eq!(hits.get(), 4, "each key filters");
    }

    fn duplicate_dialog_offers_the_right_choices() {
        let ui = AppWindow::new().unwrap();
        let got = Rc::new(RefCell::new(String::new()));
        let adding = ui.global::<Adding>();
        adding.on_confirm_duplicate({
            let got = got.clone();
            move |id, _n, _f, action| *got.borrow_mut() = format!("{id}:{action}")
        });
        adding.on_confirm_download({
            let got = got.clone();
            move |id, _n, _f, start| *got.borrow_mut() = format!("{id}:download {start}")
        });
        ui.set_confirm_data(ConfirmData { id: 4, name: "a.zip".into(), dup_kind: 1, dup_text: "You downloaded this file today.".into(), ..Default::default() });
        ui.set_show_confirm(true);
        ui.show().unwrap();
        ui.window().set_size(slint::LogicalSize::new(1280.0, 820.0));
        assert!(has(&ui, "You downloaded this file today."), "one InfoBar says so");
        click(&ui, "Open existing");
        assert_eq!(*got.borrow(), "4:open-existing");
        // "Replace" is behind "…".
        let more = ElementHandle::find_by_accessible_label(&ui, "More choices").next().expect("the … button");
        let (pos, size) = (more.absolute_position(), more.size());
        let at = slint::LogicalPosition::new(pos.x + size.width / 2.0, pos.y + size.height / 2.0);
        let button = slint::platform::PointerEventButton::Left;
        ui.window().dispatch_event(slint::platform::WindowEvent::PointerMoved { position: at });
        ui.window().dispatch_event(slint::platform::WindowEvent::PointerPressed { position: at, button });
        ui.window().dispatch_event(slint::platform::WindowEvent::PointerReleased { position: at, button });
        let item = ElementHandle::find_by_accessible_label(&ui, "Replace the file I have").next().expect("the menu is open");
        let (ipos, isize) = (item.absolute_position(), item.size());
        let at = slint::LogicalPosition::new(at.x + ipos.x + isize.width / 2.0, at.y + size.height / 2.0 + 4.0 + ipos.y + isize.height / 2.0);
        ui.window().dispatch_event(slint::platform::WindowEvent::PointerMoved { position: at });
        ui.window().dispatch_event(slint::platform::WindowEvent::PointerPressed { position: at, button });
        ui.window().dispatch_event(slint::platform::WindowEvent::PointerReleased { position: at, button });
        assert_eq!(*got.borrow(), "4:replace");
        // "Download again" is the normal button: the new file gets a numbered name.
        click(&ui, "Download");
        assert_eq!(*got.borrow(), "4:download true");
        ui.set_confirm_data(ConfirmData { id: 5, dup_kind: 2, ..Default::default() });
        click(&ui, "Resume existing");
        assert_eq!(*got.borrow(), "5:resume-existing");
        ui.hide().unwrap();
    }

    fn rules_tab_and_editor() {
        let ui = AppWindow::new().unwrap();
        let rows = vec![
            RuleView { name: "Disk images".into(), enabled: true, summary: "Name *.iso → ISOs".into() },
            RuleView { name: "Work".into(), enabled: false, summary: "Site *.corp.test → Work".into() },
        ];
        ui.set_rules_list(Rc::new(VecModel::from(rows)).into());
        let prefs = ui.global::<Prefs>();
        let log = Rc::new(RefCell::new(Vec::<String>::new()));
        let l = log.clone();
        prefs.on_rules_edit(move |i| l.borrow_mut().push(format!("edit {i}")));
        let l = log.clone();
        prefs.on_rules_remove(move |i| l.borrow_mut().push(format!("remove {i}")));
        let l = log.clone();
        prefs.on_rules_add(move || l.borrow_mut().push("add".into()));
        let l = log.clone();
        prefs.on_rules_toggle(move |i, on| l.borrow_mut().push(format!("toggle {i} {on}")));
        let l = log.clone();
        prefs.on_rules_move(move |a, b| l.borrow_mut().push(format!("move {a} {b}")));
        let l = log.clone();
        prefs.on_rule_save(move |e| l.borrow_mut().push(format!("save {} {}", e.index, e.folder)));
        prefs.invoke_open_at(4);
        ui.set_show_settings(true);
        ui.show().unwrap();
        ui.window().set_size(slint::LogicalSize::new(1280.0, 820.0));
        // The table: a row opens its rule; the check box turns it on or off.
        click(&ui, "Rule Work");
        click(&ui, "Enable Work");
        click(&ui, "Add rule");
        assert_eq!(*log.borrow(), ["edit 1", "toggle 1 true", "add"]);
        // The editor beside it: Save hands back the edited rule; move and delete from there.
        log.borrow_mut().clear();
        ui.set_rule_edit(RuleEdit { index: 1, name: "Work".into(), folder: "Work/{host}".into(), ..Default::default() });
        ui.set_show_rule_editor(true);
        // Tall enough for the whole form (elements scrolled out of view can't be clicked).
        ui.window().set_size(slint::LogicalSize::new(1280.0, 2400.0));
        assert!(has(&ui, "Edit rule"));
        click(&ui, "Save rule");
        click(&ui, "Move up");
        click(&ui, "Delete Work");
        assert_eq!(*log.borrow(), ["save 1 Work/{host}", "move 1 0", "remove 1"]);
        ui.set_show_rule_editor(false);
        ui.set_show_settings(false);
        ui.hide().unwrap();
    }

    /// Settings is a page: changes are staged, the bar offers Discard and Save, the search
    /// finds settings in every section, Esc goes back.
    fn settings_page_stages_changes() {
        let ui = AppWindow::new().unwrap();
        let prefs = ui.global::<Prefs>();
        let saved: Rc<RefCell<Vec<SettingsData>>> = Rc::default();
        let s = saved.clone();
        prefs.on_save(move |d| s.borrow_mut().push(d));
        ui.set_settings(settings_to_ui(&Settings::default(), 0, false, ""));
        prefs.invoke_open_at(1);
        ui.set_show_settings(true);
        ui.show().unwrap();
        ui.window().set_size(slint::LogicalSize::new(1280.0, 820.0));
        assert!(!prefs.get_dirty() && !has(&ui, "Unsaved changes"));
        let mut staged = prefs.get_staged();
        staged.max_active += 1;
        prefs.set_staged(staged);
        assert!(prefs.get_dirty() && has(&ui, "Unsaved changes"));
        click(&ui, "Discard");
        assert!(!prefs.get_dirty());
        let mut staged = prefs.get_staged();
        staged.notify = !staged.notify;
        prefs.set_staged(staged.clone());
        click(&ui, "Save");
        assert_eq!(saved.borrow().len(), 1);
        assert_eq!(saved.borrow()[0].notify, staged.notify);
        // The service answers with what it saved: nothing left to save.
        ui.set_settings(saved.borrow()[0].clone());
        assert!(!prefs.get_dirty());
        // A search shows matching settings from any section.
        prefs.set_query("kill".into());
        assert!(has(&ui, "Kill switch"), "Network's kill switch, found from Downloads");
        assert!(!has(&ui, "Simultaneous downloads"));
        // Esc: the search first, then back to the list.
        let esc = || {
            ui.window().dispatch_event(slint::platform::WindowEvent::KeyPressed { text: slint::platform::Key::Escape.into() });
            ui.window().dispatch_event(slint::platform::WindowEvent::KeyReleased { text: slint::platform::Key::Escape.into() });
        };
        esc();
        assert_eq!(prefs.get_query(), "");
        esc();
        assert!(!ui.get_show_settings());
        ui.hide().unwrap();
    }

    /// The Link Grabber page: lists from the service, checks, adds, and what stays.
    fn grabber_page_collects_checks_and_adds() {
        let ui = AppWindow::new().unwrap();
        let model = Rc::new(VecModel::<DownloadRow>::default());
        ui.set_rows(model.clone().into());
        STATE.with(|s| *s.borrow_mut() = Some(State::new(model, &ViewState::default(), false, false)));
        let (tx, mut rx) = mpsc::unbounded_channel::<Cmd>();
        with_state(|st| {
            st.tx = Some(tx);
            st.settings.capture_extensions = vec!["rar".into(), "zip".into()];
        });
        wire_grabber(&ui);
        ui.show().unwrap();
        ui.window().set_size(slint::LogicalSize::new(1280.0, 820.0));
        let link = |u: &str| sdm_proto::grab::GrabLink { url: u.into(), kind: "link".into(), ..Default::default() };
        let links: Vec<_> = (1..=3).map(|i| link(&format!("https://files.host.test/Movie.part{i}.rar"))).chain([link("https://dead.example/old.zip")]).collect();
        // A paste of several links lands on the page.
        apply_event(&ui, Event::Grab { grab: sdm_proto::grab::Grab { id: 7, source: "ui".into(), links, ..Default::default() } });
        assert_eq!(ui.global::<App>().get_page(), "grabber");
        assert_eq!(ui.global::<App>().get_grab_count(), 4);
        let page = ui.global::<Grabber>();
        assert_eq!(page.get_rows().row_count(), 2, "the set, and old.zip");
        apply_event(&ui, Event::GrabInfo { id: 7, infos: vec![sdm_proto::grab::GrabInfo { index: 3, state: "offline".into(), ..Default::default() }] });
        let rows = page.get_rows();
        assert_eq!(rows.row_data(1).unwrap().status, "Offline");
        assert!(page.get_has_offline() && page.get_selected() == 3);
        // The model is updated in place by the checks.
        apply_event(&ui, Event::GrabInfo { id: 7, infos: vec![sdm_proto::grab::GrabInfo { index: 0, state: "file".into(), size: Some(1 << 30), ..Default::default() }] });
        assert_eq!(rows.row_count(), 2);
        // Open the set, untick one part, download: the rest stays on the page.
        page.invoke_expand(0, rows.row_data(0).unwrap().key);
        assert_eq!(rows.row_count(), 5);
        page.invoke_toggle(0, 1);
        while rx.try_recv().is_ok() {}
        page.invoke_add(true);
        let sent: Vec<String> = std::iter::from_fn(|| rx.try_recv().ok())
            .map(|c| match c {
                Cmd::GrabAdd(a) => format!("add {} {:?} {}", a.id, a.indices, a.start),
                Cmd::GrabOpen(g) => format!("open {}", g.links.len()),
                _ => "other".into(),
            })
            .collect();
        assert_eq!(sent, ["add 7 [0, 2] true", "open 2"]);
        // The rest comes back as its own list, without bringing the page up again.
        ui.global::<App>().set_page("".into());
        apply_event(&ui, Event::Grab { grab: sdm_proto::grab::Grab { id: 8, source: "ui".into(), links: vec![link("https://files.host.test/Movie.part2.rar"), link("https://dead.example/old.zip")], ..Default::default() } });
        assert_eq!((ui.global::<App>().get_page().as_str(), ui.global::<App>().get_grab_count()), ("", 2));
        // Remove offline: the list loses the dead link; Clear closes what's left.
        apply_event(&ui, Event::GrabInfo { id: 8, infos: vec![sdm_proto::grab::GrabInfo { index: 1, state: "offline".into(), ..Default::default() }] });
        page.invoke_remove_offline();
        assert_eq!(ui.global::<App>().get_grab_count(), 1);
        page.invoke_clear();
        assert!(matches!(std::iter::from_fn(|| rx.try_recv().ok()).last(), Some(Cmd::GrabClose(8))));
        assert_eq!((page.get_total(), page.get_rows().row_count()), (0, 0));
        ui.hide().unwrap();
    }

    fn window_controls_reach_the_app_global() {
        {
            let ui = AppWindow::new().unwrap();
            let log = Rc::new(RefCell::new(Vec::<&str>::new()));
            let app = ui.global::<App>();
            app.on_minimize_window({
                let log = log.clone();
                move || log.borrow_mut().push("min")
            });
            app.on_toggle_maximize({
                let log = log.clone();
                move || log.borrow_mut().push("max")
            });
            app.on_close_window({
                let log = log.clone();
                move || log.borrow_mut().push("close")
            });
            ui.show().unwrap();
            ui.window().set_size(slint::LogicalSize::new(1280.0, 820.0));
            click(&ui, "Minimize");
            click(&ui, "Maximize");
            click(&ui, "Close");
            assert_eq!(*log.borrow(), ["min", "max", "close"]);
            // While a dialog is open the controls are still reachable.
            log.borrow_mut().clear();
            ui.set_show_add(true);
            for e in ElementHandle::find_by_accessible_label(&ui, "Close") {
                e.invoke_accessible_default_action();
            }
            assert!(log.borrow().contains(&"close"), "no close over dialog");
            ui.hide().unwrap();
        }
    }
}
