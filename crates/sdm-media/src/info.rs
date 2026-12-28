//! yt-dlp's reading of a video page (`yt-dlp -J`), kept for a while and shared.
//!
//! Reading a page is most of a yt-dlp download's wait: on YouTube about 10-20 s (the
//! page, the player script, the JS challenge, the format lists) before the first byte.
//! The quality list, the browser button's early lookup and the download that follows all
//! use one reading: the first caller runs it, callers during the run wait for it, later
//! ones get it at once, and the download hands it to yt-dlp (`--load-info-json`) so it
//! starts downloading straight away. The reading holds the stream links, which expire
//! (YouTube's after hours), so it is kept for [`TTL`] and a download that fails with it
//! is retried with a fresh reading.

use crate::tools;
use sdm_engine::{Error, Result, reqwest};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::{Arc, LazyLock, Mutex};
use std::time::{Duration, Instant};

/// How long a reading is reused.
pub const TTL: Duration = Duration::from_secs(20 * 60);
/// Readings kept at most (each is a few hundred KB of JSON).
const MAX: usize = 24;
/// yt-dlp gets this long to read a page.
const READ_TIMEOUT: Duration = Duration::from_secs(90);

type Reading = std::result::Result<Arc<Vec<u8>>, String>;

struct Slot {
    at: Instant,
    cell: tokio::sync::OnceCell<Reading>,
}

static CACHE: LazyLock<Mutex<HashMap<String, Arc<Slot>>>> = LazyLock::new(Default::default);

fn slot(url: &str) -> Arc<Slot> {
    let mut m = CACHE.lock().unwrap();
    m.retain(|_, s| s.at.elapsed() < TTL);
    if let Some(s) = m.get(url) {
        return s.clone();
    }
    if m.len() >= MAX
        && let Some(oldest) = m.iter().min_by_key(|(_, s)| s.at).map(|(k, _)| k.clone())
    {
        m.remove(&oldest);
    }
    let s = Arc::new(Slot { at: Instant::now(), cell: Default::default() });
    m.insert(url.to_string(), s.clone());
    s
}

fn drop_slot(url: &str, s: &Arc<Slot>) {
    let mut m = CACHE.lock().unwrap();
    if m.get(url).is_some_and(|cur| Arc::ptr_eq(cur, s)) {
        m.remove(url);
    }
}

/// Forget `url`'s reading (its links stopped working).
pub fn forget(url: &str) {
    CACHE.lock().unwrap().remove(url);
}

/// `url`'s reading: kept, being made (waits for it), or made now with `headers`.
pub async fn read(client: &reqwest::Client, url: &str, headers: &[(String, String)], net: &crate::ytdlp::ToolNet) -> Result<Arc<Vec<u8>>> {
    let s = slot(url);
    let r = s
        .cell
        .get_or_init(|| async {
            let t = Instant::now();
            let r = run_ytdlp(client, url, headers, net).await;
            tracing::info!(%url, ok = r.is_ok(), secs = t.elapsed().as_secs_f32(), "yt-dlp read the page");
            r
        })
        .await
        .clone();
    if r.is_err() {
        drop_slot(url, &s);
    }
    r.map_err(Error::Tool)
}

/// `url`'s reading if one is kept or being made (then waits for it); never starts one.
pub async fn existing(url: &str) -> Option<Arc<Vec<u8>>> {
    let s = CACHE.lock().unwrap().get(url).filter(|s| s.at.elapsed() < TTL).cloned()?;
    // Nobody is making it (the run was cancelled): this settles it as missing.
    let r = s.cell.get_or_init(|| async { Err("no reading".to_string()) }).await.clone();
    if r.is_err() {
        drop_slot(url, &s);
    }
    r.ok()
}

#[cfg(test)]
pub(crate) fn put(url: &str, json: &[u8]) {
    let s = slot(url);
    let _ = s.cell.set(Ok(Arc::new(json.to_vec())));
}

async fn run_ytdlp(client: &reqwest::Client, url: &str, headers: &[(String, String)], net: &crate::ytdlp::ToolNet) -> Reading {
    let exe = tools::ensure_ytdlp_with(client, net).await.map_err(|e| e.to_string())?;
    tools::ensure_js_runtime(client, url).await;
    let (args, _cookies) = crate::ytdlp::page_args(&["-J", "--no-playlist", "--no-warnings", "--skip-download"], url, headers, net);
    let mut cmd = tools::ytdlp_command(&exe);
    cmd.args(args).stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::piped()).kill_on_drop(true);
    let out = tokio::time::timeout(READ_TIMEOUT, cmd.output())
        .await
        .map_err(|_| "yt-dlp took too long to read the page".to_string())?
        .map_err(|e| format!("cannot start yt-dlp: {e}"))?;
    if !out.status.success() {
        let err = String::from_utf8_lossy(&out.stderr);
        return Err(err.lines().rev().find(|l| l.contains("ERROR")).unwrap_or("yt-dlp could not read this page").trim().to_string());
    }
    // One video only: a playlist reading (no formats) is no use to a download.
    let v: serde_json::Value = serde_json::from_slice(&out.stdout).map_err(|e| format!("unexpected yt-dlp output: {e}"))?;
    if v.get("formats").and_then(|f| f.as_array()).is_none_or(|f| f.is_empty()) && v.get("url").is_none() {
        return Err("yt-dlp found no video formats on this page".into());
    }
    Ok(Arc::new(out.stdout))
}

/// A reading written for one yt-dlp run (`--load-info-json`), deleted when dropped. It
/// holds the stream links (and the site's cookies for them), so it lives in SDM's own
/// tools folder and no longer than the run.
pub(crate) struct InfoFile {
    pub path: PathBuf,
}

