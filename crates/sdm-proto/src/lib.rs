//! Wire types shared by the SDM service, UI, CLI and browser host.
//!
//! Transport: JSON-RPC 2.0, one JSON object per line, over the per-user named pipe
//! [`pipe_name`]. The service pushes `event` notifications to clients that called
//! `subscribe`.

use serde::{Deserialize, Serialize};

pub mod grab;
pub mod live;
pub mod proxy;
pub mod query;
pub mod sources;
pub mod volumes;

/// Whether SDM can download this link: http, https, ftp or ftps.
pub fn is_download_url(s: &str) -> bool {
    let l = s.trim_start().get(..8).unwrap_or(s.trim_start()).to_ascii_lowercase();
    ["http://", "https://", "ftp://", "ftps://"].iter().any(|p| l.starts_with(p))
}

pub const PROTOCOL_VERSION: u32 = 1;

pub type DownloadId = i64;

/// Per-user pipe name, e.g. `\\.\pipe\sdm.v1.alice`.
pub fn pipe_name() -> String {
    let user = std::env::var("USERNAME")
        .or_else(|_| std::env::var("USER"))
        .unwrap_or_else(|_| "default".into());
    let user: String = user
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() { c } else { '_' })
        .collect();
    format!(r"\\.\pipe\sdm.v{PROTOCOL_VERSION}.{user}")
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Status {
    Queued,
    Downloading,
    Paused,
    Completed,
    Failed,
}

impl Status {
    pub fn as_str(self) -> &'static str {
        match self {
            Status::Queued => "queued",
            Status::Downloading => "downloading",
            Status::Paused => "paused",
            Status::Completed => "completed",
            Status::Failed => "failed",
        }
    }

    pub fn parse(s: &str) -> Status {
        match s {
            "queued" => Status::Queued,
            "downloading" => Status::Downloading,
            "completed" => Status::Completed,
            "failed" => Status::Failed,
            _ => Status::Paused,
        }
    }

    pub fn is_active(self) -> bool {
        matches!(self, Status::Queued | Status::Downloading)
    }
}

/// What to call a download in the UI, notifications and logs: its file name, else a
/// name taken from its link (a magnet's `dn`, else the last part of the address, else the
/// host), never the raw link itself, which can be hundreds of characters long. At most
/// 160 characters.
pub fn display_name(file_name: Option<&str>, url: &str) -> String {
    fn decode(s: &str, plus_is_space: bool) -> String {
        let b = s.as_bytes();
        let mut out = Vec::with_capacity(b.len());
        let mut i = 0;
        while i < b.len() {
            let hex = |c: u8| (c as char).to_digit(16);
            match b[i] {
                b'%' if i + 2 < b.len() => match (hex(b[i + 1]), hex(b[i + 2])) {
                    (Some(h), Some(l)) => {
                        out.push((h * 16 + l) as u8);
                        i += 3;
                        continue;
                    }
                    _ => out.push(b'%'),
                },
                b'+' if plus_is_space => out.push(b' '),
                c => out.push(c),
            }
            i += 1;
        }
        String::from_utf8_lossy(&out).into_owned()
    }
    fn cap(s: String) -> String {
        const MAX: usize = 160;
        let s = s.trim().to_string();
        if s.chars().count() <= MAX {
            return s;
        }
        let mut t: String = s.chars().take(MAX - 1).collect();
        t.push('…');
        t
    }
    if let Some(n) = file_name.map(str::trim).filter(|n| !n.is_empty()) {
        return cap(n.to_string());
    }
    let u = url.trim();
    if let Some(q) = u.get(..8).filter(|p| p.eq_ignore_ascii_case("magnet:?")).map(|_| &u[8..]) {
        let param = |key: &str| q.split('&').find_map(|kv| kv.split_once('=').filter(|(k, _)| k.eq_ignore_ascii_case(key)).map(|(_, v)| v));
        if let Some(dn) = param("dn").map(|v| decode(v, true)).filter(|d| !d.trim().is_empty()) {
            return cap(dn);
        }
        let hash = param("xt").and_then(|x| x.rsplit(':').next()).unwrap_or("");
        return cap(format!("Magnet link {}", hash.get(..12).unwrap_or(hash)));
    }
    let rest = u.split_once("://").map_or(u, |(_, r)| r);
    let rest = rest.split(['?', '#']).next().unwrap_or("");
    let (host, path) = rest.split_once('/').unwrap_or((rest, ""));
    let last = path.split('/').filter(|s| !s.is_empty()).next_back().map(|s| decode(s, false)).filter(|s| !s.trim().is_empty());
    let host = host.rsplit('@').next().unwrap_or(host);
    cap(last.unwrap_or_else(|| if host.is_empty() { u.to_string() } else { host.to_string() }))
}

