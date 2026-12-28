//! Managed helper tools (yt-dlp, ffmpeg, Deno) kept in `<data dir>/tools`.
//!
//! yt-dlp is downloaded on first use from its official GitHub release, verified against
//! the release's `SHA2-256SUMS`, and kept current with `yt-dlp -U` independently of SDM
//! releases (sites change weekly). ffmpeg is optional: found in the tools dir or PATH.
//! Deno is the JavaScript runtime yt-dlp needs for YouTube's challenges (yt-dlp's "EJS";
//! Deno is the runtime it enables by default). It is fetched on the first YouTube job and
//! put next to yt-dlp, where yt-dlp looks for it.

use crate::ytdlp::ToolNet;
use sdm_engine::{DownloadOptions, DownloadRequest, Error, Job, Outcome, Progress, Result, reqwest};
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};
use tokio::sync::watch;
use tokio_util::sync::CancellationToken;

const YTDLP_BASE: &str = "https://github.com/yt-dlp/yt-dlp/releases/latest/download/";

pub fn tools_dir() -> PathBuf {
    sdm_platform::data_dir().join("tools")
}

fn exe(name: &str) -> String {
    if cfg!(windows) { format!("{name}.exe") } else { name.to_string() }
}

fn ytdlp_asset() -> &'static str {
    if cfg!(windows) {
        "yt-dlp.exe"
    } else if cfg!(target_os = "macos") {
        "yt-dlp_macos"
    } else {
        "yt-dlp_linux"
    }
}

/// Search PATH for an executable.
pub fn which(name: &str) -> Option<PathBuf> {
    let file = exe(name);
    std::env::var_os("PATH").and_then(|paths| std::env::split_paths(&paths).map(|d| d.join(&file)).find(|p| p.is_file()))
}

pub fn find_ffmpeg() -> Option<PathBuf> {
    let local = tools_dir().join(exe("ffmpeg"));
    if local.is_file() { Some(local) } else { which("ffmpeg") }
}

pub fn ytdlp_path() -> PathBuf {
    tools_dir().join(exe("yt-dlp"))
}

/// Make sure yt-dlp is installed; download + verify it if not. Starts a background
/// self-update when the binary is older than three days. The update check uses yt-dlp's
/// own network defaults; prefer [`ensure_ytdlp_with`] with the download's network policy.
pub async fn ensure_ytdlp(client: &reqwest::Client) -> Result<PathBuf> {
    ensure_ytdlp_with(client, &ToolNet::default()).await
}

/// [`ensure_ytdlp`], with the self-update going through `net` (proxy, bound adapter).
pub async fn ensure_ytdlp_with(client: &reqwest::Client, net: &ToolNet) -> Result<PathBuf> {
    let path = ytdlp_path();
    if !path.is_file() {
        // One install at a time; a second caller finds the first one's result.
        let _g = INSTALL_LOCK.lock().await;
        if !path.is_file() {
            install_ytdlp(client, &path).await?;
        }
        return Ok(path);
    }
    let stale = std::fs::metadata(&path)
        .and_then(|m| m.modified())
        .ok()
        .and_then(|t| SystemTime::now().duration_since(t).ok())
        .is_some_and(|age| age > Duration::from_secs(3 * 86_400));
    if stale && update_due() {
        let p = path.clone();
        let args = net.args();
        tokio::spawn(async move { self_update(&p, &args).await });
    }
    Ok(path)
}

const DENO_BASE: &str = "https://github.com/denoland/deno/releases/latest/download/";
/// Reinstall the managed Deno after this long, so it stays above yt-dlp's minimum.
const DENO_MAX_AGE: Duration = Duration::from_secs(120 * 86_400);

/// The Deno release archive for this machine (the `deno` binary, not `denort`).
fn deno_asset() -> Option<&'static str> {
    Some(match (std::env::consts::OS, std::env::consts::ARCH) {
        ("windows", "x86_64") => "deno-x86_64-pc-windows-msvc.zip",
        ("windows", "aarch64") => "deno-aarch64-pc-windows-msvc.zip",
        ("macos", "x86_64") => "deno-x86_64-apple-darwin.zip",
        ("macos", "aarch64") => "deno-aarch64-apple-darwin.zip",
        ("linux", "x86_64") => "deno-x86_64-unknown-linux-gnu.zip",
        ("linux", "aarch64") => "deno-aarch64-unknown-linux-gnu.zip",
        _ => return None,
    })
}

