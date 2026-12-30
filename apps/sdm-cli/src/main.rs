//! `sdm-cli`: command-line front end for the SDM engine.
//!
//!   sdm-cli get <URL> [-o DIR] [-n NAME] [-c MAX_CONN] [--limit 2M] [-H "Name: value"]...
//!   sdm-cli resume <FILE.sdmstate>
//!
//! Ctrl+C pauses and saves resume state.
//!
//! Service commands (talk to the running `sdm` service):
//!   sdm-cli add <URL>... [-o DIR] | ls | pause <ID> | resume <ID> | rm <ID> [--delete]
//!   sdm-cli search "ubuntu size:>1GB after:30d" [--history] [--limit N] | history clear [--older-than DAYS]
//!   sdm-cli import idm | import aria2 <FILE> | import links <FILE> | backup export|import <FILE>
//!   sdm-cli update check|apply | watch | quit

use clap::{Parser, Subcommand};
use sdm_engine::{
    ClientConfig, DownloadOptions, DownloadRequest, Job, Limiter, Outcome, Phase, Progress, SavedState,
    build_client,
};
use std::io::Write;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::watch;
use tokio_util::sync::CancellationToken;

#[derive(Parser)]
#[command(name = "sdm-cli", version, about = "Super Download Manager command line")]
struct Cli {
    #[command(subcommand)]
    cmd: Cmd,
    /// Output progress as JSON lines instead of a status line.
    #[arg(long, global = true)]
    json: bool,
}

#[derive(Subcommand)]
enum ImportCmd {
    /// Internet Download Manager's list on this PC.
    Idm,
    /// An aria2 session or input file.
    Aria2 { file: PathBuf },
    /// Every http(s) link in a text file (e.g. a list exported from another manager).
    Links { file: PathBuf },
}

#[derive(Subcommand)]
enum BackupCmd {
    /// Write a backup file (JSON).
    Export { file: PathBuf },
    /// Restore from a backup file.
    Import { file: PathBuf },
}

#[derive(Subcommand)]
enum SettingsCmd {
    /// Show all settings as JSON, or one setting's value.
    Get { key: Option<String> },
    /// Change one setting, e.g. `torrent_port 51413`, `torrent_upnp off`,
    /// `torrent_extra_trackers "udp://a/announce, udp://b/announce"`. An empty value clears an
    /// optional setting.
    Set { key: String, value: String },
}

#[derive(Subcommand)]
enum UpdateCmd {
    /// Ask the update feed for a newer version.
    Check,
    /// Download and install the newest version; SDM restarts.
    Apply,
}

#[derive(Subcommand)]
enum HistoryCmd {
    /// Forget History entries (files stay on disk).
    Clear {
        /// Only entries finished more than this many days ago.
        #[arg(long)]
        older_than: Option<u32>,
    },
    /// Move downloads finished long enough ago to History now.
    Archive,
    /// Number of History entries.
    Count,
}