impl DownloadInfo {
    /// See [`display_name`].
    pub fn display_name(&self) -> String {
        display_name(self.file_name.as_deref(), &self.url)
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct DownloadInfo {
    pub id: DownloadId,
    pub url: String,
    pub file_name: Option<String>,
    pub file_path: Option<String>,
    pub dest_dir: String,
    pub status: Status,
    pub total: Option<u64>,
    pub downloaded: u64,
    pub speed: f64,
    pub eta_secs: Option<f64>,
    pub connections: u32,
    pub resumable: bool,
    pub error: Option<String>,
    pub category: String,
    /// Unix milliseconds.
    pub created_at: i64,
    pub completed_at: Option<i64>,
    pub source: Option<String>,
    /// "http", "hls" (stream) or "media" (video page via yt-dlp).
    #[serde(default = "http_kind")]
    pub kind: String,
    /// Named queue (`Queue::id`); "main" unless moved.
    #[serde(default = "main_queue")]
    pub queue: String,
    /// The link opened a web page or a browser check instead of the file. It waits for a
    /// click on that page in the browser; the captured download then fills this row.
    #[serde(default)]
    pub needs_link: bool,
    /// The page this download came from, kept when a captured link replaces the address;
    /// "Open page in browser" opens it.
    #[serde(default)]
    pub page_url: Option<String>,
    /// The site asks for a user name and password: its name (realm or host) to show.
    #[serde(default)]
    pub needs_login: Option<String>,
    /// This download's own speed limit, bytes/s (under the global, queue and site limits).
    #[serde(default)]
    pub speed_limit: Option<u64>,
}

fn main_queue() -> String {
    MAIN_QUEUE.into()
}

/// The default queue; it always exists and can't be deleted.
pub const MAIN_QUEUE: &str = "main";

/// A named download queue with its own limits.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Queue {
    /// Stable id ("main", "night", …); downloads refer to it.
    pub id: String,
    pub name: String,
    /// Downloads of this queue running at once; 0 = only the global limit applies.
    pub max_active: u32,
    /// Bytes/s shared by this queue's downloads; None = no extra limit.
    pub speed_limit: Option<u64>,
    /// A stopped queue starts nothing new (running downloads keep going).
    pub stopped: bool,
}


fn http_kind() -> String {
    "http".into()
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct Segment {
    pub start: u64,
    pub end: u64,
    pub done: u64,
    pub active: bool,
}

/// Result of `add_batch`: every item is tried; one failing doesn't stop the rest.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct BatchResult {
    /// Added downloads, plus existing ones a skipped duplicate refers to.
    pub added: Vec<DownloadInfo>,
    #[serde(default)]
    pub failed: Vec<BatchFailure>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BatchFailure {
    pub url: String,
    pub error: String,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct AddRequest {
    pub url: String,
    #[serde(default)]
    pub dest_dir: Option<String>,
    #[serde(default)]
    pub file_name: Option<String>,
    #[serde(default)]
    pub headers: Vec<(String, String)>,
    #[serde(default)]
    pub referer: Option<String>,
    #[serde(default)]
    pub cookies: Option<String>,
    #[serde(default)]
    pub user_agent: Option<String>,
    /// Start immediately (default) or add paused.
    #[serde(default = "yes")]
    pub start: bool,
    /// Where the request came from: "ui", "cli", "browser", "clipboard", "rpc".
    #[serde(default)]
    pub source: Option<String>,
    /// Expected checksum, e.g. `sha256:…` (verified before the file is finalized).
    #[serde(default)]
    pub checksum: Option<String>,
    /// "http", "hls", "media" (video page via yt-dlp); empty/None = detect.
    #[serde(default)]
    pub kind: Option<String>,
    /// Show the download-info dialog before starting. None = follow the
    /// `ask_before_download` setting for browser/clipboard captures.
    #[serde(default)]
    pub confirm: Option<bool>,
    /// What to do when the same link or file already exists: "ask" (show the
    /// download-info dialog), "skip", "resume" (continue the existing one),
    /// "overwrite" or "rename" (numbered name). None = "ask" for ui/browser/clipboard,
    /// "rename" otherwise.
    #[serde(default)]
    pub on_duplicate: Option<String>,
    /// Page or media title, if the sender knows it (rename templates: `{title}`).
    #[serde(default)]
    pub title: Option<String>,
    /// Actions to run once the download finished (after the security scan).
    #[serde(default)]
    pub post: Vec<PostAction>,
    /// Queue id; default "main" (or what the rules say).
    #[serde(default)]
    pub queue: Option<String>,
    /// Video quality for streams and video pages: "best", "h1080" (at most 1080 lines),
    /// "audio"; none = the Settings default.
    /// This download's own speed limit, bytes/s.
    #[serde(default)]
    pub speed_limit: Option<u64>,
    #[serde(default)]
    pub quality: Option<String>,
    /// "POST" for a download the browser started with a form, with the form in `body`
    /// (base64). Kept in the catalog only, never in the download's state file.
    #[serde(default)]
    pub method: Option<String>,
    #[serde(default)]
    pub body: Option<String>,
}

/// Something to do with a finished download (roadmap 4.3). A failing action is
/// reported but never marks the download failed.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "do", rename_all = "snake_case")]
pub enum PostAction {
    /// Open the file with its default app.
    Open,
    /// Move the file to a folder (template; relative = inside the download folder).
    Move { folder: String },
    /// Copy the file to a folder (template; relative = inside the download folder).
    Copy { folder: String },
    /// Extract zip / 7z (RAR with 7-Zip or WinRAR installed) next to the archive, trying
    /// the saved passwords.
    Extract {
        #[serde(default)]
        delete_archive: bool,
    },
    /// Run a program listed in `Settings::allowed_programs`, never through a shell.
    /// Arguments may contain `{path}` `{dir}` `{name}` `{url}` `{id}` `{size}` `{category}`.
    Run {
        program: String,
        #[serde(default)]
        args: Vec<String>,
    },
    /// POST a JSON summary of the download to this http(s) address.
    Webhook { url: String },
}

impl PostAction {
    pub fn name(&self) -> &'static str {
        match self {
            Self::Open => "open",
            Self::Move { .. } => "move",
            Self::Copy { .. } => "copy",
            Self::Extract { .. } => "extract",
            Self::Run { .. } => "run",
            Self::Webhook { .. } => "webhook",
        }
    }
}

fn yes() -> bool {
    true
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Settings {
    pub download_dir: String,
    /// Sort new downloads into per-category sub-folders.
    pub use_category_folders: bool,
    pub max_active_downloads: u32,
    pub max_connections: u32,
    /// Politeness cap on connections to one server across all downloads.
    pub max_connections_per_server: u32,
    /// Highest video resolution to fetch for streams (0 = best available).
    pub media_max_height: u32,
    /// "Audio only" downloads of video pages: convert to "mp3", "m4a" or "opus" (needs
    /// ffmpeg); "" keeps the sound as the site serves it.
    pub media_audio_format: String,
    /// Preferred audio language of streams with several (e.g. "en"); "" = the stream's default.
    pub media_audio_lang: String,
    /// Video pages: also download subtitles (embedded when ffmpeg is installed, else saved
    /// next to the video).
    pub media_subtitles: bool,
    /// Subtitle languages (yt-dlp `--sub-langs`), e.g. "en.*,de".
    pub media_sub_langs: String,
    /// SponsorBlock categories to cut out of YouTube videos, e.g. "sponsor,selfpromo"
    /// (needs ffmpeg); "" = off.
    pub media_sponsorblock: String,
    /// Video pages: embed chapters, metadata and the thumbnail (needs ffmpeg). Off by
    /// default: it changes the output (e.g. WebM becomes MKV so the thumbnail fits).
    pub media_embed_metadata: bool,
    /// Bytes/s; 0 = unlimited.
    pub global_speed_limit: u64,
    /// The alternative limit ("turtle mode", one click in the status bar or tray), bytes/s;
    /// 0 = unlimited. Applies instead of `global_speed_limit` while `alt_speed` is on.
    pub alt_speed_limit: u64,
    pub alt_speed: bool,
    /// Turn the alternative speed on from `alt_schedule_from` to `alt_schedule_to` ("HH:MM",
    /// local time; a window past midnight belongs to the day it starts) on
    /// `alt_schedule_days` (Monday = bit 0), and off afterwards.
    pub alt_schedule: bool,
    pub alt_schedule_from: String,
    pub alt_schedule_to: String,
    pub alt_schedule_days: u8,
    /// Open with every download paused (metered connections and the like). Off: SDM
    /// comes back as it was, so what was running when it closed (quit, update, reboot,
    /// crash) carries on and what the user paused stays paused. Replaces
    /// `resume_on_startup`, which only ever applied after a crash.
    pub start_paused: bool,
    pub allow_http2: bool,
    /// Manual proxy URL, used when `proxy_mode` is "manual".
    pub proxy: Option<String>,
    /// How downloads find their proxy: "auto" (follow Windows: its PAC script or
    /// auto-detection if set, else its manual proxy, else direct), "none", "manual"
    /// (`proxy`) or "pac" (`proxy_pac_url`). Missing in old settings files: see
    /// [`Settings::normalize_proxy_mode`].
    #[serde(default = "proxy::unset_mode")]
    pub proxy_mode: String,
    /// PAC script URL for `proxy_mode` "pac" (empty = Windows auto-detection, WPAD).
    pub proxy_pac_url: Option<String>,
    pub prevent_sleep: bool,
    pub notify_on_complete: bool,
    pub clipboard_monitor: bool,
    /// Browser capture: skip files smaller than this many bytes.
    pub capture_min_size: u64,
    pub capture_extensions: Vec<String>,
    /// Browser capture: never take downloads from these sites (the file's or the page's
    /// host); "example.com" also covers its sub-domains. The browser keeps those downloads.
    pub capture_skip_sites: Vec<String>,
    /// Show the download-info dialog for captured links before starting.
    pub ask_before_download: bool,
    pub start_with_windows: bool,
    /// After all downloads finish: "none", "sleep", "hibernate" or "shutdown" (one-shot).
    pub finish_action: String,
    pub schedule_enabled: bool,
    /// "HH:MM" local time to start all unfinished downloads.
    pub schedule_start: String,
    /// "HH:MM" local time to pause everything; empty = never.
    pub schedule_stop: String,
    /// Bit mask, Monday = bit 0 … Sunday = bit 6.
    pub schedule_days: u8,
    /// Move finished downloads to History after this many days (0 = keep them in the list).
    pub history_after_days: u32,
    /// Extract every finished zip / 7z / rar (rules can also ask for it per download).
    pub extract_archives: bool,
    /// After an automatic extraction succeeded, delete the archive.
    pub delete_archive_after_extract: bool,
    /// Tried in order when an archive is password-protected.
    pub archive_passwords: Vec<String>,
    /// Programs that "Run a program" actions may start (full paths).
    pub allowed_programs: Vec<String>,
    /// Send downloads only through this network adapter (its Windows name, e.g. a VPN).
    pub bind_adapter: Option<String>,
    /// While the bound adapter is down, stop and hold all downloads (never fall back).
    pub kill_switch: bool,
    /// Serve the web UI and HTTP JSON-RPC (`/rpc`, `/events`); off by default.
    pub web_enabled: bool,
    pub web_port: u16,
    /// Address to listen on: "127.0.0.1" (this PC only) unless the user picks a LAN
    /// address or "0.0.0.0".
    pub web_bind: String,
    /// Access token for the web UI, generated on first enable; set it to "" to make a
    /// new one (signs everyone out).
    pub web_token: String,
    /// Play the Windows sound when a download finishes or fails.
    pub play_sounds: bool,
    /// Download quota in MB per hour / per day (0 = no limit).
    pub quota_hour_mb: u64,
    pub quota_day_mb: u64,
    /// Where SDM looks for new versions: a web folder holding the release feed
    /// (`releases.win.json`), a GitHub repository URL, or a local/network folder.
    /// Empty = updates off.
    pub update_feed_url: String,
    /// With a feed set: check every few hours and download new versions in the background;
    /// a downloaded version is installed the next time SDM starts.
    pub update_auto: bool,
    /// Speed Boost for new torrents (port mapping, more peer sources, encryption "prefer",
    /// HTTP mirrors; private torrents untouched).
    pub torrent_boost: bool,
    /// Torrent listening port; 0 = SDM picks one once and keeps it.
    pub torrent_port: u16,
    /// Ask the router to forward the port (UPnP / NAT-PMP).
    pub torrent_upnp: bool,
    pub torrent_natpmp: bool,
    /// Peer sources: the DHT, peer exchange, local peer discovery.
    pub torrent_dht: bool,
    pub torrent_pex: bool,
    pub torrent_lsd: bool,
    /// "prefer" (encrypt when the peer can), "require" or "off".
    pub torrent_encryption: String,
    /// uTP (BitTorrent over UDP) besides TCP.
    pub torrent_utp: bool,
    /// Open connections for all torrents together; 0 = the engine's default.
    pub torrent_max_connections: u32,
    /// Torrent upload limit, bytes/s; 0 = unlimited.
    pub torrent_upload_limit: u64,
    /// Keep upload below what the line can carry, so downloads stay fast.
    pub torrent_upload_auto: bool,
    /// Seed finished torrents (until the ratio or time below).
    pub torrent_seed: bool,
    /// Stop seeding at this upload/download ratio; 0 = no ratio limit.
    pub torrent_seed_ratio: f64,
    /// Stop seeding after this many minutes; 0 = no time limit.
    pub torrent_seed_minutes: u32,
    /// Block the address ranges in this eMule `.dat` / PeerGuardian `.p2p` file.
    pub torrent_ip_filter: Option<String>,
    /// Hide SDM's name and version from peers and trackers; no local peer discovery.
    pub torrent_anonymous: bool,
    /// Trackers Speed Boost adds to public torrents (never to private ones).
    pub torrent_extra_trackers: Vec<String>,
    /// Watched folders: a `.torrent` dropped in one starts downloading; a list of links
    /// (`.txt`, `.lst`, `.links`) opens in the Link Grabber. Used files move to `added`.
    pub watch_folders: Vec<String>,
    /// On a metered connection: "keep" (download as usual), "no_new" (finish what runs,
    /// start nothing new) or "pause" (pause everything until it's unmetered). Torrents never
    /// seed on a metered connection, and everything waits while Windows says the data limit
    /// is used up.
    pub metered_action: String,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            download_dir: String::new(),
            use_category_folders: true,
            max_active_downloads: 4,
            max_connections: 16,
            max_connections_per_server: 16,
            media_max_height: 0,
            media_audio_format: String::new(),
            media_audio_lang: String::new(),
            media_subtitles: false,
            media_sub_langs: "en.*".into(),
            media_sponsorblock: String::new(),
            media_embed_metadata: false,
            global_speed_limit: 0,
            alt_speed_limit: 1024 * 1024,
            alt_speed: false,
            alt_schedule: false,
            alt_schedule_from: "08:00".into(),
            alt_schedule_to: "20:00".into(),
            alt_schedule_days: 0x7f,
            start_paused: false,
            allow_http2: false,
            proxy: None,
            proxy_mode: proxy::AUTO.into(),
            proxy_pac_url: None,
            prevent_sleep: true,
            notify_on_complete: true,
            clipboard_monitor: false,
            capture_min_size: 0,
            capture_extensions: [
                "zip", "rar", "7z", "001", "gz", "tar", "xz", "bz2", "iso", "img", "exe", "msi", "msix", "dmg", "torrent",
                "pkg", "deb", "rpm", "apk", "appimage", "pdf", "epub", "mp4", "mkv", "avi", "mov",
                "webm", "mp3", "flac", "wav", "m4a", "ogg", "bin", "torrent",
            ]
            .iter()
            .map(|s| s.to_string())
            .collect(),
            capture_skip_sites: Vec::new(),
            ask_before_download: true,
            start_with_windows: false,
            finish_action: "none".into(),
            schedule_enabled: false,
            schedule_start: "02:00".into(),
            schedule_stop: String::new(),
            schedule_days: 0x7f,
            history_after_days: 30,
            extract_archives: false,
            delete_archive_after_extract: false,
            archive_passwords: Vec::new(),
            allowed_programs: Vec::new(),
            bind_adapter: None,
            kill_switch: true,
            web_enabled: false,
            web_port: 4180,
            web_bind: "127.0.0.1".into(),
            web_token: String::new(),
            play_sounds: false,
            quota_hour_mb: 0,
            quota_day_mb: 0,
            update_feed_url: String::new(),
            update_auto: true,
            torrent_boost: true,
            torrent_port: 0,
            torrent_upnp: true,
            torrent_natpmp: true,
            torrent_dht: true,
            torrent_pex: true,
            torrent_lsd: true,
            torrent_encryption: "prefer".into(),
            torrent_utp: true,
            torrent_max_connections: 0,
            torrent_upload_limit: 0,
            torrent_upload_auto: true,
            torrent_seed: true,
            torrent_seed_ratio: 1.0,
            torrent_seed_minutes: 60,
            torrent_ip_filter: None,
            torrent_anonymous: false,
            torrent_extra_trackers: Vec::new(),
            metered_action: "keep".into(),
            watch_folders: Vec::new(),
        }
    }
}

impl Settings {
    /// The global limit in force, with the alternative limit taken into account.
    pub fn speed_limit(&self) -> live::SpeedLimit {
        live::SpeedLimit {
            limit: self.global_speed_limit,
            alt_limit: self.alt_speed_limit,
            alt: self.alt_speed,
            effective: if self.alt_speed { self.alt_speed_limit } else { self.global_speed_limit },
        }
    }
}

/// A download rule (Packagizer-style): when every set condition matches, apply the
/// actions. Rules run in order; later matches override earlier ones; `stop` ends the
/// chain. Evaluated when a download is added and again once its real name/size/type
/// are known.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Rule {
    pub name: String,
    pub enabled: bool,
    pub when: RuleMatch,
    pub then: RuleActions,
    pub stop: bool,
}

