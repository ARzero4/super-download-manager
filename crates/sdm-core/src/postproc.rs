//! Post-download actions (roadmap 4.3): run after a download completed and passed the
//! security scan. One worker runs jobs in order, so two big extractions don't fight
//! over the disk.
//!
//! A failing action is reported (activity event, log) but never marks the download
//! failed: the file itself downloaded fine.
//!
//! Multi-part sets (`x.part01.rar` … `x.part76.rar`, `x.7z.001` …): Extract on one part
//! waits until no other part of the set is still downloading and every numbered part is
//! on disk, then extracts the set once (from the first volume) and, if asked, deletes all
//! of its parts. A later part that finishes picks up the wait even if it has no Extract
//! action itself. The wait list lives in the worker ([`Sets`]); a restart forgets it.

use crate::Manager;
use crate::archive;
use sdm_engine::reqwest;
use sdm_proto::{DownloadInfo, PostAction, Settings, Status, volumes};
use std::collections::HashMap;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, SystemTime};
use tokio::sync::mpsc;

/// What the platform layer provides (kept out of core so tests can stub it).
#[derive(Clone)]
pub struct Env {
    pub client: reqwest::Client,
    /// Open a file with its default app.
    pub open: fn(&Path) -> io::Result<()>,
    pub free_space: fn(&Path) -> Option<u64>,
}

/// The result of one action.
#[derive(Debug, Clone, PartialEq)]
pub struct Report {
    pub action: &'static str,
    pub ok: bool,
    pub message: String,
}

/// Start the worker; send finished downloads (after the scan) to the returned queue.
pub fn spawn_worker(m: Arc<Manager>, env: Env) -> mpsc::UnboundedSender<DownloadInfo> {
    let (tx, mut rx) = mpsc::unbounded_channel::<DownloadInfo>();
    tokio::spawn(async move {
        // Sets waiting for their last part survive a restart.
        let mut sets = Sets::with_waiting(m.saved_waiting_sets());
        while let Some(d) = rx.recv().await {
            let mut actions = m.post_actions(d.id);
            if !actions.iter().any(|a| matches!(a, PostAction::Extract { .. }))
                && let Some(delete) = sets.waiting_on(&d)
            {
                actions.push(PostAction::Extract { delete_archive: delete });
            }
            if actions.is_empty() {
                continue;
            }
            let settings = m.settings();
            // Only an Extract looks at the other downloads, and only at unfinished ones.
            let others = if actions.iter().any(|a| matches!(a, PostAction::Extract { .. })) { m.unfinished() } else { Vec::new() };
            let before = sets.waiting_list();
            // The manager's client as it is now: bound to the chosen adapter, and refusing
            // every request while the kill switch holds (webhooks included).
            let env = Env { client: m.http_client(), ..env.clone() };
            let (reports, path) = run_in(&d, &actions, &settings, &env, &others, &mut sets).await;
            let after = sets.waiting_list();
            if after != before {
                m.save_waiting_sets(&after);
            }
            if let Some(p) = path.filter(|p| d.file_path.as_deref() != Some(&*p.to_string_lossy())) {
                m.set_file_path(d.id, &p);
            }
            for r in reports {
                if r.ok {
                    tracing::info!(id = d.id, action = r.action, "{}", r.message);
                } else {
                    tracing::warn!(id = d.id, action = r.action, "{}", r.message);
                }
                m.post_activity(d.id, r.message, !r.ok);
            }
        }
    });
    tx
}

/// A set an Extract waits on, as saved in the catalog.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct WaitingSet {
    pub dir: String,
    pub key: String,
    pub delete: bool,
}

/// Multi-part sets the worker knows about.
#[derive(Debug, Default)]
pub struct Sets {
    /// Sets an Extract is waiting on: (folder, set key) → delete the parts afterwards.
    waiting: HashMap<(PathBuf, String), bool>,
    /// Sets already extracted, with the newest part's modification time then, so two
    /// parts finishing together don't extract the set twice.
    done: HashMap<(PathBuf, String), SystemTime>,
}

impl Sets {
    /// Sets saved by an earlier run (see [`Sets::waiting_list`]).
    pub fn with_waiting(list: Vec<WaitingSet>) -> Self {
        let waiting = list.into_iter().map(|w| ((PathBuf::from(w.dir), w.key), w.delete)).collect();
        Self { waiting, done: HashMap::new() }
    }