/// The managed Deno, next to yt-dlp.
pub fn deno_path() -> PathBuf {
    tools_dir().join(exe("deno"))
}

/// The JavaScript runtime yt-dlp will use: the managed Deno, else one on PATH.
pub fn find_deno() -> Option<PathBuf> {
    let local = deno_path();
    if local.is_file() { Some(local) } else { which("deno") }
}

/// Whether yt-dlp needs a JavaScript runtime for this page: YouTube (including
/// music.youtube.com, m.youtube.com, youtu.be links and embeds).
pub fn needs_js_runtime(url: &str) -> bool {
    let Some(host) = url::Url::parse(url).ok().and_then(|u| u.host_str().map(str::to_ascii_lowercase)) else {
        return false;
    };
    ["youtube.com", "youtu.be", "youtube-nocookie.com"].iter().any(|d| host == *d || host.ends_with(&format!(".{d}")))
}

/// Before yt-dlp opens `url`: make sure the JavaScript runtime it needs is there.
/// Installs Deno on the first YouTube job. Never fails the job: without a runtime
/// yt-dlp still runs (with fewer formats, or a clear error of its own).
pub async fn ensure_js_runtime(client: &reqwest::Client, url: &str) {
    if !needs_js_runtime(url) {
        return;
    }
    let managed = deno_path();
    if managed.is_file() {
        let old = std::fs::metadata(&managed)
            .and_then(|m| m.modified())
            .ok()
            .and_then(|t| SystemTime::now().duration_since(t).ok())
            .is_some_and(|age| age > DENO_MAX_AGE);
        if old && update_due_deno() {
            let client = client.clone();
            tokio::spawn(async move {
                if let Err(e) = install_deno_from(&client, DENO_BASE, &tools_dir(), true).await {
                    tracing::warn!(error = %e, "Deno update failed; keeping the current one");
                }
            });
        }
        return;
    }
    if which("deno").is_some() {
        return;
    }
    tracing::info!("installing Deno: yt-dlp needs a JavaScript runtime for YouTube");
    if let Err(e) = install_deno_from(client, DENO_BASE, &tools_dir(), false).await {
        tracing::warn!(error = %e, "could not install Deno; YouTube may offer fewer formats or fail");
    }
}

/// At most one Deno update attempt per run of the service.
fn update_due_deno() -> bool {
    static STARTED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
    !STARTED.swap(true, std::sync::atomic::Ordering::Relaxed)
}

/// The SHA-256 in a release's checksum file: the one 64-hex-digit word in it. Deno's
/// `.sha256sum` files are PowerShell `Get-FileHash` output ("Hash : CBA8…"); the
/// `sha256sum` style ("cba8…  name") works too.
fn sha_in(text: &str) -> Option<String> {
    let mut found = text
        .split(|c: char| !c.is_ascii_hexdigit())
        .filter(|w| w.len() == 64);
    let sha = found.next()?;
    found.next().is_none().then(|| sha.to_ascii_lowercase())
}