impl Default for Rule {
    fn default() -> Self {
        Self { name: String::new(), enabled: true, when: RuleMatch::default(), then: RuleActions::default(), stop: false }
    }
}

/// Conditions; unset (None/empty) means "any".
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct RuleMatch {
    /// Regular expression searched in the full link.
    pub url: Option<String>,
    /// Host glob(s), `;`-separated, e.g. `*.example.com;example.com`.
    pub host: Option<String>,
    /// File-name glob(s), `;`-separated, e.g. `*.iso;*.img`. Case-insensitive.
    pub name: Option<String>,
    /// Bytes, inclusive. A size condition never matches an unknown size.
    pub min_size: Option<u64>,
    pub max_size: Option<u64>,
    /// MIME type prefix(es), `;`-separated, e.g. `video/;application/zip`.
    pub mime: Option<String>,
    /// "ui", "browser", "clipboard", "cli", "rpc".
    pub source: Option<String>,
    /// Regular expression searched in the referring page.
    pub referrer: Option<String>,
    /// "http", "hls", "dash", "media".
    pub kind: Option<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct RuleActions {
    /// Folder template; relative paths are inside the download folder, e.g. `ISOs/{host}`.
    pub folder: Option<String>,
    pub category: Option<String>,
    /// File-name template, e.g. `{name} ({date}).{ext}`.
    pub rename: Option<String>,
    /// Regex replacements applied to the file name, in order: (pattern, replacement).
    pub replace: Vec<(String, String)>,
    pub start_paused: Option<bool>,
    pub user_agent: Option<String>,
    pub headers: Vec<(String, String)>,
    /// Duplicate policy for matching downloads: "ask", "skip", "resume", "overwrite", "rename".
    pub on_duplicate: Option<String>,
    /// Run after the download finished, in order (added to earlier rules' actions).
    pub post: Vec<PostAction>,
    /// Put the download in this queue (id).
    pub queue: Option<String>,
}

/// Per-site settings (roadmap 4.4). `site` matches that host and its sub-domains; the most
/// specific profile wins. Empty fields fall back to the global settings.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct SiteProfile {
    /// e.g. "example.com" (also matches "dl.example.com").
    pub site: String,
    pub enabled: bool,
    /// Connections per download.
    pub max_connections: Option<u32>,
    /// Connections to this site across all downloads (learned from HTTP 429/503).
    pub per_server: Option<u32>,
    /// Bytes per second for the whole site; 0 / None = no extra limit.
    pub speed_limit: Option<u64>,
    /// None = the global proxy; "direct" = no proxy; otherwise a proxy URL.
    pub proxy: Option<String>,
    pub http2: Option<bool>,
    pub user_agent: Option<String>,
    pub headers: Vec<(String, String)>,
    /// Download folder for this site (relative = inside the download folder).
    pub folder: Option<String>,
    /// Created automatically after the server refused extra connections.
    pub learned: bool,
}