    /// The sets an Extract is waiting on, to keep across a restart.
    pub fn waiting_list(&self) -> Vec<WaitingSet> {
        let mut v: Vec<WaitingSet> = self
            .waiting
            .iter()
            .map(|((dir, key), &delete)| WaitingSet { dir: dir.to_string_lossy().into_owned(), key: key.clone(), delete })
            .collect();
        v.sort_by(|a, b| (&a.dir, &a.key).cmp(&(&b.dir, &b.key)));
        v
    }

    /// If `d` is a part of a set that an Extract is waiting on: whether to delete the parts.
    pub fn waiting_on(&self, d: &DownloadInfo) -> Option<bool> {
        let path = PathBuf::from(d.file_path.as_deref()?);
        let v = volumes::parse(&path.file_name()?.to_string_lossy())?;
        self.waiting.get(&(path.parent()?.to_path_buf(), v.key())).copied()
    }
}

/// Where a set stands, seen from one of its parts.
enum SetState {
    /// Other parts are still downloading.
    Pending(usize),
    /// Nothing is downloading, but these parts aren't on disk.
    Missing(Vec<String>),
    /// All numbered parts are on disk, in order.
    Ready(Vec<PathBuf>),
}

/// The parts of `v`'s set in `dir`, by scanning the folder.
fn set_on_disk(dir: &Path, v: &volumes::Volume) -> Vec<(PathBuf, volumes::Volume)> {
    let key = v.key();
    let Ok(rd) = std::fs::read_dir(dir) else { return Vec::new() };
    let mut out: Vec<(PathBuf, volumes::Volume)> = rd
        .filter_map(Result::ok)
        .filter(|e| e.file_type().is_ok_and(|t| t.is_file()))
        .filter_map(|e| {
            let p = volumes::parse(&e.file_name().to_string_lossy())?;
            (p.key() == key).then(|| (e.path(), p))
        })
        .collect();
    out.sort_by_key(|(_, p)| p.index.unwrap_or(u32::MAX));
    out
}

fn set_state(d: &DownloadInfo, dir: &Path, v: &volumes::Volume, others: &[DownloadInfo]) -> SetState {
    let key = v.key();
    let same_set = |name: &str| volumes::parse(name).is_some_and(|p| p.key() == key);
    let mut pending: Vec<String> = others
        .iter()
        .filter(|o| o.id != d.id && o.status != Status::Completed)
        .filter(|o| o.dest_dir == d.dest_dir || Path::new(&o.dest_dir) == dir)
        .filter_map(|o| o.file_name.as_deref().filter(|n| same_set(n)).map(|n| n.to_lowercase()))
        .collect();
    // Unfinished files of the set that the list doesn't know about.
    if let Ok(rd) = std::fs::read_dir(dir) {
        for e in rd.filter_map(Result::ok) {
            let name = e.file_name().to_string_lossy().into_owned();
            if let Some(n) = name.strip_suffix(sdm_engine::state::PART_SUFFIX).filter(|n| same_set(n)) {
                pending.push(n.to_lowercase());
            }
        }
    }
    pending.sort();
    pending.dedup();
    if !pending.is_empty() {
        return SetState::Pending(pending.len());
    }
    let parts = set_on_disk(dir, v);
    let have: std::collections::BTreeSet<u32> = parts.iter().filter_map(|(_, p)| p.index).collect();
    let top = have.last().copied().unwrap_or(0);
    let mut missing: Vec<String> = (0..=top).filter(|i| !have.contains(i)).map(|i| v.name_of(Some(i))).collect();
    if v.scheme == volumes::Scheme::ZipSpanned && !parts.iter().any(|(_, p)| p.index.is_none()) {
        missing.push(v.name_of(None));
    }
    if missing.is_empty() { SetState::Ready(parts.into_iter().map(|(p, _)| p).collect()) } else { SetState::Missing(missing) }
}

fn newest(parts: &[PathBuf]) -> SystemTime {
    parts.iter().filter_map(|p| std::fs::metadata(p).and_then(|m| m.modified()).ok()).max().unwrap_or(SystemTime::UNIX_EPOCH)
}