#[derive(Subcommand)]
enum Cmd {
    /// Download a URL.
    Get {
        url: String,
        /// Destination directory.
        #[arg(short, long, default_value = ".")]
        output: PathBuf,
        /// File name (default: from server/URL).
        #[arg(short = 'n', long)]
        name: Option<String>,
        /// Maximum parallel connections.
        #[arg(short = 'c', long, default_value_t = 16)]
        connections: usize,
        /// Speed limit, e.g. 500K, 2M, 1G (bytes per second).
        #[arg(long)]
        limit: Option<String>,
        /// Extra request header, "Name: value". Repeatable.
        #[arg(short = 'H', long = "header")]
        headers: Vec<String>,
        /// Allow HTTP/2 (default is multiple HTTP/1.1 connections).
        #[arg(long)]
        http2: bool,
        /// Proxy URL (http://, https://, socks5://).
        #[arg(long)]
        proxy: Option<String>,
    },
    /// Queue URLs in the running SDM service.
    Add {
        urls: Vec<String>,
        #[arg(short, long)]
        output: Option<String>,
        #[arg(long)]
        paused: bool,
        /// Treat the URLs as video pages (downloaded with yt-dlp).
        #[arg(long)]
        media: bool,
        /// Expected checksum, e.g. sha256:… (verified before finalizing).
        #[arg(long)]
        checksum: Option<String>,
        /// Extract the archive when it finishes (zip, 7z; rar with 7-Zip/WinRAR).
        #[arg(long)]
        extract: bool,
        /// Move the finished file to this folder.
        #[arg(long)]
        move_to: Option<String>,
        /// Queue id (see Settings or `queues.get`); default "main".
        #[arg(long)]
        queue: Option<String>,
        /// This download's own speed limit, e.g. 500K, 2M.
        #[arg(long)]
        limit: Option<String>,
    },
    /// Set downloads' own speed limit ("off" removes it), e.g. `sdm-cli limit 12 500K`.
    Limit { id: String, rate: String },
    /// Give a paused/failed download a new address (e.g. a refreshed signed link).
    Refresh { id: i64, url: String },
    /// Show or install helper tools (yt-dlp, ffmpeg).
    Tools {
        #[arg(long)]
        install: bool,
    },
    /// List downloads in the service.
    Ls,
    /// Search the list and History, e.g. `ubuntu site:ubuntu.com size:>1GB is:done after:30d`.
    Search {
        query: Vec<String>,
        /// Only downloads already moved to History.
        #[arg(long)]
        history: bool,
        #[arg(long, default_value_t = 100)]
        limit: u32,
    },
    /// Import downloads from another download manager (added paused).
    Import {
        #[command(subcommand)]
        from: ImportCmd,
    },
    /// Save or restore settings, rules and site profiles.
    Backup {
        #[command(subcommand)]
        action: BackupCmd,
    },
    /// Read or change settings (the names `sdm-cli settings get` shows).
    Settings {
        #[command(subcommand)]
        action: SettingsCmd,
    },
    /// Torrent port status: listening port, router forwarding, Windows Firewall.
    TorrentStatus,
    /// A torrent's seeding: "settings" (follow Settings), "always" (no limit) or "never".
    Seed { id: i64, mode: String },
    /// Check a torrent's files again; pieces that fail (corrupted or missing) are downloaded again.
    Recheck { id: i64 },
    /// Download a finished download again (its file was moved or deleted).
    Again { id: i64 },
    /// Ask a torrent's trackers for peers now (instead of at their next turn).
    Reannounce { id: i64 },
    /// Print a torrent's magnet link.
    Magnet { id: i64 },
    /// Save a torrent's .torrent file to FILE.
    ExportTorrent { id: i64, file: std::path::PathBuf },
    /// The download's files were moved to FOLDER: link it up to them and carry on (a
    /// torrent is checked there; only missing or damaged pieces are downloaded).
    Locate { id: i64, folder: std::path::PathBuf },
    /// A torrent's trackers and why the failing ones fail.
    Trackers {
        id: i64,
        /// Remove the ones that won't work again (gone, parked, refused, not a tracker).
        #[arg(long)]
        remove_dead: bool,
    },
    /// Manage History (finished downloads moved out of the list).
    History {
        #[command(subcommand)]
        action: HistoryCmd,
    },
    /// Pause a download in the service (or "all").
    Pause { id: String },
    /// Resume a service download by id (or "all"). For .sdmstate files use `resume`.
    Start { id: String },
    /// Remove a download from the service.
    Rm {
        id: i64,
        /// Also delete the file(s).
        #[arg(long)]
        delete: bool,
    },
    /// Check for or install a new version of SDM (needs an update feed in the settings).
    Update {
        #[command(subcommand)]
        action: UpdateCmd,
    },
    /// Stream live progress from the service until Ctrl+C.
    Watch,
    /// Stop the service.
    Quit,
    /// Resume a paused/interrupted download from its .sdmstate file.
    Resume {
        state: PathBuf,
        #[arg(short = 'c', long, default_value_t = 16)]
        connections: usize,
        #[arg(long)]
        limit: Option<String>,
    },
}