/// Download Deno's release archive from `base`, verify it against its `.sha256sum`, and
/// put the `deno` binary in `dir`. `replace`: also when one is already there.
pub(crate) async fn install_deno_from(client: &reqwest::Client, base: &str, dir: &Path, replace: bool) -> Result<PathBuf> {
    let asset = deno_asset().ok_or_else(|| Error::Tool("no Deno build for this system".into()))?;
    let target = dir.join(exe("deno"));
    let _g = INSTALL_LOCK.lock().await;
    if target.is_file() && !replace {
        return Ok(target);
    }
    let sums = client
        .get(format!("{base}{asset}.sha256sum"))
        .send()
        .await?
        .error_for_status()?
        .text()
        .await?;
    let sha = sha_in(&sums).ok_or_else(|| Error::Tool(format!("no checksum in {asset}.sha256sum")))?;
    std::fs::create_dir_all(dir)?;
    let staging = dir.join(format!("staging-deno-{}", std::process::id()));
    std::fs::create_dir_all(&staging)?;
    let mut req = DownloadRequest::new(format!("{base}{asset}"), &staging);
    req.file_name = Some(asset.to_string());
    req.checksum = Some(format!("sha256:{sha}"));
    let (tx, _rx) = watch::channel(Progress::new(""));
    let r = sdm_engine::run(client.clone(), Job::New(req), DownloadOptions::default(), tx, CancellationToken::new()).await;
    let zip_path = match r {
        Ok(Outcome::Completed { path, .. }) => path,
        Ok(_) => {
            let _ = std::fs::remove_dir_all(&staging);
            return Err(Error::Tool("Deno download was interrupted".into()));
        }
        Err(e) => {
            let _ = std::fs::remove_dir_all(&staging);
            return Err(Error::Tool(format!("could not download Deno: {e}")));
        }
    };
    let (zp, out) = (zip_path.clone(), target.clone());
    let extracted = tokio::task::spawn_blocking(move || extract_deno(&zp, &out))
        .await
        .map_err(|e| Error::Io(std::io::Error::other(e)))?;
    let _ = std::fs::remove_dir_all(&staging);
    extracted.map_err(|e| Error::Tool(format!("could not extract Deno: {e}")))?;
    tracing::info!(path = %target.display(), "Deno installed");
    Ok(target)
}

/// Take the top-level `deno` binary out of the release archive, into `out`.
fn extract_deno(zip_path: &Path, out: &Path) -> std::io::Result<()> {
    let want = out.file_name().and_then(|n| n.to_str()).unwrap_or("deno").to_string();
    let mut z = zip::ZipArchive::new(std::fs::File::open(zip_path)?).map_err(std::io::Error::other)?;
    for i in 0..z.len() {
        let mut f = z.by_index(i).map_err(std::io::Error::other)?;
        // enclosed_name() rejects absolute paths and `..` (zip-slip).
        let Some(entry) = f.enclosed_name() else { continue };
        if entry.to_string_lossy() != want {
            continue;
        }
        let tmp = sdm_engine::filename::with_suffix(out, ".tmp");
        std::io::copy(&mut f, &mut std::fs::File::create(&tmp)?)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(0o755))?;
        }
        // A running deno.exe (another yt-dlp job) can't be replaced on Windows; keep it.
        if let Err(e) = std::fs::rename(&tmp, out) {
            let _ = std::fs::remove_file(&tmp);
            return Err(e);
        }
        return Ok(());
    }
    Err(std::io::Error::other(format!("{want} not found in the archive")))
}

/// Serializes tool installs (they share the tools folder and its staging folders).
static INSTALL_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

/// Whether to start a self-update now: at most one per [`UPDATE_RETRY`], so parallel
/// downloads don't each start one, and a failing check (offline, blocked) isn't retried
/// on every download.
fn update_due() -> bool {
    static LAST: std::sync::Mutex<Option<std::time::Instant>> = std::sync::Mutex::new(None);
    let mut last = LAST.lock().unwrap_or_else(|e| e.into_inner());
    if last.is_some_and(|t| t.elapsed() < UPDATE_RETRY) {
        return false;
    }
    *last = Some(std::time::Instant::now());
    true
}

const UPDATE_RETRY: Duration = Duration::from_secs(6 * 3600);

async fn self_update(path: &Path, net_args: &[String]) {
    let mut cmd = tokio::process::Command::new(path);
    cmd.args(["-U", "--update-to", "stable"])
        .args(net_args)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .kill_on_drop(true);
    no_window(&mut cmd);
    match cmd.status().await {
        Ok(s) if s.success() => {
            // Touch so we don't re-check for another three days even if already current.
            let _ = std::fs::File::options().append(true).open(path).and_then(|f| f.set_modified(SystemTime::now()));
            tracing::info!("yt-dlp update check done");
        }
        r => tracing::warn!(?r, "yt-dlp self-update failed"),
    }
}