/// Extract on one part of a multi-part set. `Ok(None)` = nothing to say yet.
#[allow(clippy::too_many_arguments)]
async fn extract_part(
    d: &DownloadInfo,
    cur: &Path,
    v: volumes::Volume,
    delete: bool,
    s: &Settings,
    env: &Env,
    others: &[DownloadInfo],
    sets: &mut Sets,
) -> (Result<Option<String>, String>, bool) {
    let dir = cur.parent().unwrap_or(Path::new(".")).to_path_buf();
    let slot = (dir.clone(), v.key());
    let delete = delete || sets.waiting.get(&slot).copied().unwrap_or(false);
    let set_name = v.stem().to_string();
    if !cur.exists() && sets.done.contains_key(&slot) {
        // Extracted (and deleted) when another part of the set finished.
        return (Ok(None), true);
    }
    let parts = match set_state(d, &dir, &v, others) {
        SetState::Pending(n) => {
            tracing::debug!(set = %set_name, pending = n, "waiting for the rest of the set");
            sets.waiting.insert(slot, delete);
            return (Ok(None), false);
        }
        SetState::Missing(names) => {
            sets.waiting.insert(slot, delete);
            let more = if names.len() > 3 { format!(" and {} more", names.len() - 3) } else { String::new() };
            return (Err(format!("Can't extract {set_name} yet: missing {}{more}", names[..names.len().min(3)].join(", "))), false);
        }
        SetState::Ready(parts) => parts,
    };
    let stamp = newest(&parts);
    if sets.done.get(&slot).is_some_and(|t| *t >= stamp) {
        sets.waiting.remove(&slot);
        return (Ok(None), false);
    }
    let (list, pw, free) = (parts.clone(), s.archive_passwords.clone(), env.free_space);
    let res = tokio::task::spawn_blocking(move || archive::extract_set(&list, &pw, free))
        .await
        .unwrap_or_else(|e| Err(archive::ExtractError::Io(io::Error::other(e))));
    match res {
        Ok(x) => {
            sets.waiting.remove(&slot);
            sets.done.insert(slot, stamp);
            let mut msg = format!("Extracted {} file(s) from {set_name} ({} parts) to {}", x.files, parts.len(), x.dest.display());
            let mut gone = false;
            if delete {
                let failed: Vec<String> = parts.iter().filter_map(|p| std::fs::remove_file(p).err().map(|e| format!("{}: {e}", p.display()))).collect();
                gone = !cur.exists();
                if failed.is_empty() {
                    msg.push_str("; deleted the parts");
                } else {
                    msg.push_str(&format!("; couldn't delete {} part(s) ({})", failed.len(), failed[0]));
                }
            }
            (Ok(Some(msg)), gone)
        }
        Err(e @ archive::ExtractError::MissingVolume(_)) => {
            sets.waiting.insert(slot, delete);
            (Err(format!("Can't extract {set_name} yet: {e}")), false)
        }
        Err(e) => {
            sets.waiting.remove(&slot);
            (Err(format!("Couldn't extract {set_name}: {e}")), false)
        }
    }
}

/// Run `actions` in order. Returns one report per action and the file's final path
/// (changed by Move).
pub async fn run(d: &DownloadInfo, actions: &[PostAction], s: &Settings, env: &Env) -> (Vec<Report>, Option<PathBuf>) {
    run_in(d, actions, s, env, &[], &mut Sets::default()).await
}