fn parse_size(s: &str) -> Result<u64, String> {
    let s = s.trim();
    let (num, mul) = match s.chars().last().map(|c| c.to_ascii_uppercase()) {
        Some('K') => (&s[..s.len() - 1], 1024u64),
        Some('M') => (&s[..s.len() - 1], 1024 * 1024),
        Some('G') => (&s[..s.len() - 1], 1024 * 1024 * 1024),
        _ => (s, 1),
    };
    let n = num
        .trim()
        .parse::<f64>()
        .map_err(|_| format!("invalid size: {s}"))?;
    let bytes = n * mul as f64;
    if !n.is_finite() || n < 0.0 || bytes >= u64::MAX as f64 {
        return Err(format!("invalid size: {s}"));
    }
    Ok(bytes as u64)
}

/// The service may run in another folder: send absolute paths.
fn abs(p: &std::path::Path) -> String {
    std::path::absolute(p).unwrap_or_else(|_| p.to_path_buf()).to_string_lossy().into_owned()
}

fn human(n: f64) -> String {
    const U: [&str; 5] = ["B", "KB", "MB", "GB", "TB"];
    let mut v = n;
    let mut i = 0;
    while v >= 1024.0 && i < U.len() - 1 {
        v /= 1024.0;
        i += 1;
    }
    if i == 0 { format!("{v:.0} {}", U[i]) } else { format!("{v:.2} {}", U[i]) }
}

fn eta(secs: f64) -> String {
    let s = secs.round() as u64;
    if s >= 3600 {
        format!("{}h{:02}m", s / 3600, (s % 3600) / 60)
    } else {
        format!("{}m{:02}s", s / 60, s % 60)
    }
}

fn render(p: &Progress) -> String {
    let pct = p
        .total
        .filter(|&t| t > 0)
        .map(|t| format!("{:5.1}%", p.downloaded as f64 * 100.0 / t as f64))
        .unwrap_or_else(|| "  ?  ".into());
    let total = p.total.map(|t| human(t as f64)).unwrap_or_else(|| "?".into());
    let e = p.eta_secs.map(eta).unwrap_or_else(|| "--".into());
    format!(
        "{pct}  {} / {total}  {}/s  conn {}  ETA {e}",
        human(p.downloaded as f64),
        human(p.speed),
        p.connections
    )
}

#[tokio::main]
async fn main() {
    tracing_subscriber::fmt()
        .with_env_filter(tracing_subscriber::EnvFilter::from_env("SDM_LOG"))
        .with_writer(std::io::stderr)
        .init();
    let cli = Cli::parse();
    let code = match run(cli).await {
        Ok(c) => c,
        Err(e) => {
            eprintln!("error: {e}");
            1
        }
    };
    std::process::exit(code);
}

/// A setting's new value from the command line, typed like its current value.
fn setting_value(old: &serde_json::Value, raw: &str) -> Result<serde_json::Value, String> {
    use serde_json::Value;
    let t = raw.trim();
    Ok(match old {
        Value::Bool(_) => match t.to_ascii_lowercase().as_str() {
            "true" | "on" | "yes" | "1" => Value::Bool(true),
            "false" | "off" | "no" | "0" => Value::Bool(false),
            _ => return Err(format!("expected on or off, not {raw:?}")),
        },
        Value::Number(n) if n.is_u64() || n.is_i64() => {
            t.parse::<u64>().map(Value::from).map_err(|_| format!("expected a whole number, not {raw:?}"))?
        }
        Value::Number(_) => {
            let f: f64 = t.replace(',', ".").parse().map_err(|_| format!("expected a number, not {raw:?}"))?;
            serde_json::Number::from_f64(f).map(Value::Number).ok_or_else(|| format!("{raw:?} isn't a usable number"))?
        }
        Value::Array(_) => {
            Value::Array(t.split([',', '\n']).map(str::trim).filter(|x| !x.is_empty()).map(|x| Value::String(x.into())).collect())
        }
        // Strings, and optional settings that are unset now (null).
        _ if t.is_empty() && old.is_null() => Value::Null,
        Value::Null => Value::String(t.to_string()),
        _ => Value::String(raw.to_string()),
    })
}