async fn install_ytdlp(client: &reqwest::Client, path: &Path) -> Result<()> {
    let asset = ytdlp_asset();
    tracing::info!("installing yt-dlp from the official GitHub release");
    let sums = client
        .get(format!("{YTDLP_BASE}SHA2-256SUMS"))
        .send()
        .await?
        .error_for_status()?
        .text()
        .await?;
    let sha = sums
        .lines()
        .find_map(|l| {
            let (h, n) = l.split_once(char::is_whitespace)?;
            (n.trim().trim_start_matches('*') == asset).then(|| h.trim().to_string())
        })
        .ok_or_else(|| Error::Tool(format!("{asset} not listed in SHA2-256SUMS")))?;

    // Download with our own engine into a private staging folder; it verifies the hash.
    let dir = tools_dir();
    let staging = dir.join(format!("staging-{}", std::process::id()));
    std::fs::create_dir_all(&staging)?;
    let mut req = DownloadRequest::new(format!("{YTDLP_BASE}{asset}"), &staging);
    req.file_name = Some(asset.to_string());
    req.checksum = Some(format!("sha256:{sha}"));
    let (tx, _rx) = watch::channel(Progress::new(""));
    let r = sdm_engine::run(client.clone(), Job::New(req), DownloadOptions::default(), tx, CancellationToken::new()).await;
    let downloaded = match r {
        Ok(Outcome::Completed { path, .. }) => path,
        Ok(_) => return Err(Error::Tool("yt-dlp download was interrupted".into())),
        Err(e) => {
            let _ = std::fs::remove_dir_all(&staging);
            return Err(Error::Tool(format!("could not install yt-dlp: {e}")));
        }
    };
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&downloaded, std::fs::Permissions::from_mode(0o755))?;
    }
    std::fs::rename(&downloaded, path)?;
    let _ = std::fs::remove_dir_all(&staging);
    Ok(())
}

const FFMPEG_BASE: &str = "https://github.com/BtbN/FFmpeg-Builds/releases/download/latest/";
const FFMPEG_ZIP: &str = "ffmpeg-master-latest-win64-lgpl.zip";

/// Download the LGPL ffmpeg build (Windows), verify it against the release's
/// `checksums.sha256`, and extract `ffmpeg.exe` / `ffprobe.exe` into the tools folder.
pub async fn install_ffmpeg(client: &reqwest::Client) -> Result<PathBuf> {
    if !cfg!(windows) {
        return which("ffmpeg").ok_or_else(|| Error::Tool("install ffmpeg with your package manager".into()));
    }
    // Two installs at once would share the staging folder and overwrite each other.
    let _g = INSTALL_LOCK.lock().await;
    let sums = client
        .get(format!("{FFMPEG_BASE}checksums.sha256"))
        .send()
        .await?
        .error_for_status()?
        .text()
        .await?;
    let sha = sums
        .lines()
        .find_map(|l| {
            let (h, n) = l.split_once(char::is_whitespace)?;
            (n.trim().trim_start_matches('*') == FFMPEG_ZIP).then(|| h.trim().to_string())
        })
        .ok_or_else(|| Error::Tool(format!("{FFMPEG_ZIP} not listed in checksums.sha256")))?;
    let dir = tools_dir();
    let staging = dir.join(format!("staging-ffmpeg-{}", std::process::id()));
    std::fs::create_dir_all(&staging)?;
    let mut req = DownloadRequest::new(format!("{FFMPEG_BASE}{FFMPEG_ZIP}"), &staging);
    req.file_name = Some(FFMPEG_ZIP.into());
    req.checksum = Some(format!("sha256:{sha}"));
    let (tx, _rx) = watch::channel(Progress::new(""));
    let r = sdm_engine::run(client.clone(), Job::New(req), DownloadOptions::default(), tx, CancellationToken::new()).await;
    let zip_path = match r {
        Ok(Outcome::Completed { path, .. }) => path,
        Ok(_) => return Err(Error::Tool("ffmpeg download was interrupted".into())),
        Err(e) => {
            let _ = std::fs::remove_dir_all(&staging);
            return Err(Error::Tool(format!("could not download ffmpeg: {e}")));
        }
    };
    let dir2 = dir.clone();
    let extracted = tokio::task::spawn_blocking(move || extract_bins(&zip_path, &dir2))
    .await
    .map_err(|e| Error::Io(std::io::Error::other(e)))?;
    let _ = std::fs::remove_dir_all(&staging);
    extracted.map_err(|e| Error::Tool(format!("could not extract ffmpeg: {e}")))
}