/// [`run`], knowing the other downloads (to wait for the rest of a multi-part set) and
/// the sets seen so far.
pub async fn run_in(
    d: &DownloadInfo,
    actions: &[PostAction],
    s: &Settings,
    env: &Env,
    others: &[DownloadInfo],
    sets: &mut Sets,
) -> (Vec<Report>, Option<PathBuf>) {
    let mut path = d.file_path.as_deref().map(PathBuf::from);
    let mut out = Vec::new();
    let name = || d.display_name();
    for a in actions {
        let Some(cur) = path.clone() else {
            out.push(Report { action: a.name(), ok: false, message: format!("{}: the file is gone", name()) });
            continue;
        };
        let r = match a {
            PostAction::Open => (env.open)(&cur).map(|_| format!("Opened {}", name())).map_err(|e| format!("Couldn't open {}: {e}", name())),
            PostAction::Move { folder } | PostAction::Copy { folder } => {
                let moving = matches!(a, PostAction::Move { .. });
                match resolve_folder(folder, d, s) {
                    Err(e) => Err(e),
                    Ok(dir) => {
                        let src = cur.clone();
                        let res = tokio::task::spawn_blocking(move || move_or_copy(&src, &dir, moving)).await.unwrap_or_else(|e| Err(io::Error::other(e)));
                        match res {
                            Ok(dest) => {
                                let msg = format!("{} {} to {}", if moving { "Moved" } else { "Copied" }, name(), parent_of(&dest));
                                if moving {
                                    path = Some(dest);
                                }
                                Ok(msg)
                            }
                            Err(e) => Err(format!("Couldn't {} {}: {e}", if moving { "move" } else { "copy" }, name())),
                        }
                    }
                }
            }
            PostAction::Extract { delete_archive } => {
                let vol = cur.file_name().and_then(|n| volumes::parse(&n.to_string_lossy()));
                let dir = cur.parent().unwrap_or(Path::new("."));
                // A real set: more than one part on disk, or a part that isn't the first.
                let multi = vol.filter(|v| !v.is_entry() || set_on_disk(dir, v).len() > 1 || matches!(set_state(d, dir, v, others), SetState::Pending(_)));
                if let Some(v) = multi {
                    let (r, gone) = extract_part(d, &cur, v, *delete_archive, s, env, others, sets).await;
                    if gone {
                        path = None;
                    }
                    match r {
                        Ok(None) => continue,
                        Ok(Some(m)) => Ok(m),
                        Err(m) => Err(m),
                    }
                } else {
                    if archive::kind_of(&cur).is_none() {
                        // Not an archive: nothing to do, and not worth a message.
                        continue;
                    }
                    let (src, pw, free) = (cur.clone(), s.archive_passwords.clone(), env.free_space);
                    let res = tokio::task::spawn_blocking(move || archive::extract(&src, &pw, free))
                        .await
                        .unwrap_or_else(|e| Err(archive::ExtractError::Io(io::Error::other(e))));
                    match res {
                        Ok(x) => {
                            let mut msg = format!("Extracted {} file(s) from {} to {}", x.files, name(), x.dest.display());
                            if *delete_archive {
                                match std::fs::remove_file(&cur) {
                                    Ok(()) => {
                                        msg.push_str("; deleted the archive");
                                        path = None;
                                    }
                                    Err(e) => msg.push_str(&format!("; couldn't delete the archive: {e}")),
                                }
                            }
                            Ok(msg)
                        }
                        Err(e) => Err(format!("Couldn't extract {}: {e}", name())),
                    }
                }
            }
            PostAction::Run { program, args } => run_program(program, args, &cur, d, s).await,
            PostAction::Webhook { url } => webhook(&env.client, url, &cur, d).await,
        };
        out.push(match r {
            Ok(message) => Report { action: a.name(), ok: true, message },
            Err(message) => Report { action: a.name(), ok: false, message },
        });
    }
    (out, path)
}

fn parent_of(p: &Path) -> String {
    p.parent().map(|p| p.display().to_string()).unwrap_or_default()
}

fn input<'a>(d: &'a DownloadInfo) -> sdm_rules::Input<'a> {
    sdm_rules::Input {
        url: &d.url,
        name: d.file_name.as_deref(),
        size: d.total,
        mime: None,
        source: d.source.as_deref(),
        referrer: None,
        kind: &d.kind,
        category: &d.category,
        title: None,
    }
}

/// A folder template; relative folders are inside the download folder.
fn resolve_folder(template: &str, d: &DownloadInfo, s: &Settings) -> Result<PathBuf, String> {
    let rendered = sdm_rules::render(template.trim(), &input(d), &chrono::Local::now())?;
    let p = PathBuf::from(&rendered);
    if p.is_absolute() {
        return Ok(p);
    }
    let rel = sdm_rules::clean_folder(&rendered);
    if rel.is_empty() {
        return Err("no folder given".into());
    }
    Ok(Path::new(&s.download_dir).join(rel))
}