impl Default for SiteProfile {
    fn default() -> Self {
        Self {
            site: String::new(),
            enabled: true,
            max_connections: None,
            per_server: None,
            speed_limit: None,
            proxy: None,
            http2: None,
            user_agent: None,
            headers: Vec::new(),
            folder: None,
            learned: false,
        }
    }
}

impl SiteProfile {
    /// Normalised site: lower case, no scheme, path, port or leading "www." / "*.".
    pub fn normalize_site(s: &str) -> String {
        let s = s.trim().to_ascii_lowercase();
        let s = s.split_once("://").map_or(s.as_str(), |(_, r)| r);
        let s = s.split(['/', '?', '#']).next().unwrap_or("");
        let s = s.rsplit_once('@').map_or(s, |(_, h)| h);
        let s = s.split(':').next().unwrap_or("");
        s.trim_start_matches("*.").trim_start_matches("www.").trim_matches('.').to_string()
    }

    /// Whether this profile applies to `host` (already lower-case).
    pub fn matches_host(&self, host: &str) -> bool {
        let site = Self::normalize_site(&self.site);
        let host = host.trim_start_matches("www.");
        !site.is_empty() && (host == site || host.ends_with(&format!(".{site}")))
    }
}

/// One download read from another download manager (`import.*`).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct ImportItem {
    pub url: String,
    pub dest_dir: Option<String>,
    pub file_name: Option<String>,
    pub referer: Option<String>,
    pub headers: Vec<(String, String)>,
    pub checksum: Option<String>,
}