async fn service_cmd(cmd: Cmd) -> Result<i32, String> {
    use sdm_proto::{AddRequest, DownloadInfo};
    use serde_json::{Value, json};
    let c = sdm_ipc::Client::connect().await.map_err(|e| e.to_string())?;
    let e = |e: sdm_ipc::IpcError| e.to_string();
    let print = |d: &DownloadInfo| {
        let pct = d
            .total
            .filter(|&t| t > 0)
            .map(|t| format!("{:5.1}%", d.downloaded as f64 * 100.0 / t as f64))
            .unwrap_or_else(|| "    ?".into());
        println!(
            "{:>5}  {:<11} {pct}  {:>10}/s  {}",
            d.id,
            d.status.as_str(),
            human(d.speed),
            &d.display_name()
        );
        if let Some(err) = d.error.as_deref().filter(|_| d.status == sdm_proto::Status::Failed) {
            println!("       ! {err}");
        }
    };
    match cmd {
        Cmd::Refresh { id, url } => {
            let _: Value = c.call("refresh_url", json!({ "id": id, "url": url })).await.map_err(e)?;
            println!("#{id} will continue from the new address");
        }
        Cmd::Tools { install } => {
            if install {
                let p: String = c.call("tools.install_ytdlp", Value::Null).await.map_err(e)?;
                println!("yt-dlp ready: {p}");
            }
            let s: sdm_proto::ToolsStatus = c.call("tools.status", Value::Null).await.map_err(e)?;
            println!("yt-dlp: {}", s.ytdlp.as_deref().unwrap_or("not installed (installed automatically on first video download)"));
            println!("ffmpeg: {}", s.ffmpeg.as_deref().unwrap_or("not found (needed to merge separate video+audio and remux to MP4)"));
        }
        Cmd::Add { urls, output, paused, media, checksum, extract, move_to, queue, limit } => {
            let speed_limit = limit.as_deref().map(parse_size).transpose()?;
            let mut post = Vec::new();
            if extract {
                post.push(sdm_proto::PostAction::Extract { delete_archive: false });
            }
            if let Some(folder) = move_to {
                post.push(sdm_proto::PostAction::Move { folder });
            }
            // The service runs in another folder: send the folder as an absolute path.
            let output = output.as_deref().map(|o| abs(std::path::Path::new(o)));
            for url in urls {
                let req = AddRequest {
                    url,
                    dest_dir: output.clone(),
                    start: !paused,
                    source: Some("cli".into()),
                    kind: media.then(|| "media".to_string()),
                    checksum: checksum.clone(),
                    post: post.clone(),
                    queue: queue.clone(),
                    speed_limit,
                    ..Default::default()
                };
                let d: DownloadInfo = c.call("add", serde_json::to_value(req).unwrap()).await.map_err(e)?;
                println!("added #{} {}", d.id, d.url);
            }
        }
        Cmd::Ls => {
            let list: Vec<DownloadInfo> = c.call("list", Value::Null).await.map_err(e)?;
            for d in &list {
                print(d);
            }
        }
        Cmd::Search { query, history, limit } => {
            let found: Vec<DownloadInfo> = c
                .call("history.search", json!({ "query": query.join(" "), "history_only": history, "limit": limit }))
                .await
                .map_err(e)?;
            for d in &found {
                print(d);
            }
        }
        Cmd::Import { from } => {
            let rep: sdm_proto::ImportReport = match from {
                ImportCmd::Idm => c.call("import.idm", Value::Null).await.map_err(e)?,
                ImportCmd::Aria2 { file } => c.call("import.file", json!({ "path": abs(&file), "kind": "aria2" })).await.map_err(e)?,
                ImportCmd::Links { file } => c.call("import.file", json!({ "path": abs(&file), "kind": "links" })).await.map_err(e)?,
            };
            println!("found {}, added {} (paused), already there {}", rep.found, rep.added, rep.duplicates);
            for f in &rep.failed {
                println!("  skipped {f}");
            }
        }
        Cmd::Backup { action } => match action {
            BackupCmd::Export { file } => {
                let b: Value = c.call("backup.export", Value::Null).await.map_err(e)?;
                std::fs::write(&file, serde_json::to_vec_pretty(&b).unwrap()).map_err(|x| x.to_string())?;
                println!("saved {}", file.display());
            }
            BackupCmd::Import { file } => {
                let text = std::fs::read_to_string(&file).map_err(|x| x.to_string())?;
                let b: Value = serde_json::from_str(&text).map_err(|x| format!("{}: {x}", file.display()))?;
                let msg: String = c.call("backup.import", b).await.map_err(e)?;
                println!("{msg}");
            }
        },
        Cmd::History { action } => match action {
            HistoryCmd::Clear { older_than } => {
                let n: u64 = c.call("history.clear", json!({ "older_than_days": older_than })).await.map_err(e)?;
                println!("forgot {n} history entries");
            }
            HistoryCmd::Archive => {
                let n: u64 = c.call("history.archive_now", Value::Null).await.map_err(e)?;
                println!("moved {n} downloads to history");
            }
            HistoryCmd::Count => {
                let n: u64 = c.call("history.count", Value::Null).await.map_err(e)?;
                println!("{n}");
            }
        },
        Cmd::Pause { id } => {
            if id == "all" {
                let _: Value = c.call("pause_all", Value::Null).await.map_err(e)?;
            } else {
                let id: i64 = id.parse().map_err(|_| "invalid id".to_string())?;
                let _: Value = c.call("pause", json!({ "id": id })).await.map_err(e)?;
            }
        }
        Cmd::Start { id } => {
            if id == "all" {
                let _: Value = c.call("resume_all", Value::Null).await.map_err(e)?;
            } else {
                let id: i64 = id.parse().map_err(|_| "invalid id".to_string())?;
                let _: Value = c.call("resume", json!({ "id": id })).await.map_err(e)?;
            }
        }
        Cmd::Rm { id, delete } => {
            let _: Value = c.call("remove", json!({ "id": id, "delete_files": delete })).await.map_err(e)?;
        }
        Cmd::Watch => {
            let mut ev = c.subscribe().await.map_err(e)?;
            loop {
                tokio::select! {
                    _ = tokio::signal::ctrl_c() => break,
                    r = ev.recv() => match r {
                        Ok(sdm_proto::Event::Updated { downloads }) => downloads.iter().for_each(print),
                        Ok(sdm_proto::Event::Finished { download }) => {
                            println!("finished #{} {:?} {}", download.id, download.status, download.error.unwrap_or_default());
                        }
                        Ok(_) => {}
                        Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => {}
                        Err(_) => return Err("service disconnected".into()),
                    }
                }
            }
        }
        Cmd::Update { action } => {
            let apply = matches!(action, UpdateCmd::Apply);
            let st: Value = c.call(if apply { "update.apply" } else { "update.check" }, Value::Null).await.map_err(e)?;
            let current = st["current"].as_str().unwrap_or("?");
            match st["version"].as_str() {
                None => println!("SDM {current} is up to date"),
                Some(v) if apply => println!("installing SDM {v} (now {current}); SDM restarts"),
                Some(v) => {
                    let ready = if st["downloaded"].as_bool() == Some(true) { " (downloaded)" } else { "" };
                    println!("SDM {v} is available{ready}; running {current}. Install it with: sdm-cli update apply");
                }
            }
            if let Some(notes) = st["notes"].as_str().filter(|n| !n.trim().is_empty()) {
                println!();
                println!("{}", notes.trim());
            }
        }
        Cmd::Quit => {
            let _: Value = c.call("quit", Value::Null).await.map_err(e)?;
        }
        Cmd::Settings { action } => {
            let cur: Value = c.call("settings.get", Value::Null).await.map_err(e)?;
            match action {
                SettingsCmd::Get { key: None } => println!("{}", serde_json::to_string_pretty(&cur).unwrap_or_default()),
                SettingsCmd::Get { key: Some(k) } => {
                    let v = cur.get(&k).ok_or_else(|| format!("no setting named {k}"))?;
                    println!("{}", serde_json::to_string_pretty(v).unwrap_or_default());
                }
                SettingsCmd::Set { key, value } => {
                    let old = cur.get(&key).ok_or_else(|| format!("no setting named {key} (see `sdm-cli settings get`)"))?;
                    let new = setting_value(old, &value)?;
                    let mut all = cur.clone();
                    all[key.as_str()] = new;
                    let saved: Value = c.call("settings.set", all).await.map_err(e)?;
                    println!("{key} = {}", saved.get(&key).map(|v| v.to_string()).unwrap_or_default());
                }
            }
        }
        Cmd::Limit { id, rate } => {
            let ids: Vec<i64> = id.split(',').map(|x| x.trim().parse::<i64>().map_err(|_| format!("invalid id {x:?}"))).collect::<Result<_, _>>()?;
            let limit = match rate.trim().to_ascii_lowercase().as_str() {
                "off" | "none" | "0" => None,
                r => Some(parse_size(r)?),
            };
            let _: Value = c.call("set_limit", json!({ "ids": ids, "limit": limit })).await.map_err(e)?;
            println!("limit of {id}: {}", rate.trim());
        }
        Cmd::Seed { id, mode } => {
            let _: Value = c.call("torrent.set_seeding", json!({ "id": id, "mode": mode })).await.map_err(e)?;
            println!("seeding of {id}: {mode}");
        }
        Cmd::Locate { id, folder } => {
            let folder = std::path::absolute(&folder).unwrap_or(folder);
            let dir: String = c.call("locate", json!({ "id": id, "folder": folder })).await.map_err(e)?;
            println!("{id} now uses {dir}");
        }
        Cmd::Recheck { id } => {
            let _: Value = c.call("torrent.recheck", json!({ "id": id })).await.map_err(e)?;
            println!("checking the files of {id}; pieces that fail are downloaded again");
        }
        Cmd::Again { id } => {
            let _: Value = c.call("download_again", json!({ "id": id })).await.map_err(e)?;
            println!("downloading {id} again");
        }
        Cmd::Reannounce { id } => {
            let _: Value = c.call("torrent.reannounce", json!({ "id": id })).await.map_err(e)?;
            println!("asked the trackers of {id} for peers");
        }
        Cmd::Magnet { id } => {
            let m: String = c.call("torrent.magnet", json!({ "id": id })).await.map_err(e)?;
            println!("{m}");
        }
        Cmd::ExportTorrent { id, file } => {
            let file = std::path::absolute(&file).unwrap_or(file);
            let _: Value = c.call("torrent.export", json!({ "id": id, "path": file })).await.map_err(e)?;
            println!("saved {}", file.display());
        }
        Cmd::Trackers { id, remove_dead } => {
            if remove_dead {
                let n: u64 = c.call("torrent.remove_dead_trackers", json!({ "id": id })).await.map_err(e)?;
                println!("removed {n} trackers that don't work");
            }
            let d: Value = c.call("torrent.details", json!({ "id": id })).await.map_err(e)?;
            for t in d["status"]["trackers"].as_array().into_iter().flatten() {
                let state = match (t["working"].as_bool().unwrap_or(false), t["problem"].as_str().unwrap_or("none")) {
                    (true, _) => format!("working  seeds {}", t["seeds"].as_u64().map(|n| n.to_string()).unwrap_or_else(|| "?".into())),
                    (false, "gone") => "doesn't exist any more".into(),
                    (false, "parked") => "parked (no usable address)".into(),
                    (false, "no_answer") => "not answering".into(),
                    (false, "refused") => "refuses announces".into(),
                    (false, "not_tracker") => "not a tracker".into(),
                    (false, _) if t["fails"].as_u64().unwrap_or(0) == 0 => "not contacted yet".into(),
                    (false, _) => format!("failing: {}", t["message"].as_str().unwrap_or("")),
                };
                println!("{:<56} {state}", t["url"].as_str().unwrap_or(""));
            }
        }
        Cmd::TorrentStatus => {
            let n: sdm_proto::live::TorrentNetwork = c.call("torrent.network", Value::Null).await.map_err(e)?;
            if !n.running {
                println!("torrent engine: not running (it starts with the first torrent)");
            } else {
                let port = n.listen_port.map(|p| p.to_string()).unwrap_or_else(|| "-".into());
                println!("port:         {port}");
                if let Some(err) = &n.listen_error {
                    println!("listen error: {err}");
                }
                let reach = match (n.reachability.as_str(), n.mapped_by.as_deref(), n.external_port) {
                    ("mapped", by, ext) => format!("forwarded by the router ({}, outside port {})", by.unwrap_or("?"), ext.map(|p| p.to_string()).unwrap_or_default()),
                    ("reachable", ..) => "reachable (peers have connected in)".into(),
                    ("not_reachable", ..) => "not reachable from outside".into(),
                    ("mapped_unreached", ..) => "forwarded by the router, but no peer has connected in for 10 minutes: your provider may share one address among customers (CGNAT)".into(),
                    _ => "not known yet".into(),
                };
                println!("reachability: {reach}");
                println!("DHT nodes:    {}", n.dht_nodes);
            }
            println!("firewall:     {}", n.firewall.replace('_', " "));
        }
        _ => unreachable!(),
    }
    Ok(0)
}