fn move_or_copy(src: &Path, dir: &Path, moving: bool) -> io::Result<PathBuf> {
    std::fs::create_dir_all(dir)?;
    let name = src.file_name().ok_or_else(|| io::Error::other("no file name"))?;
    let mut dest = dir.join(name);
    if dest == src {
        return Ok(dest);
    }
    if dest.exists() {
        let stem = src.file_stem().map(|s| s.to_string_lossy().into_owned()).unwrap_or_default();
        let ext = src.extension().map(|e| format!(".{}", e.to_string_lossy())).unwrap_or_default();
        dest = (2..).map(|n| dir.join(format!("{stem} ({n}){ext}"))).find(|p| !p.exists()).expect("free name");
    }
    if moving {
        if std::fs::rename(src, &dest).is_ok() {
            return Ok(dest);
        }
        // Another drive: copy, then remove the original.
        std::fs::copy(src, &dest)?;
        std::fs::remove_file(src)?;
    } else {
        std::fs::copy(src, &dest)?;
    }
    Ok(dest)
}

/// Programs must be allow-listed in Settings (a rule imported from someone else can't
/// run anything new). Arguments are passed as-is — no shell, so placeholders can't inject.
pub fn program_allowed(program: &str, s: &Settings) -> bool {
    let norm = |p: &str| p.trim().trim_matches('"').replace('/', "\\").to_lowercase();
    let want = norm(program);
    !want.is_empty() && s.allowed_programs.iter().any(|a| norm(a) == want)
}

/// `{path}` `{dir}` `{name}` `{url}` `{id}` `{size}` `{category}` in one argument.
pub fn expand_arg(arg: &str, path: &Path, d: &DownloadInfo) -> String {
    arg.replace("{path}", &path.to_string_lossy())
        .replace("{dir}", &parent_of(path))
        .replace("{name}", &path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default())
        .replace("{url}", &d.url)
        .replace("{id}", &d.id.to_string())
        .replace("{size}", &d.total.unwrap_or(d.downloaded).to_string())
        .replace("{category}", &d.category)
}

async fn run_program(program: &str, args: &[String], path: &Path, d: &DownloadInfo, s: &Settings) -> Result<String, String> {
    if !program_allowed(program, s) {
        return Err(format!("Not running {program}: add it to Settings › Rules › Allowed programs first"));
    }
    let mut cmd = tokio::process::Command::new(program.trim().trim_matches('"'));
    cmd.args(args.iter().map(|a| expand_arg(a, path, d)));
    cmd.stdin(std::process::Stdio::null()).stdout(std::process::Stdio::null()).stderr(std::process::Stdio::null());
    #[cfg(windows)]
    cmd.creation_flags(0x0800_0000); // CREATE_NO_WINDOW
    let mut child = cmd.spawn().map_err(|e| format!("Couldn't start {program}: {e}"))?;
    let exe = Path::new(program.trim().trim_matches('"')).file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
    match tokio::time::timeout(Duration::from_secs(600), child.wait()).await {
        Ok(Ok(st)) if st.success() => Ok(format!("Ran {exe}")),
        Ok(Ok(st)) => Err(format!("{exe} exited with code {}", st.code().unwrap_or(-1))),
        Ok(Err(e)) => Err(format!("{exe}: {e}")),
        Err(_) => Ok(format!("{exe} is still running after 10 minutes; not waiting any longer")),
    }
}

async fn webhook(client: &reqwest::Client, url: &str, path: &Path, d: &DownloadInfo) -> Result<String, String> {
    let u = url::Url::parse(url.trim()).map_err(|e| format!("Bad webhook address: {e}"))?;
    if !matches!(u.scheme(), "http" | "https") {
        return Err("Webhooks must use http:// or https://".into());
    }
    let body = serde_json::json!({
        "event": "download.completed",
        "id": d.id,
        "name": d.file_name,
        "path": path,
        "url": d.url,
        "size": d.total,
        "category": d.category,
        "completed_at": d.completed_at,
    });
    let mut last = String::new();
    for attempt in 0..3 {
        if attempt > 0 {
            tokio::time::sleep(Duration::from_secs(2 * attempt)).await;
        }
        let req = client
            .post(u.clone())
            .timeout(Duration::from_secs(15))
            .header("Content-Type", "application/json")
            .body(body.to_string());
        match req.send().await {
            Ok(r) if r.status().is_success() => return Ok(format!("Notified {}", u.host_str().unwrap_or(""))),
            Ok(r) if r.status().is_client_error() => return Err(format!("Webhook refused: HTTP {}", r.status().as_u16())),
            Ok(r) => last = format!("HTTP {}", r.status().as_u16()),
            Err(e) => last = e.to_string(),
        }
    }
    Err(format!("Webhook failed: {last}"))
}