/// Extract `bin/ffmpeg.exe` and `bin/ffprobe.exe` from the release archive into `dir2`.
fn extract_bins(zip_path: &Path, dir2: &Path) -> std::io::Result<PathBuf> {
        let mut z = zip::ZipArchive::new(std::fs::File::open(zip_path)?).map_err(std::io::Error::other)?;
        let mut ffmpeg = None;
        for i in 0..z.len() {
            let mut f = z.by_index(i).map_err(std::io::Error::other)?;
            // enclosed_name() rejects absolute paths and `..` (zip-slip).
            let Some(entry) = f.enclosed_name() else { continue };
            let name = entry.to_string_lossy().replace('\\', "/");
            let Some(base) = bin_entry(&name) else { continue };
            if base != "ffmpeg.exe" && base != "ffprobe.exe" {
                continue;
            }
            let out = dir2.join(base);
            let tmp = sdm_engine::filename::with_suffix(&out, ".tmp");
            std::io::copy(&mut f, &mut std::fs::File::create(&tmp)?)?;
            std::fs::rename(&tmp, &out)?;
            if base == "ffmpeg.exe" {
                ffmpeg = Some(out);
            }
        }
        ffmpeg.ok_or_else(|| std::io::Error::other("ffmpeg.exe not found in the archive"))
}

/// `ffmpeg-master-latest-win64-lgpl/bin/ffmpeg.exe` -> `ffmpeg.exe`
fn bin_entry(path: &str) -> Option<&str> {
    let (dir, file) = path.rsplit_once('/')?;
    (dir.ends_with("/bin") || dir == "bin").then_some(file)
}

/// Kills a child process and everything it started (yt-dlp's ffmpeg) when dropped:
/// a Windows job object with `KILL_ON_JOB_CLOSE`. Elsewhere (or if Windows refuses) it
/// does nothing and only the child itself is killed.
pub(crate) struct KillTree {
    #[cfg(windows)]
    job: Option<windows::Win32::Foundation::HANDLE>,
}

impl KillTree {
    pub(crate) fn new(child: &tokio::process::Child) -> Option<KillTree> {
        #[cfg(windows)]
        {
            use windows::Win32::Foundation::{CloseHandle, HANDLE};
            use windows::Win32::System::JobObjects::{
                AssignProcessToJobObject, CreateJobObjectW, JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE, JOBOBJECT_EXTENDED_LIMIT_INFORMATION,
                JobObjectExtendedLimitInformation, SetInformationJobObject,
            };
            let process = HANDLE(child.raw_handle()?);
            // SAFETY: plain Win32 calls; `info` outlives the call that reads it, and the
            // job handle is closed exactly once (here on failure, else in Drop).
            unsafe {
                let job = CreateJobObjectW(None, windows::core::PCWSTR::null()).ok()?;
                let mut info = JOBOBJECT_EXTENDED_LIMIT_INFORMATION::default();
                info.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
                let set = SetInformationJobObject(
                    job,
                    JobObjectExtendedLimitInformation,
                    &info as *const _ as *const core::ffi::c_void,
                    std::mem::size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as u32,
                );
                if let Err(e) = set.and_then(|_| AssignProcessToJobObject(job, process)) {
                    tracing::debug!(error = %e, "no job object for the helper process");
                    let _ = CloseHandle(job);
                    return None;
                }
                Some(KillTree { job: Some(job) })
            }
        }
        #[cfg(not(windows))]
        {
            let _ = child;
            None
        }
    }
}

impl Drop for KillTree {
    fn drop(&mut self) {
        #[cfg(windows)]
        if let Some(job) = self.job.take() {
            // SAFETY: our own handle; closing the last one kills every process in the job.
            let _ = unsafe { windows::Win32::Foundation::CloseHandle(job) };
        }
    }
}

// SAFETY: a job handle is a kernel handle usable from any thread.
unsafe impl Send for KillTree {}
unsafe impl Sync for KillTree {}