async fn run(cli: Cli) -> Result<i32, String> {
    if !matches!(cli.cmd, Cmd::Get { .. } | Cmd::Resume { .. }) {
        return service_cmd(cli.cmd).await;
    }
    let mut cfg = ClientConfig::default();
    let mut opts = DownloadOptions::default();
    let job = match cli.cmd {
        Cmd::Get { url, output, name, connections, limit, headers, http2, proxy } => {
            cfg.allow_http2 = http2;
            cfg.proxy = proxy;
            opts.max_connections = connections.max(1);
            if let Some(l) = limit {
                opts.limiters.push(Arc::new(Limiter::new(parse_size(&l)?)));
            }
            let mut req = DownloadRequest::new(url, output);
            req.file_name = name;
            for h in headers {
                let (k, v) = h.split_once(':').ok_or(format!("invalid header: {h}"))?;
                req.headers.push((k.trim().to_string(), v.trim().to_string()));
            }
            Job::New(req)
        }
        Cmd::Resume { state, connections, limit } => {
            // (service commands were dispatched above)
            opts.max_connections = connections.max(1);
            if let Some(l) = limit {
                opts.limiters.push(Arc::new(Limiter::new(parse_size(&l)?)));
            }
            Job::Resume(SavedState::load(&state).map_err(|e| e.to_string())?)
        }
        _ => unreachable!(),
    };

    let client = build_client(&cfg).map_err(|e| e.to_string())?;
    let (tx, mut rx) = watch::channel(Progress::new(""));
    let cancel = CancellationToken::new();
    {
        let c = cancel.clone();
        tokio::spawn(async move {
            if tokio::signal::ctrl_c().await.is_ok() {
                eprintln!("\npausing...");
                c.cancel();
            }
        });
    }
    let json = cli.json;
    let printer = tokio::spawn(async move {
        let mut last_len: usize = 0;
        let mut ticker = tokio::time::interval(Duration::from_millis(500));
        loop {
            tokio::select! {
                ch = rx.changed() => if ch.is_err() { break },
                _ = ticker.tick() => {}
            }
            let p = rx.borrow().clone();
            if json {
                let mut p2 = p.clone();
                p2.segments.clear();
                println!("{}", serde_json_line(&p2));
                continue;
            }
            if p.phase == Phase::Downloading {
                let line = render(&p);
                let pad = last_len.saturating_sub(line.len());
                eprint!("\r{line}{}", " ".repeat(pad));
                last_len = line.len();
                let _ = std::io::stderr().flush();
            }
        }
        if !json {
            eprintln!();
        }
    });

    let started = std::time::Instant::now();
    let r = sdm_engine::run(client, job, opts, tx, cancel).await;
    let _ = printer.await;
    match r {
        Ok(Outcome::Completed { path, size }) => {
            let secs = started.elapsed().as_secs_f64().max(0.001);
            eprintln!(
                "saved {} ({}) in {:.1}s, avg {}/s",
                path.display(),
                human(size as f64),
                secs,
                human(size as f64 / secs)
            );
            Ok(0)
        }
        Ok(Outcome::Paused { state }) => {
            eprintln!(
                "paused at {}; resume with: sdm-cli resume \"{}\"",
                human(state.downloaded() as f64),
                state.state_path().display()
            );
            Ok(2)
        }
        Err(e) => Err(error_chain(&e)),
    }
}