/// What an import did.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct ImportReport {
    /// Found in the source.
    pub found: usize,
    /// Added to the list (paused).
    pub added: usize,
    /// Already in the list (same link).
    pub duplicates: usize,
    /// Rejected, with the reason, e.g. "ftp://…: unsupported scheme".
    pub failed: Vec<String>,
}

/// Settings, rules and site profiles in one file (`backup.export` / `backup.import`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Backup {
    /// Always "sdm-backup".
    pub format: String,
    pub version: u32,
    pub app_version: String,
    /// Unix milliseconds.
    pub created_at: i64,
    pub settings: Settings,
    #[serde(default)]
    pub rules: Vec<Rule>,
    #[serde(default)]
    pub profiles: Vec<SiteProfile>,
    #[serde(default)]
    pub queues: Vec<Queue>,
    // Old backups may still list "subscriptions" (a removed feature); serde ignores them.
}

/// Result of `rules.test`: what the rules would do to a download.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct RuleOutcome {
    pub matched: Vec<String>,
    pub folder: Option<String>,
    pub category: Option<String>,
    pub file_name: Option<String>,
    pub start_paused: Option<bool>,
    pub headers: Vec<(String, String)>,
    pub on_duplicate: Option<String>,
    pub post: Vec<PostAction>,
    pub queue: Option<String>,
}