/// A yt-dlp command: UTF-8 output, no console window, and the tools folder first on
/// PATH so yt-dlp finds the managed helpers (Deno) on every system.
pub(crate) fn ytdlp_command(exe: &Path) -> tokio::process::Command {
    let mut cmd = tokio::process::Command::new(exe);
    let mut dirs = vec![tools_dir()];
    if let Some(path) = std::env::var_os("PATH") {
        dirs.extend(std::env::split_paths(&path));
    }
    if let Ok(joined) = std::env::join_paths(dirs) {
        cmd.env("PATH", joined);
    }
    // Paths must come back exactly (yt-dlp uses full-width substitutes like '？' on Windows).
    cmd.env("PYTHONIOENCODING", "utf-8").env("PYTHONUTF8", "1");
    no_window(&mut cmd);
    cmd
}

/// The browser's cookies for a page, as the Netscape cookies.txt yt-dlp reads with
/// `--cookies` (a Cookie header is deprecated there: yt-dlp can't tell which site it is
/// for). The file is private to this job and deleted when this is dropped.
pub(crate) struct CookieFile {
    pub path: PathBuf,
}

impl CookieFile {
    /// Take the Cookie header out of `headers` and write it for `url`'s site into `dir`.
    pub(crate) fn take(headers: &mut Vec<(String, String)>, url: &str, dir: &Path) -> Option<CookieFile> {
        let i = headers.iter().position(|(k, _)| k.eq_ignore_ascii_case("cookie"))?;
        let (_, value) = headers.remove(i);
        let domain = cookie_domain(url)?;
        let expires = SystemTime::now().duration_since(SystemTime::UNIX_EPOCH).ok()?.as_secs() + 7 * 86_400;
        let text = netscape_cookies(&value, &domain, expires)?;
        sweep_temp_files(dir, "cookies-", ".txt");
        static N: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let n = N.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let path = dir.join(format!("cookies-{}-{n}.txt", std::process::id()));
        std::fs::create_dir_all(dir).ok()?;
        std::fs::write(&path, text).ok()?;
        Some(CookieFile { path })
    }
}

impl Drop for CookieFile {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.path);
    }
}

/// Private per-run files (cookies, page readings) a crashed run left behind: older than a day.
pub(crate) fn sweep_temp_files(dir: &Path, prefix: &str, ext: &str) {
    let Ok(rd) = std::fs::read_dir(dir) else { return };
    for e in rd.flatten() {
        let name = e.file_name().to_string_lossy().into_owned();
        if !(name.starts_with(prefix) && name.ends_with(ext)) {
            continue;
        }
        let old = e
            .metadata()
            .and_then(|m| m.modified())
            .ok()
            .and_then(|t| SystemTime::now().duration_since(t).ok())
            .is_some_and(|age| age > Duration::from_secs(86_400));
        if old {
            let _ = std::fs::remove_file(e.path());
        }
    }
}

/// The cookie domain for a page: its host without "www.", with subdomains (".site.com").
/// YouTube's short and embed hosts get YouTube's own cookies.
fn cookie_domain(url: &str) -> Option<String> {
    let host = url::Url::parse(url).ok()?.host_str()?.to_ascii_lowercase();
    if needs_js_runtime(url) {
        return Some(".youtube.com".into());
    }
    let host = host.strip_prefix("www.").unwrap_or(&host);
    Some(if host.parse::<std::net::IpAddr>().is_ok() || host.starts_with('[') { host.to_string() } else { format!(".{host}") })
}

/// `a=1; b=2` as cookies.txt lines for `domain`. None when nothing usable is in it.
fn netscape_cookies(header: &str, domain: &str, expires: u64) -> Option<String> {
    let mut out = String::from("# Netscape HTTP Cookie File\n");
    let sub = if domain.starts_with('.') { "TRUE" } else { "FALSE" };
    let mut any = false;
    for pair in header.split(';') {
        let Some((name, value)) = pair.split_once('=') else { continue };
        let (name, value) = (name.trim(), value.trim());
        if name.is_empty() || [name, value].iter().any(|s| s.contains(['\t', '\r', '\n'])) {
            continue;
        }
        out.push_str(&format!("{domain}\t{sub}\t/\tFALSE\t{expires}\t{name}\t{value}\n"));
        any = true;
    }
    any.then_some(out)
}

/// Put `--cookies <file>` before the `--` that ends yt-dlp's options.
pub(crate) fn add_cookies_arg(args: &mut Vec<String>, file: &CookieFile) {
    let at = args.iter().rposition(|a| a == "--").unwrap_or(args.len());
    args.splice(at..at, ["--cookies".to_string(), file.path.to_string_lossy().into_owned()]);
}