fn error_chain(e: &dyn std::error::Error) -> String {
    let mut s = e.to_string();
    let mut cur = e.source();
    while let Some(c) = cur {
        let cs = c.to_string();
        if !s.contains(&cs) {
            s.push_str(": ");
            s.push_str(&cs);
        }
        cur = c.source();
    }
    s
}

fn serde_json_line(p: &Progress) -> String {
    // Avoid a direct serde_json dependency in the CLI by going through the engine's types.
    format!(
        "{{\"phase\":\"{:?}\",\"downloaded\":{},\"total\":{},\"speed\":{:.0},\"connections\":{}}}",
        p.phase,
        p.downloaded,
        p.total.map(|t| t.to_string()).unwrap_or_else(|| "null".into()),
        p.speed,
        p.connections
    )
}

#[cfg(test)]
mod tests {
    use super::{parse_size, setting_value};
    use serde_json::{Value, json};

    #[test]
    fn sizes_are_parsed_in_bytes() {
        assert_eq!(parse_size("0").unwrap(), 0);
        assert_eq!(parse_size("1048576").unwrap(), 1_048_576);
        assert_eq!(parse_size("500K").unwrap(), 500 * 1024);
        assert_eq!(parse_size("2M").unwrap(), 2 * 1024 * 1024);
        assert_eq!(parse_size(" 2m ").unwrap(), 2 * 1024 * 1024);
        assert_eq!(parse_size("1G").unwrap(), 1024 * 1024 * 1024);
        assert_eq!(parse_size("1.5M").unwrap(), 1_572_864);
        assert_eq!(parse_size("17179869183G").unwrap(), 17_179_869_183u64 << 30);
    }