impl InfoFile {
    pub(crate) fn write(json: &[u8], dir: &Path) -> Option<InfoFile> {
        tools::sweep_temp_files(dir, "info-", ".json");
        static N: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let n = N.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let path = dir.join(format!("info-{}-{n}.json", std::process::id()));
        std::fs::create_dir_all(dir).ok()?;
        std::fs::write(&path, json).ok()?;
        Some(InfoFile { path })
    }
}

impl Drop for InfoFile {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.path);
    }
}

/// Swap the link at the end of yt-dlp's arguments (`-- <url>`) for the reading.
pub(crate) fn use_reading(args: &mut Vec<String>, file: &InfoFile) {
    if args.len() >= 2 && args[args.len() - 2] == "--" {
        args.truncate(args.len() - 2);
        args.push("--load-info-json".into());
        args.push(file.path.to_string_lossy().into_owned());
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn readings_are_shared_and_kept() {
        let url = "https://v.example/watch?v=shared";
        assert!(existing(url).await.is_none(), "nothing kept yet");
        assert!(!CACHE.lock().unwrap().contains_key(url), "asking does not leave an empty entry");
        put(url, br#"{"formats":[{"url":"https://cdn/x"}]}"#);
        assert_eq!(existing(url).await.as_deref().map(Vec::as_slice), Some(&br#"{"formats":[{"url":"https://cdn/x"}]}"#[..]));
        forget(url);
        assert!(existing(url).await.is_none());
    }

    #[tokio::test]
    async fn a_download_waits_for_a_reading_being_made() {
        let url = "https://v.example/watch?v=inflight";
        let s = slot(url);
        let (tx, rx) = tokio::sync::oneshot::channel::<()>();
        let maker = tokio::spawn({
            let s = s.clone();
            async move {
                s.cell
                    .get_or_init(|| async move {
                        let _ = rx.await;
                        Ok(Arc::new(b"{}".to_vec()))
                    })
                    .await
                    .clone()
            }
        });
        tokio::task::yield_now().await;
        let waiter = tokio::spawn(async move { existing(url).await });
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert!(!waiter.is_finished(), "waits while the reading is made");
        tx.send(()).unwrap();
        assert!(waiter.await.unwrap().is_some());
        assert!(maker.await.unwrap().is_ok());
        forget(url);
    }

    /// The download that follows a quality list reuses its reading: yt-dlp starts
    /// downloading at once. Fetches a few MB (Big Buck Bunny's smallest audio).
    #[tokio::test]
    #[ignore = "live: YouTube"]
    async fn live_a_download_after_the_quality_list_starts_at_once() {
        use crate::ytdlp::{MediaExtras, MediaRequest, ToolNet, run};
        let url = "https://www.youtube.com/watch?v=aqz-KE-bpKQ";
        let client = reqwest::Client::new();
        let t = Instant::now();
        let c = crate::quality::ytdlp_choices(&client, url, &[], &ToolNet::default()).await.unwrap();
        println!("quality list (reads the page): {:.1} s, {} choices", t.elapsed().as_secs_f64(), c.choices.len());
        let dir = tempfile::tempdir().unwrap();
        let req = MediaRequest {
            url: url.into(),
            headers: vec![],
            dest_dir: dir.path().to_path_buf(),
            file_name: Some("bbb-audio.webm".into()),
            format: Some("wa[protocol=https]/wa".into()),
            extras: MediaExtras::default(),
            net: ToolNet::default(),
            rate_limit: None,
        };
        let (tx, mut rx) = tokio::sync::watch::channel(sdm_engine::Progress::new(url));
        let cancel = tokio_util::sync::CancellationToken::new();
        let t = Instant::now();
        let job = tokio::spawn(run(client, req, tx, cancel));
        // yt-dlp names the file (`before_dl`) once it has read the page and picked a format.
        let (mut named, mut first_byte) = (None, None);
        while rx.changed().await.is_ok() {
            let p = rx.borrow().clone();
            if named.is_none() && p.file_name.is_some() {
                named = Some(t.elapsed());
            }
            if first_byte.is_none() && p.downloaded > 0 {
                first_byte = Some(t.elapsed());
            }
        }
        let r = job.await.unwrap();
        let named = named.expect("yt-dlp named the file");
        println!(
            "download: ready to download after {:.1} s, first bytes after {:.1} s, done after {:.1} s: {r:?}",
            named.as_secs_f64(),
            first_byte.unwrap_or_default().as_secs_f64(),
            t.elapsed().as_secs_f64()
        );
        assert!(matches!(r, Ok(crate::MediaOutcome::Completed { .. })), "{r:?}");
        assert!(named < Duration::from_secs(6), "the kept reading spares the page reading ({named:?})");
        forget(url);
    }

    #[test]
    fn the_reading_replaces_the_link() {
        let dir = tempfile::tempdir().unwrap();
        let f = InfoFile::write(b"{}", dir.path()).unwrap();
        let mut a: Vec<String> = ["-f", "b", "--cookies", "c.txt", "--", "https://v.example/watch?v=1"].iter().map(|s| s.to_string()).collect();
        use_reading(&mut a, &f);
        assert_eq!(a[..4], ["-f", "b", "--cookies", "c.txt"]);
        assert_eq!(a[4], "--load-info-json");
        assert!(!a.iter().any(|x| x.contains("watch")), "the link is not read again");
        let p = f.path.clone();
        assert!(p.is_file());
        drop(f);
        assert!(!p.exists(), "deleted after the run");
    }
}