pub(crate) fn no_window(cmd: &mut tokio::process::Command) {
    #[cfg(windows)]
    cmd.creation_flags(0x0800_0000);
    #[cfg(not(windows))]
    let _ = cmd;
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    #[test]
    fn extracts_only_bins_and_rejects_traversal() {
        let d = tempfile::tempdir().unwrap();
        let zp = d.path().join("ff.zip");
        {
            let mut w = zip::ZipWriter::new(std::fs::File::create(&zp).unwrap());
            let o = zip::write::SimpleFileOptions::default();
            for (name, data) in [
                ("ffmpeg-x/bin/ffmpeg.exe", &b"FF"[..]),
                ("ffmpeg-x/bin/ffprobe.exe", b"FP"),
                ("ffmpeg-x/bin/ffplay.exe", b"NO"),
                ("ffmpeg-x/doc/readme.txt", b"NO"),
                ("../bin/evil.exe", b"NO"),
            ] {
                w.start_file(name, o).unwrap();
                w.write_all(data).unwrap();
            }
            w.finish().unwrap();
        }
        let out = d.path().join("tools");
        std::fs::create_dir_all(&out).unwrap();
        let ff = extract_bins(&zp, &out).unwrap();
        assert_eq!(std::fs::read(ff).unwrap(), b"FF");
        assert_eq!(std::fs::read(out.join("ffprobe.exe")).unwrap(), b"FP");
        assert!(!out.join("ffplay.exe").exists());
        assert!(!d.path().join("bin").exists());
        assert_eq!(bin_entry("a/bin/x.exe"), Some("x.exe"));
        assert_eq!(bin_entry("a/lib/x.exe"), None);
    }

    #[test]
    fn youtube_needs_a_js_runtime() {
        for u in ["https://www.youtube.com/watch?v=x", "https://youtu.be/x", "https://music.youtube.com/watch?v=x", "https://m.youtube.com/shorts/x", "https://www.youtube-nocookie.com/embed/x"] {
            assert!(needs_js_runtime(u), "{u}");
        }
        for u in ["https://vimeo.com/1", "https://notyoutube.com/x", "https://youtube.com.evil.example/x", "not a url"] {
            assert!(!needs_js_runtime(u), "{u}");
        }
    }

    #[test]
    fn checksum_files_in_both_styles() {
        let h = "CBA84B26E0DF5AE7F74FC66B86A95B866872A86292EBD84FA1E959927EDD93BF";
        let ps = format!("\r\nAlgorithm : SHA256\r\nHash      : {h}\r\nPath      : C:\\a\\deno\\deno-x86_64-pc-windows-msvc.zip\r\n\r\n");
        assert_eq!(sha_in(&ps).as_deref(), Some(h.to_ascii_lowercase().as_str()));
        assert_eq!(sha_in(&format!("{}  deno.zip\n", h.to_ascii_lowercase())).as_deref(), Some(h.to_ascii_lowercase().as_str()));
        assert_eq!(sha_in("Hash : 1234"), None, "too short");
        assert_eq!(sha_in(&format!("{h}\n{h}")), None, "two hashes: which one?");
    }

    #[test]
    fn cookies_become_a_private_cookie_file() {
        let t = netscape_cookies("SID=abc; PREF=f1=50000000&tz=UTC; bad; =x; A=b=c", ".youtube.com", 2_000_000_000).unwrap();
        let lines: Vec<&str> = t.lines().collect();
        assert_eq!(lines[0], "# Netscape HTTP Cookie File");
        assert_eq!(lines[1], ".youtube.com\tTRUE\t/\tFALSE\t2000000000\tSID\tabc");
        assert_eq!(lines[2], ".youtube.com\tTRUE\t/\tFALSE\t2000000000\tPREF\tf1=50000000&tz=UTC");
        assert_eq!(lines[3], ".youtube.com\tTRUE\t/\tFALSE\t2000000000\tA\tb=c");
        assert_eq!(lines.len(), 4);
        assert!(netscape_cookies("novalue; ;", ".x.com", 1).is_none());
        assert!(netscape_cookies("a=b\tc", ".x.com", 1).is_none(), "a tab would break the line");

        assert_eq!(cookie_domain("https://youtu.be/x").as_deref(), Some(".youtube.com"));
        assert_eq!(cookie_domain("https://www.vimeo.com/1").as_deref(), Some(".vimeo.com"));
        assert_eq!(cookie_domain("http://127.0.0.1:8080/v").as_deref(), Some("127.0.0.1"));

        let d = tempfile::tempdir().unwrap();
        let mut headers = vec![("User-Agent".to_string(), "UA".to_string()), ("Cookie".to_string(), "SID=abc".to_string())];
        let f = CookieFile::take(&mut headers, "https://www.youtube.com/watch?v=x", d.path()).unwrap();
        assert_eq!(headers, [("User-Agent".to_string(), "UA".to_string())], "the header is not sent as well");
        assert!(std::fs::read_to_string(&f.path).unwrap().contains("\tSID\tabc"));
        let mut args = vec!["-J".to_string(), "--".to_string(), "https://www.youtube.com/watch?v=x".to_string()];
        add_cookies_arg(&mut args, &f);
        assert_eq!(args[1..3], ["--cookies".to_string(), f.path.to_string_lossy().into_owned()]);
        assert_eq!(args[3], "--");
        let path = f.path.clone();
        drop(f);
        assert!(!path.exists(), "deleted after the job");
        assert!(CookieFile::take(&mut vec![], "https://x.com/", d.path()).is_none());
    }

    fn deno_release(dir: &Path, body: &[u8], sha_override: Option<&str>) {
        use sha2::Digest;
        let asset = deno_asset().unwrap();
        let zp = dir.join(asset);
        {
            let mut w = zip::ZipWriter::new(std::fs::File::create(&zp).unwrap());
            let o = zip::write::SimpleFileOptions::default();
            w.start_file(exe("deno"), o).unwrap();
            w.write_all(body).unwrap();
            w.start_file("../evil.exe", o).unwrap();
            w.write_all(b"NO").unwrap();
            w.finish().unwrap();
        }
        let sha = sha_override.map(str::to_string).unwrap_or_else(|| hex::encode_upper(sha2::Sha256::digest(std::fs::read(&zp).unwrap())));
        std::fs::write(dir.join(format!("{asset}.sha256sum")), format!("\r\nAlgorithm : SHA256\r\nHash      : {sha}\r\nPath      : C:\\a\\{asset}\r\n")).unwrap();
    }

    #[tokio::test]
    async fn deno_is_installed_verified_and_only_once() {
        let server = sdm_testserver::Server::start().await;
        let rel = tempfile::tempdir().unwrap();
        server.serve_dir(rel.path());
        let base = server.url("/files/");
        let client = reqwest::Client::new();
        let tools = tempfile::tempdir().unwrap();

        deno_release(rel.path(), b"DENO-1", None);
        let p = install_deno_from(&client, &base, tools.path(), false).await.unwrap();
        assert_eq!(p, tools.path().join(exe("deno")));
        assert_eq!(std::fs::read(&p).unwrap(), b"DENO-1");
        assert!(!tools.path().parent().unwrap().join("evil.exe").exists());
        let leftovers: Vec<_> = std::fs::read_dir(tools.path()).unwrap().flatten().map(|e| e.file_name()).collect();
        assert_eq!(leftovers.len(), 1, "only deno stays: {leftovers:?}");

        // Already there: not fetched again, unless replacing (the periodic update).
        deno_release(rel.path(), b"DENO-2", None);
        install_deno_from(&client, &base, tools.path(), false).await.unwrap();
        assert_eq!(std::fs::read(&p).unwrap(), b"DENO-1");
        install_deno_from(&client, &base, tools.path(), true).await.unwrap();
        assert_eq!(std::fs::read(&p).unwrap(), b"DENO-2");

        // A file that doesn't match its checksum is never installed.
        let fresh = tempfile::tempdir().unwrap();
        deno_release(rel.path(), b"TAMPERED", Some(&"AB".repeat(32)));
        assert!(install_deno_from(&client, &base, fresh.path(), false).await.is_err());
        assert!(!fresh.path().join(exe("deno")).exists());
        assert_eq!(std::fs::read_dir(fresh.path()).unwrap().count(), 0, "staging removed");
    }
}