    #[test]
    fn sizes_reject_negative_non_finite_and_overflowing_values() {
        for bad in [
            "-1",
            "-2M",
            "NaN",
            "nan",
            "inf",
            "-inf",
            "infinity",
            "1e100",
            "17179869184G",
            "18446744073709551616",
            "",
            "abc",
            "2X",
            "M",
        ] {
            assert!(parse_size(bad).is_err(), "{bad:?} should be rejected");
        }
    }

    #[test]
    fn values_take_the_type_of_the_setting() {
        assert_eq!(setting_value(&json!(true), "off").unwrap(), json!(false));
        assert_eq!(setting_value(&json!(false), "ON").unwrap(), json!(true));
        assert!(setting_value(&json!(true), "maybe").is_err());
        assert_eq!(setting_value(&json!(0), "51413").unwrap(), json!(51413));
        assert!(setting_value(&json!(0), "-1").is_err());
        assert_eq!(setting_value(&json!(1.0), "2,5").unwrap(), json!(2.5));
        assert_eq!(setting_value(&json!("prefer"), "require").unwrap(), json!("require"));
        assert_eq!(setting_value(&json!([]), "udp://a/announce, udp://b/announce,").unwrap(), json!(["udp://a/announce", "udp://b/announce"]));
        assert_eq!(setting_value(&Value::Null, r"C:\lists\level1.p2p").unwrap(), json!(r"C:\lists\level1.p2p"));
        assert_eq!(setting_value(&Value::Null, " ").unwrap(), Value::Null);
    }
}