/// Everything known about one download (`details`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Details {
    pub info: DownloadInfo,
    pub headers: Vec<(String, String)>,
    pub checksum: Option<String>,
    pub state_path: Option<String>,
}

/// Qualities a video offers (`media.choices`), best first.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct MediaChoices {
    pub title: Option<String>,
    pub choices: Vec<MediaChoice>,
    /// For a download already added (`{ id }`): the quality it is set to, e.g. the one
    /// picked on the browser's download button. The download-info dialog shows it picked.
    pub current: Option<String>,
}

/// One quality to offer. `key` is what a download stores: "best", "h1080" (at most
/// 1080 lines) or "audio" (sound only).
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct MediaChoice {
    pub key: String,
    /// "1080p", "Audio only".
    pub label: String,
    /// "mp4 · avc1 · 60 fps", "2.5 Mb/s".
    pub detail: String,
    /// Estimated size, when known.
    pub size: Option<u64>,
}

/// Helper-tool status (`tools.status`).
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct ToolsStatus {
    pub ytdlp: Option<String>,
    pub ffmpeg: Option<String>,
    /// The JavaScript runtime yt-dlp uses for YouTube (managed, or found on PATH).
    #[serde(default)]
    pub deno: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Event {
    Added { download: DownloadInfo },
    /// Batched, at most a few times per second.
    Updated { downloads: Vec<DownloadInfo> },
    Removed { id: DownloadId },
    /// A captured download waits for the user to confirm it (download-info dialog).
    Confirm { download: DownloadInfo },
    /// A download reached Completed or Failed.
    Finished { download: DownloadInfo },
    SettingsChanged { settings: Settings },
    /// Something SDM did on its own for a download, e.g. a post-download action.
    Activity { id: DownloadId, message: String, error: bool },
    /// Ask a UI to show its window (e.g. second launch, tray click).
    ShowWindow,
    /// "Open pages": how many download pages are open in the browser and how many wait.
    Pages { open: usize, waiting: usize },
    /// Links to show in the Link Grabber dialog.
    Grab { grab: grab::Grab },
    /// Online-check results for links of an open grab.
    GrabInfo { id: u64, infos: Vec<grab::GrabInfo> },
    /// More links for an open grab whose source is still collecting (a site crawl),
    /// appended in order; `busy` None = the list is now complete.
    GrabMore { id: u64, links: Vec<grab::GrabLink>, busy: Option<String> },
}

/// JSON-RPC 2.0 envelope helpers.
pub mod rpc {
    use serde::{Deserialize, Serialize};
    use serde_json::Value;

    #[derive(Debug, Clone, Serialize, Deserialize)]
    pub struct Request {
        pub jsonrpc: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub id: Option<Value>,
        pub method: String,
        #[serde(default)]
        pub params: Value,
    }

    impl Request {
        pub fn new(id: u64, method: &str, params: Value) -> Self {
            Self { jsonrpc: "2.0".into(), id: Some(Value::from(id)), method: method.into(), params }
        }
    }

    #[derive(Debug, Clone, Serialize, Deserialize)]
    pub struct Response {
        pub jsonrpc: String,
        pub id: Value,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub result: Option<Value>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub error: Option<RpcError>,
    }

    #[derive(Debug, Clone, Serialize, Deserialize)]
    pub struct RpcError {
        pub code: i64,
        pub message: String,
    }

    #[derive(Debug, Clone, Serialize, Deserialize)]
    pub struct Notification {
        pub jsonrpc: String,
        pub method: String,
        pub params: Value,
    }

    pub const PARSE_ERROR: i64 = -32700;
    pub const INVALID_REQUEST: i64 = -32600;
    pub const METHOD_NOT_FOUND: i64 = -32601;
    pub const INVALID_PARAMS: i64 = -32602;
    pub const INTERNAL_ERROR: i64 = -32603;
    pub const NOT_FOUND: i64 = 1;

    /// Any incoming line from the service: a response or an event notification.
    #[derive(Debug, Clone, Deserialize)]
    #[serde(untagged)]
    pub enum Incoming {
        Response(Response),
        Notification(Notification),
    }

    pub fn ok(id: Value, result: Value) -> Response {
        Response { jsonrpc: "2.0".into(), id, result: Some(result), error: None }
    }

    pub fn err(id: Value, code: i64, message: impl Into<String>) -> Response {
        Response { jsonrpc: "2.0".into(), id, result: None, error: Some(RpcError { code, message: message.into() }) }
    }
}

/// File category from a name or URL path, IDM-style.
pub fn category_for(name: &str) -> &'static str {
    // Looks through volume suffixes: "x.r07" and "x.7z.002" are archives.
    let ext = volumes::effective_ext(name);
    match ext.as_str() {
        "zip" | "rar" | "7z" | "gz" | "tar" | "xz" | "bz2" | "zst" | "tgz" | "cab" => "Compressed",
        "exe" | "msi" | "msix" | "appx" | "dmg" | "pkg" | "deb" | "rpm" | "apk" | "appimage" | "iso"
        | "img" => "Programs",
        "mp4" | "mkv" | "avi" | "mov" | "webm" | "wmv" | "flv" | "m4v" | "ts" | "mpg" | "mpeg" | "3gp" => {
            "Video"
        }
        "mp3" | "flac" | "wav" | "m4a" | "aac" | "ogg" | "opus" | "wma" | "alac" => "Music",
        "pdf" | "doc" | "docx" | "xls" | "xlsx" | "ppt" | "pptx" | "odt" | "ods" | "txt" | "rtf"
        | "epub" | "csv" | "md" => "Documents",
        "jpg" | "jpeg" | "png" | "gif" | "webp" | "bmp" | "svg" | "tif" | "tiff" | "heic" | "avif" => {
            "Images"
        }
        _ => "General",
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_for_downloads_without_a_file_name() {
        let n = |f: Option<&str>, u: &str| display_name(f, u);
        assert_eq!(n(Some(" a.zip "), "https://h/x"), "a.zip");
        let magnet = "magnet:?xt=urn:btih:00D4FB6A08723291E813E590AF693EA10214E3ED&dn=Grand+Theft+Auto+VI+%28v1.0%29+%5BFitGirl+Repack%5D&tr=udp%3A%2F%2Ft%3A1%2Fannounce";
        assert_eq!(n(None, magnet), "Grand Theft Auto VI (v1.0) [FitGirl Repack]");
        assert_eq!(n(Some(""), "magnet:?xt=urn:btih:00D4FB6A08723291E813E590AF693EA10214E3ED"), "Magnet link 00D4FB6A0872");
        assert_eq!(n(None, "https://example.com/files/My%20Show%20S01.mkv?token=abc#x"), "My Show S01.mkv");
        assert_eq!(n(None, "https://user:pw@example.com/"), "example.com");
        assert_eq!(n(None, "https://example.com/dir/"), "dir");
        assert_eq!(n(None, "https://example.com/a%2"), "a%2", "a broken escape stays as it is");
        assert_eq!(n(None, "https://example.com/%"), "%");
        let long = format!("https://h/{}", "x".repeat(500));
        let got = n(None, &long);
        assert_eq!(got.chars().count(), 160);
        assert!(got.ends_with('…'));
    }

    #[test]
    fn categories() {
        assert_eq!(category_for("a.ZIP"), "Compressed");
        assert_eq!(category_for("movie.mkv"), "Video");
        assert_eq!(category_for("noext"), "General");
        assert_eq!(category_for("set.r07"), "Compressed");
        assert_eq!(category_for("set.7z.002"), "Compressed");
        assert_eq!(category_for("https://h/set.part03.rar?x=1"), "Compressed");
    }

    #[test]
    fn event_roundtrip() {
        let e = Event::Removed { id: 5 };
        let s = serde_json::to_string(&e).unwrap();
        assert_eq!(s, r#"{"type":"removed","id":5}"#);
        assert_eq!(serde_json::from_str::<Event>(&s).unwrap(), e);
    }

    #[test]
    fn add_request_defaults() {
        let r: AddRequest = serde_json::from_str(r#"{"url":"https://a/b.zip"}"#).unwrap();
        assert!(r.start);
        assert!(r.headers.is_empty());
    }

    #[test]
    fn old_settings_get_web_defaults() {
        // A settings file from before the web UI existed: the server stays off.
        let s: Settings = serde_json::from_str(r#"{"download_dir":"D:\\dl","max_active_downloads":2}"#).unwrap();
        assert_eq!(s.max_active_downloads, 2);
        assert!(!s.web_enabled);
        assert_eq!((s.web_port, s.web_bind.as_str(), s.web_token.as_str()), (4180, "127.0.0.1", ""));
        // ...and the alternative speed off.
        assert!(!s.alt_speed);
        assert_eq!(s.speed_limit().effective, 0);
    }

    #[test]
    fn alternative_speed_replaces_the_limit() {
        let mut s = Settings { global_speed_limit: 5 << 20, alt_speed_limit: 1 << 20, ..Settings::default() };
        assert_eq!(s.speed_limit().effective, 5 << 20);
        s.alt_speed = true;
        assert_eq!(s.speed_limit(), live::SpeedLimit { limit: 5 << 20, alt_limit: 1 << 20, alt: true, effective: 1 << 20 });
        // An unlimited alternative means no limit while it's on.
        s.alt_speed_limit = 0;
        assert_eq!(s.speed_limit().effective, 0);
    }
}
