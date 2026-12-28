//! HLS downloader: parallel segments, AES-128 clear-key decryption, resumable parts,
//! live recording, DRM refusal. MPEG-TS output is remuxed to MP4 (ffmpeg when
//! installed, else the built-in remuxer in [`crate::mux`]); separate audio renditions
//! are merged the same way.

use crate::MediaOutcome;
use crate::playlist::{self, Key, MapInfo, Media, Playlist, Segment};
use aes::cipher::{BlockDecryptMut, KeyIvInit, generic_array::GenericArray};
use futures_util::{StreamExt, TryStreamExt, stream};
use sdm_engine::http::{header_map, response_error};
use sdm_engine::reqwest::{self, header};
use sdm_engine::{Error, Limiter, Phase, Progress, Result, SegmentView, filename};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::time::{Duration, Instant};
use tokio::sync::watch;
use tokio_util::sync::CancellationToken;
use url::Url;

type Aes128CbcDec = cbc::Decryptor<aes::Aes128>;

pub const PARTS_SUFFIX: &str = ".sdmparts";

#[derive(Debug, Clone)]
pub struct HlsRequest {
    pub url: String,
    pub headers: Vec<(String, String)>,
    pub dest_dir: PathBuf,
    pub file_name: Option<String>,
    /// Resume into this output path (its `.sdmparts` folder holds finished segments).
    pub existing_path: Option<PathBuf>,
    pub max_height: Option<u32>,
}

#[derive(Debug, Clone, Default)]
pub struct HlsOptions {
    pub concurrency: usize,
    pub limiters: Vec<Arc<Limiter>>,
    pub ffmpeg: Option<PathBuf>,
}

/// Shared state of one segmented download (HLS or DASH).
pub(crate) struct Ctx {
    client: reqwest::Client,
    headers: header::HeaderMap,
    keys: tokio::sync::Mutex<HashMap<Url, [u8; 16]>>,
    limiters: Vec<Arc<Limiter>>,
    pub(crate) bytes: AtomicU64,
    done: AtomicUsize,
    pub(crate) total: AtomicUsize,
    active: AtomicUsize,
    /// Per-segment completion for the visualizer (index in download order).
    pub(crate) done_map: parking_lot::Mutex<Vec<bool>>,
}

impl Ctx {
    pub(crate) fn new(client: reqwest::Client, headers: &[(String, String)], limiters: Vec<Arc<Limiter>>) -> Self {
        Ctx {
            client,
            headers: header_map(headers),
            keys: Default::default(),
            limiters,
            bytes: AtomicU64::new(0),
            done: AtomicUsize::new(0),
            total: AtomicUsize::new(0),
            active: AtomicUsize::new(0),
            done_map: Default::default(),
        }
    }

    /// GET with the download's headers; `range` is `(length, offset)`.
    pub(crate) async fn get(&self, url: &Url, range: Option<(u64, u64)>) -> Result<reqwest::Response> {
        let mut rb = self.client.get(url.clone()).headers(self.headers.clone());
        if let Some((len, off)) = range {
            // Untrusted numbers from the playlist / manifest: no empty or wrapping ranges.
            if len == 0 || off.checked_add(len).is_none() {
                return Err(Error::Tool(format!("invalid byte range {len}@{off} in the playlist")));
            }
            rb = rb.header(header::RANGE, format!("bytes={}-{}", off, off + len - 1));
        }
        let resp = rb.send().await?;
        if !resp.status().is_success() {
            return Err(response_error(resp.status(), resp.headers()));
        }
        if let Some((len, off)) = range {
            check_range(&resp, len, off)?;
        }
        Ok(resp)
    }

    pub(crate) async fn text(&self, url: &Url) -> Result<(String, Url)> {
        let r = self.get(url, None).await?;
        let final_url = r.url().clone();
        Ok((r.text().await?, final_url))
    }

    pub(crate) async fn bytes(&self, url: &Url, range: Option<(u64, u64)>) -> Result<Vec<u8>> {
        let mut s = self.get(url, range).await?.bytes_stream();
        let mut out = Vec::new();
        while let Some(chunk) = s.next().await {
            let chunk = chunk?;
            self.account(chunk.len()).await;
            out.extend_from_slice(&chunk);
        }
        Ok(out)
    }

    /// Speed limits and the byte counter, for `n` bytes received.
    async fn account(&self, n: usize) {
        for l in &self.limiters {
            l.acquire(n).await;
        }
        self.bytes.fetch_add(n as u64, Ordering::Relaxed);
    }

    /// Stream `url` (or a range of it) into `path`, through a `.tmp` file so a cut-off
    /// transfer never looks finished, decrypting on the way with `cbc` (AES-128). Memory
    /// stays flat, whatever the size (a DASH track can be a single multi-GB file).
    async fn to_file(&self, url: &Url, range: Option<(u64, u64)>, path: &Path, mut cbc: Option<CbcStream>) -> Result<()> {
        use tokio::io::AsyncWriteExt;
        let tmp = filename::with_suffix(path, ".tmp");
        let r = async {
            let mut s = self.get(url, range).await?.bytes_stream();
            let mut f = tokio::io::BufWriter::with_capacity(1 << 20, tokio::fs::File::create(&tmp).await?);
            while let Some(chunk) = s.next().await {
                let chunk = chunk?;
                self.account(chunk.len()).await;
                match &mut cbc {
                    Some(c) => f.write_all(c.update(&chunk)).await?,
                    None => f.write_all(&chunk).await?,
                }
            }
            if let Some(c) = cbc {
                let last = c.finish().ok_or_else(|| Error::Protocol("segment decryption failed (wrong key?)".into()))?;
                f.write_all(&last).await?;
            }
            f.flush().await?;
            drop(f);
            tokio::fs::rename(&tmp, path).await?;
            Ok(())
        }
        .await;
        if r.is_err() {
            let _ = tokio::fs::remove_file(&tmp).await;
        }
        r
    }

    async fn key(&self, k: &Key) -> Result<[u8; 16]> {
        let uri = k.uri.as_ref().ok_or_else(|| Error::Protocol("AES-128 key without URI".into()))?;
        if let Some(v) = self.keys.lock().await.get(uri) {
            return Ok(*v);
        }
        let r = self.get(uri, None).await?.bytes().await?;
        let key: [u8; 16] = r
            .as_ref()
            .try_into()
            .map_err(|_| Error::Protocol(format!("AES-128 key has {} bytes, expected 16", r.len())))?;
        self.keys.lock().await.insert(uri.clone(), key);
        Ok(key)
    }
}

/// A ranged request must get exactly that range back: a server that ignores `Range` and
/// sends the whole file (200) would otherwise end up in the output as if it were the part.
fn check_range(resp: &reqwest::Response, len: u64, off: u64) -> Result<()> {
    let ignored = || Error::Tool(format!("the server ignored the byte range {off}-{} (HTTP {})", off + len - 1, resp.status().as_u16()));
    if resp.status() == reqwest::StatusCode::PARTIAL_CONTENT {
        return match resp.headers().get(header::CONTENT_RANGE).and_then(|v| v.to_str().ok()) {
            // Required by RFC 9110; without one the body is taken as the range asked for.
            None => Ok(()),
            Some(v) => match sdm_engine::http::parse_content_range(v) {
                Some(cr) if cr.first == off && cr.last == off + len - 1 => Ok(()),
                _ => Err(Error::Protocol(format!("unexpected Content-Range {v:?} for bytes {off}-{}", off + len - 1))),
            },
        };
    }
    // The whole file is the range asked for only when the range starts at 0 and the
    // file is exactly that long.
    if off == 0 && resp.content_length() == Some(len) {
        return Ok(());
    }
    Err(ignored())
}

/// AES-128-CBC (PKCS#7) decryption as the bytes arrive, so an encrypted segment never
/// has to fit in memory. The last whole block is held back until [`CbcStream::finish`]:
/// it carries the padding.
pub(crate) struct CbcStream {
    dec: Aes128CbcDec,
    buf: Vec<u8>,
    /// Bytes at the front of `buf` already decrypted and handed out.
    done: usize,
}

impl CbcStream {
    pub(crate) fn new(key: &[u8; 16], iv: &[u8; 16]) -> Self {
        CbcStream { dec: Aes128CbcDec::new(key.into(), iv.into()), buf: Vec::new(), done: 0 }
    }

    /// Feed ciphertext; returns the plaintext that is final now.
    pub(crate) fn update(&mut self, data: &[u8]) -> &[u8] {
        self.buf.drain(..self.done);
        self.buf.extend_from_slice(data);
        // At least one byte stays behind, so the final block is never decrypted here.
        let n = self.buf.len().saturating_sub(1) / 16 * 16;
        for block in self.buf[..n].chunks_exact_mut(16) {
            self.dec.decrypt_block_mut(GenericArray::from_mut_slice(block));
        }
        self.done = n;
        &self.buf[..n]
    }

    /// The rest of the plaintext (the last block without its padding); `None` when the
    /// ciphertext was not whole blocks or the padding is wrong (a wrong key, usually).
    pub(crate) fn finish(mut self) -> Option<Vec<u8>> {
        self.buf.drain(..self.done);
        if self.buf.len() != 16 {
            return None;
        }
        self.dec.decrypt_block_mut(GenericArray::from_mut_slice(&mut self.buf));
        let pad = self.buf[15] as usize;
        if pad == 0 || pad > 16 || self.buf[16 - pad..].iter().any(|&b| b as usize != pad) {
            return None;
        }
        self.buf.truncate(16 - pad);
        Some(self.buf)
    }
}

fn generic_stem(s: &str) -> bool {
    matches!(
        s.to_ascii_lowercase().as_str(),
        "index" | "master" | "playlist" | "prog_index" | "chunklist" | "manifest" | "video" | "main" | "stream" | "media"
    )
}

/// The output name (without extension): the requested name, else one from the URL.
pub(crate) fn base_name(file_name: Option<&str>, url: &Url) -> String {
    let from_req = file_name.map(|n| match n.rsplit_once('.') {
        Some((stem, ext)) if ext.len() <= 4 => stem.to_string(),
        _ => n.to_string(),
    });
    let stem = from_req.filter(|s| !s.trim().is_empty()).unwrap_or_else(|| {
        let seg = filename::from_url(url).unwrap_or_default();
        let stem = seg.rsplit_once('.').map(|(s, _)| s.to_string()).unwrap_or(seg);
        if stem.is_empty() || generic_stem(&stem) {
            // Use the parent folder name if it looks meaningful, else the host.
            let parent = url
                .path_segments()
                .and_then(|s| s.rev().nth(1).map(str::to_string))
                .filter(|p| !p.is_empty() && !generic_stem(p));
            parent.unwrap_or_else(|| format!("video-{}", url.host_str().unwrap_or("stream")))
        } else {
            stem
        }
    });
    filename::sanitize(&stem)
}

pub(crate) fn atomic_write(path: &Path, data: &[u8]) -> std::io::Result<()> {
    let tmp = filename::with_suffix(path, ".tmp");
    std::fs::write(&tmp, data)?;
    std::fs::rename(&tmp, path)
}

fn seg_name(s: &Segment) -> String {
    format!("{:012}.seg", s.seq)
}

/// Live streams drop old segments from the server; one that is gone is skipped.
fn gone(e: &Error) -> bool {
    matches!(e, Error::LinkExpired(404 | 410) | Error::HttpStatus(404 | 410))
}

async fn segment_job(ctx: &Ctx, dir: &Path, s: &Segment, index: usize, live: bool, cancel: &CancellationToken) -> Result<()> {
    let path = dir.join(seg_name(s));
    let mut attempt = 0u32;
    loop {
        ctx.active.fetch_add(1, Ordering::Relaxed);
        let r = tokio::select! {
            r = fetch_segment_to(ctx, s, &path) => r,
            _ = cancel.cancelled() => Err(Error::Cancelled),
        };
        ctx.active.fetch_sub(1, Ordering::Relaxed);
        match r {
            Err(e) if live && gone(&e) => {
                tracing::warn!(seq = s.seq, error = %e, "live segment no longer available; skipped");
                return Ok(());
            }
            Ok(()) => {
                ctx.done.fetch_add(1, Ordering::Relaxed);
                if let Some(slot) = ctx.done_map.lock().get_mut(index) {
                    *slot = true;
                }
                return Ok(());
            }
            Err(e) if e.is_transient() && attempt < 6 => {
                attempt += 1;
                let wait = Duration::from_millis(300 * 2u64.pow(attempt.min(5)));
                tokio::select! {
                    _ = tokio::time::sleep(wait) => {}
                    _ = cancel.cancelled() => return Err(Error::Cancelled),
                }
            }
            Err(e) => return Err(e),
        }
    }
}

async fn fetch_segment_to(ctx: &Ctx, s: &Segment, path: &Path) -> Result<()> {
    let cbc = match &s.key {
        None => None,
        Some(k) if k.method != "AES-128" => return Err(Error::Drm(k.method.clone())),
        Some(k) => {
            let key = ctx.key(k).await?;
            let iv = k.iv.unwrap_or_else(|| (s.seq as u128).to_be_bytes());
            Some(CbcStream::new(&key, &iv))
        }
    };
    ctx.to_file(&s.uri, s.byterange, path, cbc).await
}

/// The initialization sections (`EXT-X-MAP`) of one track. Each distinct one is fetched
/// once; where the bytes in effect change (e.g. an ad break in another encoding after
/// `EXT-X-DISCONTINUITY`), a `{seq}.init` file in the track folder starts a new run of
/// fragments before segment `seq`. The first one is `init.seg`. Kept across the rounds
/// of a live recording.
#[derive(Default)]
pub(crate) struct Inits {
    /// Bytes of each map seen (by URI and byte range).
    cache: HashMap<MapInfo, Arc<Vec<u8>>>,
    /// The map in effect after the last segment handled, and its bytes.
    current: Option<(MapInfo, Arc<Vec<u8>>)>,
}

impl Inits {
    async fn prepare(&mut self, ctx: &Ctx, media: &Media, dir: &Path) -> Result<()> {
        for s in &media.segments {
            let Some(map) = &s.map else { continue };
            if self.current.as_ref().is_some_and(|(m, _)| m == map) {
                continue;
            }
            let file = match self.current {
                None => dir.join("init.seg"),
                Some(_) => dir.join(format!("{:012}.init", s.seq)),
            };
            let data = match self.cache.get(map) {
                Some(d) => d.clone(),
                None => {
                    // Resume: a file written in an earlier run holds this map's bytes.
                    let d = match std::fs::read(&file) {
                        Ok(d) => d,
                        Err(_) => ctx.bytes(&map.uri, map.byterange).await?,
                    };
                    // Live streams with signed URLs bring new map URIs all the time.
                    if self.cache.len() >= 64 {
                        self.cache.clear();
                    }
                    let d = Arc::new(d);
                    self.cache.insert(map.clone(), d.clone());
                    d
                }
            };
            // The same bytes under another URI (a re-signed link) continue the run.
            let same = self.current.as_ref().is_some_and(|(_, cur)| **cur == *data);
            if !same && !file.exists() {
                atomic_write(&file, &data)?;
            }
            self.current = Some((map.clone(), data));
        }
        Ok(())
    }
}

/// Download the segments of `media` missing from `dir`, with their initialization
/// sections (`inits`). `index_base`: where its segments start in the visualizer map.
/// `live`: segments the server has already dropped (404/410) are skipped instead of
/// failing the recording.
#[allow(clippy::too_many_arguments)]
pub(crate) async fn download_track(
    ctx: &Arc<Ctx>,
    media: &Media,
    dir: &Path,
    inits: &mut Inits,
    concurrency: usize,
    index_base: usize,
    live: bool,
    cancel: &CancellationToken,
) -> Result<()> {
    std::fs::create_dir_all(dir)?;
    tokio::select! {
        r = inits.prepare(ctx, media, dir) => r?,
        _ = cancel.cancelled() => return Err(Error::Cancelled),
    }
    // Segments already on disk (resume), from one directory listing.
    let have: HashMap<std::ffi::OsString, u64> = std::fs::read_dir(dir)?
        .filter_map(|e| e.ok())
        .filter_map(|e| Some((e.file_name(), e.metadata().ok().filter(|m| m.is_file())?.len())))
        .collect();
    let jobs: Vec<(usize, &Segment)> = media
        .segments
        .iter()
        .enumerate()
        .filter(|(i, s)| {
            let Some(len) = have.get(std::ffi::OsStr::new(&seg_name(s))) else { return true };
            ctx.bytes.fetch_add(*len, Ordering::Relaxed);
            ctx.done.fetch_add(1, Ordering::Relaxed);
            if let Some(slot) = ctx.done_map.lock().get_mut(index_base + i) {
                *slot = true;
            }
            false
        })
        .map(|(i, s)| (index_base + i, s))
        .collect();
    stream::iter(jobs.into_iter().map(Ok::<_, Error>))
        .try_for_each_concurrent(concurrency.max(1), |(i, s)| async move { segment_job(ctx, dir, s, i, live, cancel).await })
        .await
}

/// The media segments (`*.seg` except `init.seg`) of a track folder, in sequence order.
pub(crate) fn segment_files(dir: &Path) -> std::io::Result<Vec<PathBuf>> {
    let mut parts: Vec<PathBuf> = std::fs::read_dir(dir)?
        .filter_map(|e| e.ok().map(|e| e.path()))
        .filter(|p| p.extension().is_some_and(|x| x == "seg") && p.file_name().is_some_and(|n| n != "init.seg"))
        .collect();
    parts.sort();
    Ok(parts)
}

/// One run of fragments of a track: its initialization section and its segments.
pub(crate) type Run = (Option<PathBuf>, Vec<PathBuf>);

/// The segments of a track folder in sequence order, split where the initialization
/// section changes (`{seq}.init`, see [`Inits`]). Runs without segments are left out.
pub(crate) fn runs(dir: &Path) -> std::io::Result<Vec<Run>> {
    let mut files: Vec<PathBuf> = std::fs::read_dir(dir)?
        .filter_map(|e| e.ok().map(|e| e.path()))
        .filter(|p| {
            p.extension().is_some_and(|x| x == "init")
                || (p.extension().is_some_and(|x| x == "seg") && p.file_name().is_some_and(|n| n != "init.seg"))
        })
        .collect();
    // `{seq}.init` sorts just before `{seq}.seg`.
    files.sort();
    let first = dir.join("init.seg");
    let mut out: Vec<Run> = vec![(first.exists().then_some(first), Vec::new())];
    for p in files {
        if p.extension().is_some_and(|x| x == "init") {
            out.push((Some(p), Vec::new()));
        } else if let Some(run) = out.last_mut() {
            run.1.push(p);
        }
    }
    out.retain(|(_, segs)| !segs.is_empty());
    Ok(out)
}

/// Concatenate `init.seg` + all `*.seg` (in sequence order) into `out`. Where the
/// initialization section changes, the new one goes in before its segments (the fMP4
/// byte-stream layout that players fed through MSE understand; ffmpeg does better, see
/// [`join_runs`]).
pub(crate) fn concat(dir: &Path, out: &Path) -> std::io::Result<u64> {
    let mut runs = runs(dir)?;
    if runs.is_empty() {
        let init = dir.join("init.seg");
        runs.push((init.exists().then_some(init), Vec::new()));
    }
    let tmp = filename::with_suffix(out, ".tmp");
    let mut f = std::io::BufWriter::new(std::fs::File::create(&tmp)?);
    for (init, segs) in runs {
        for p in init.iter().chain(&segs) {
            std::io::copy(&mut std::fs::File::open(p)?, &mut f)?;
        }
    }
    let f = f.into_inner().map_err(|e| e.into_error())?;
    f.sync_all()?;
    drop(f);
    std::fs::rename(&tmp, out)?;
    Ok(std::fs::metadata(out)?.len())
}

/// A fragmented-MP4 track whose initialization section changes midway: each run becomes
/// a file of its own (init + segments) and ffmpeg's concat demuxer joins them into `out`
/// (MP4). `Ok(false)`: a single run (plain [`concat`] is right), or ffmpeg failed.
pub(crate) fn join_runs(ffmpeg: &Path, dir: &Path, out: &Path) -> std::io::Result<bool> {
    let runs = runs(dir)?;
    if runs.len() < 2 {
        return Ok(false);
    }
    let names: Vec<String> = (0..runs.len()).map(|k| format!("run-{k}.mp4")).collect();
    let list = dir.join("runs.txt");
    let cleanup = || {
        for n in &names {
            let _ = std::fs::remove_file(dir.join(n));
        }
        let _ = std::fs::remove_file(&list);
    };
    let built = (|| -> std::io::Result<()> {
        for ((init, segs), name) in runs.iter().zip(&names) {
            let mut f = std::io::BufWriter::new(std::fs::File::create(dir.join(name))?);
            for p in init.iter().chain(segs) {
                std::io::copy(&mut std::fs::File::open(p)?, &mut f)?;
            }
            f.into_inner().map_err(|e| e.into_error())?;
        }
        // Plain relative names: nothing to escape, resolved next to the list.
        std::fs::write(&list, names.iter().map(|n| format!("file '{n}'\n")).collect::<String>())
    })();
    if let Err(e) = built {
        cleanup();
        return Err(e);
    }
    let ok = run_ffmpeg(
        ffmpeg,
        &["-f".as_ref(), "concat".as_ref(), "-safe".as_ref(), "0".as_ref(), "-i".as_ref(), list.as_os_str(), "-map".as_ref(), "0".as_ref(), "-c".as_ref(), "copy".as_ref(), "-f".as_ref(), "mp4".as_ref(), out.as_os_str()],
    );
    cleanup();
    if !ok {
        tracing::warn!("ffmpeg could not join the parts of a stream that switches its encoding midway");
        let _ = std::fs::remove_file(out);
    }
    Ok(ok)
}

pub(crate) fn run_ffmpeg(ffmpeg: &Path, args: &[&std::ffi::OsStr]) -> bool {
    let mut cmd = std::process::Command::new(ffmpeg);
    // -nostdin + no stdin: ffmpeg must never wait for (or eat) console input.
    cmd.args(["-nostdin", "-hide_banner", "-loglevel", "error", "-y"]).args(args).stdin(std::process::Stdio::null());
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        cmd.creation_flags(0x0800_0000);
    }
    matches!(cmd.status(), Ok(s) if s.success())
}

/// Remux the downloaded MPEG-TS segments (plus the separate audio rendition, if any)
/// to MP4 with the built-in remuxer. `None` when the streams are not supported
/// (e.g. AC-3 or MPEG-2); the caller then keeps the `.ts`.
fn builtin_remux(parts: &Path, has_audio: bool, final_path: &Path) -> Option<PathBuf> {
    let video = segment_files(&parts.join("v")).ok()?;
    let audio = if has_audio { Some(segment_files(&parts.join("a")).ok()?) } else { None };
    let target = if final_path.extension().is_some_and(|e| e == "mp4") {
        final_path.to_path_buf()
    } else {
        let stem = final_path.file_stem()?.to_string_lossy().into_owned();
        filename::unique_path(final_path.parent()?, &format!("{stem}.mp4"), PARTS_SUFFIX)
    };
    let tmp = filename::with_suffix(&target, ".tmp");
    match crate::mux::remux(&video, audio.as_deref(), &tmp) {
        Ok(stats) => {
            if let Err(e) = std::fs::rename(&tmp, &target) {
                tracing::warn!("built-in remux: could not move the MP4 into place: {e}");
                let _ = std::fs::remove_file(&tmp);
                return None;
            }
            tracing::info!(video = ?stats.video, audio = stats.audio, secs = stats.duration_secs, "HLS remuxed to MP4 (built-in)");
            Some(target)
        }
        Err(e) => {
            tracing::info!("built-in remux not used: {e}");
            None
        }
    }
}

fn progress_views(done: &[bool], total_bytes: u64) -> Vec<SegmentView> {
    const BUCKETS: usize = 160;
    let n = done.len();
    if n == 0 || total_bytes == 0 {
        return Vec::new();
    }
    let b = n.min(BUCKETS);
    (0..b)
        .map(|i| {
            let (lo, hi) = (i * n / b, ((i + 1) * n / b).max(i * n / b + 1));
            let k = done[lo..hi.min(n)].iter().filter(|d| **d).count();
            let start = total_bytes * i as u64 / b as u64;
            let end = total_bytes * (i as u64 + 1) / b as u64;
            let frac = k as f64 / (hi - lo) as f64;
            SegmentView { start, end, done: start + ((end - start) as f64 * frac) as u64, active: frac > 0.0 && frac < 1.0 }
        })
        .collect()
}

/// Publish progress every 250 ms until `stop` (bytes, speed, ETA from the finished
/// segments, the segment map).
pub(crate) fn spawn_ticker(ctx: Arc<Ctx>, progress: watch::Sender<Progress>, mut p: Progress, stop: CancellationToken) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        let mut last = (Instant::now(), 0u64);
        let mut speed = 0.0;
        loop {
            tokio::select! {
                _ = tokio::time::sleep(Duration::from_millis(250)) => {}
                _ = stop.cancelled() => return,
            }
            let bytes = ctx.bytes.load(Ordering::Relaxed);
            let done = ctx.done.load(Ordering::Relaxed);
            let total = ctx.total.load(Ordering::Relaxed);
            let now = Instant::now();
            let dt = now.duration_since(last.0).as_secs_f64();
            let inst = (bytes - last.1) as f64 / dt.max(0.001);
            speed = if speed == 0.0 { inst } else { speed * 0.75 + inst * 0.25 };
            last = (now, bytes);
            let est = if done >= 2 && total > 0 { Some(bytes * total as u64 / done.max(1) as u64) } else { None };
            p.downloaded = bytes;
            p.total = est.map(|t| t.max(bytes));
            p.speed = speed;
            p.eta_secs = est.filter(|_| speed > 1.0).map(|t| t.saturating_sub(bytes) as f64 / speed);
            p.connections = ctx.active.load(Ordering::Relaxed);
            p.segments = progress_views(&ctx.done_map.lock(), est.unwrap_or(0));
            progress.send_replace(p.clone());
        }
    })
}

/// Re-read a live media playlist; `None` if it turned into a master playlist.
async fn refresh(ctx: &Ctx, url: &Url) -> Result<Option<Media>> {
    let (t, u) = ctx.text(url).await?;
    Ok(match playlist::parse(&t, &u).map_err(Error::Protocol)? {
        Playlist::Media(m) => Some(m),
        Playlist::Master(_) => None,
    })
}

/// The segments after `last` (updated to the newest one).
fn newer(segments: Vec<Segment>, last: &mut Option<u64>) -> Vec<Segment> {
    let out: Vec<Segment> = segments.into_iter().filter(|s| last.is_none_or(|l| s.seq > l)).collect();
    if let Some(s) = out.last() {
        *last = Some(s.seq);
    }
    out
}

pub async fn run(
    client: reqwest::Client,
    req: HlsRequest,
    opts: HlsOptions,
    progress: watch::Sender<Progress>,
    cancel: CancellationToken,
) -> Result<MediaOutcome> {
    let mut p = Progress::new(&req.url);
    progress.send_replace(p.clone());
    let ctx = Arc::new(Ctx::new(client, &req.headers, opts.limiters.clone()));

    let fail = |p: &mut Progress, e: &Error| {
        p.phase = Phase::Failed;
        p.error = Some(e.to_string());
        progress.send_replace(p.clone());
    };

    // 1. Resolve playlists.
    let url = Url::parse(&req.url).map_err(|e| Error::Protocol(format!("invalid URL: {e}")))?;
    let (text, final_url) = match ctx.text(&url).await {
        Ok(v) => v,
        Err(e) => {
            fail(&mut p, &e);
            return Err(e);
        }
    };
    let parsed = playlist::parse(&text, &final_url).map_err(Error::Protocol);
    let (video_url, mut video, audio_url) = match parsed {
        Ok(Playlist::Master(m)) => {
            if let Some(sys) = playlist::drm_reason(&m.session_keys) {
                let e = Error::Drm(sys);
                fail(&mut p, &e);
                return Err(e);
            }
            let v = playlist::best_variant(&m, req.max_height).clone();
            let audio = playlist::audio_for(&m, &v).and_then(|r| r.uri.clone());
            let (t, u) = ctx.text(&v.uri).await?;
            match playlist::parse(&t, &u).map_err(Error::Protocol)? {
                Playlist::Media(media) => (u, media, audio),
                Playlist::Master(_) => return Err(Error::Protocol("nested master playlist".into())),
            }
        }
        Ok(Playlist::Media(m)) => (final_url.clone(), m, None),
        Err(e) => {
            fail(&mut p, &e);
            return Err(e);
        }
    };
    let audio = match &audio_url {
        Some(u) => {
            let (t, fu) = ctx.text(u).await?;
            match playlist::parse(&t, &fu).map_err(Error::Protocol)? {
                Playlist::Media(m) => Some((fu, m)),
                _ => None,
            }
        }
        None => None,
    };
    let all_keys = video.segments.iter().chain(audio.iter().flat_map(|(_, a)| a.segments.iter())).filter_map(|s| s.key.as_ref());
    if let Some(sys) = playlist::drm_reason(all_keys) {
        let e = Error::Drm(sys);
        fail(&mut p, &e);
        return Err(e);
    }

    // 2. Output paths.
    let fmp4 = video.segments.first().is_some_and(|s| s.map.is_some());
    // Without ffmpeg the codecs are unknown until the segments are in, so the working
    // name stays `.ts`; the built-in remuxer renames it to `.mp4` when it succeeds.
    let ext = if opts.ffmpeg.is_some() || fmp4 { "mp4" } else { "ts" };
    let final_path = match &req.existing_path {
        Some(p) => p.clone(),
        None => {
            std::fs::create_dir_all(&req.dest_dir)?;
            filename::unique_path(&req.dest_dir, &format!("{}.{ext}", base_name(req.file_name.as_deref(), &url)), PARTS_SUFFIX)
        }
    };
    let parts = filename::with_suffix(&final_path, PARTS_SUFFIX);
    std::fs::create_dir_all(&parts)?;
    let live = !video.ended;
    tracing::info!(url = %video_url, segments = video.segments.len(), live, audio = audio.is_some(), "HLS download");

    let n_total = video.segments.len() + audio.as_ref().map_or(0, |(_, a)| a.segments.len());
    ctx.total.store(n_total, Ordering::Relaxed);
    *ctx.done_map.lock() = vec![false; n_total];
    p.phase = Phase::Downloading;
    p.file_name = final_path.file_name().map(|n| n.to_string_lossy().into_owned());
    p.file_path = Some(final_path.clone());
    p.resumable = !live;
    progress.send_replace(p.clone());

    // 3. Progress ticker.
    let ticker_stop = CancellationToken::new();
    let ticker = spawn_ticker(ctx.clone(), progress.clone(), p.clone(), ticker_stop.clone());

    // 4. Download (looping for live streams until the user stops recording).
    let concurrency = opts.concurrency.clamp(1, 16);
    let mut result: Result<()>;
    let mut audio = audio;
    // Live: each playlist's newest sequence number so far, and where this round's
    // segments start in the visualizer map (video first, then audio).
    let mut v_last = video.segments.last().map(|s| s.seq);
    let mut a_last = audio.as_ref().and_then(|(_, a)| a.segments.last().map(|s| s.seq));
    let (mut v_base, mut a_base) = (0, video.segments.len());
    let (mut v_inits, mut a_inits) = (Inits::default(), Inits::default());
    loop {
        result = async {
            download_track(&ctx, &video, &parts.join("v"), &mut v_inits, concurrency, v_base, live, &cancel).await?;
            if let Some((_, a)) = &audio {
                download_track(&ctx, a, &parts.join("a"), &mut a_inits, concurrency, a_base, live, &cancel).await?;
            }
            Ok(())
        }
        .await;
        if !live || result.is_err() {
            break;
        }
        // Live: poll for new segments (RFC 8216 §6.3.4: wait about one target duration).
        tokio::select! {
            _ = tokio::time::sleep(Duration::from_secs_f64(video.target_duration.clamp(1.0, 10.0))) => {}
            _ = cancel.cancelled() => { result = Err(Error::Cancelled); break; }
        }
        let fresh = match refresh(&ctx, &video_url).await {
            Ok(Some(m)) => m,
            Ok(None) => break,
            Err(e) if e.is_transient() => continue,
            Err(e) => {
                result = Err(e);
                break;
            }
        };
        // The audio playlist moves on in step; a failed refresh just adds nothing this round.
        let fresh_audio = match &audio {
            Some((u, _)) => match refresh(&ctx, u).await {
                Ok(Some(m)) => m.segments,
                Ok(None) => Vec::new(),
                Err(e) if e.is_transient() => Vec::new(),
                Err(e) => {
                    result = Err(e);
                    break;
                }
            },
            None => Vec::new(),
        };
        let ended = fresh.ended;
        video.segments = newer(fresh.segments, &mut v_last);
        let mut map = ctx.done_map.lock();
        v_base = map.len();
        map.extend(std::iter::repeat_n(false, video.segments.len()));
        let mut added = video.segments.len();
        if let Some((_, a)) = &mut audio {
            a.segments = newer(fresh_audio, &mut a_last);
            a_base = map.len();
            map.extend(std::iter::repeat_n(false, a.segments.len()));
            added += a.segments.len();
        }
        drop(map);
        ctx.total.fetch_add(added, Ordering::Relaxed);
        if ended && added == 0 {
            break;
        }
    }
    ticker_stop.cancel();
    let _ = ticker.await;

    match result {
        Ok(()) => {}
        // Stopping a live recording keeps what was captured.
        Err(Error::Cancelled) if live => {}
        // So does a live recording that broke off (stream gone, network down): the
        // segments captured so far are still a playable recording.
        Err(e) if live && ctx.done.load(Ordering::Relaxed) > 0 => {
            tracing::warn!(error = %e, "live recording stopped early; keeping what was captured");
        }
        Err(Error::Cancelled) => {
            p.phase = Phase::Paused;
            p.speed = 0.0;
            p.connections = 0;
            progress.send_replace(p);
            return Ok(MediaOutcome::Paused);
        }
        Err(e) => {
            fail(&mut p, &e);
            return Err(e);
        }
    }

    // 5. Assemble.
    p.phase = Phase::Finalizing;
    progress.send_replace(p.clone());
    let ffmpeg = opts.ffmpeg.clone();
    let has_audio = audio.is_some();
    let final_path2 = final_path.clone();
    let parts2 = parts.clone();
    let assembled = tokio::task::spawn_blocking(move || -> std::io::Result<PathBuf> {
        let v_raw = parts2.join(if fmp4 { "video.mp4" } else { "video.ts" });
        let a_raw = has_audio.then(|| parts2.join("audio.bin"));
        // A track whose initialization section changes midway (fMP4 ad breaks) is
        // joined by ffmpeg run by run when it is installed.
        let join_track = |dir: &Path, out: &Path| -> std::io::Result<()> {
            if fmp4
                && let Some(ff) = &ffmpeg
                && join_runs(ff, dir, out)?
            {
                return Ok(());
            }
            if fmp4 && runs(dir)?.len() > 1 {
                tracing::warn!("this stream switches its encoding midway; its parts are kept back to back (install ffmpeg to join them properly)");
            }
            concat(dir, out).map(|_| ())
        };
        let concat_all = || -> std::io::Result<()> {
            join_track(&parts2.join("v"), &v_raw)?;
            if let Some(a) = &a_raw {
                join_track(&parts2.join("a"), a)?;
            }
            Ok(())
        };
        let mut out = final_path2.clone();
        let mut concatenated = false;
        // ffmpeg first when installed: it copes with every codec and odd stream layouts.
        let mut muxed = match (&ffmpeg, &a_raw) {
            (Some(ff), Some(a)) => {
                concat_all()?;
                concatenated = true;
                run_ffmpeg(
                    ff,
                    &["-i".as_ref(), v_raw.as_os_str(), "-i".as_ref(), a.as_os_str(), "-map".as_ref(), "0".as_ref(), "-map".as_ref(), "1:a".as_ref(), "-c".as_ref(), "copy".as_ref(), "-movflags".as_ref(), "+faststart".as_ref(), out.as_os_str()],
                )
            }
            (Some(ff), None) if !fmp4 => {
                concat_all()?;
                concatenated = true;
                run_ffmpeg(
                    ff,
                    &["-i".as_ref(), v_raw.as_os_str(), "-c".as_ref(), "copy".as_ref(), "-movflags".as_ref(), "+faststart".as_ref(), out.as_os_str()],
                )
            }
            _ => false,
        };
        // MPEG-TS without (working) ffmpeg: the built-in remuxer handles H.264/H.265 + AAC,
        // reading the segments in place.
        if !muxed
            && !fmp4
            && let Some(p) = builtin_remux(&parts2, has_audio, &final_path2)
        {
            out = p;
            muxed = true;
        }
        if !muxed && !concatenated {
            concat_all()?;
        }
        if !muxed {
            // No ffmpeg (or it failed): keep the streams as-is, playable in VLC/mpv.
            if !fmp4 {
                out.set_extension("ts");
            }
            if out.exists() && out != final_path2 {
                let dir = out.parent().unwrap().to_path_buf();
                out = filename::unique_path(&dir, &out.file_name().unwrap().to_string_lossy(), PARTS_SUFFIX);
            }
            std::fs::rename(&v_raw, &out)?;
            if let Some(a) = a_raw {
                let stem = out.file_stem().unwrap().to_string_lossy().into_owned();
                let dir = out.parent().unwrap().to_path_buf();
                let an = filename::unique_path(&dir, &format!("{stem} (audio).{}", if fmp4 { "m4a" } else { "ts" }), PARTS_SUFFIX);
                std::fs::rename(a, an)?;
            }
        }
        let _ = std::fs::remove_dir_all(&parts2);
        Ok(out)
    })
    .await
    .map_err(|e| Error::Io(std::io::Error::other(e)))?;
    let out = match assembled {
        Ok(o) => o,
        Err(e) => {
            let e = Error::Io(e);
            fail(&mut p, &e);
            return Err(e);
        }
    };
    let size = std::fs::metadata(&out).map(|m| m.len()).unwrap_or(0);
    p.phase = Phase::Completed;
    p.file_name = out.file_name().map(|n| n.to_string_lossy().into_owned());
    p.file_path = Some(out.clone());
    p.downloaded = size;
    p.total = Some(size);
    p.speed = 0.0;
    p.connections = 0;
    progress.send_replace(p);
    Ok(MediaOutcome::Completed { path: out, size })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names() {
        let u = Url::parse("https://cdn.x/shows/episode-5/index.m3u8").unwrap();
        assert_eq!(base_name(None, &u), "episode-5");
        let u2 = Url::parse("https://cdn.x/index.m3u8").unwrap();
        assert_eq!(base_name(None, &u2), "video-cdn.x");
        assert_eq!(base_name(Some("My Talk.mp4"), &u), "My Talk");
        let u3 = Url::parse("https://cdn.x/a/trailer.m3u8").unwrap();
        assert_eq!(base_name(None, &u3), "trailer");
    }

    #[test]
    fn builtin_remux_of_downloaded_parts() {
        let fx = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/split");
        let d = tempfile::tempdir().unwrap();
        let final_path = d.path().join("Show.ts");
        let parts = filename::with_suffix(&final_path, PARTS_SUFFIX);
        for (track, prefix, ext, n) in [("v", "v", "ts", 3), ("a", "a", "ts", 4)] {
            std::fs::create_dir_all(parts.join(track)).unwrap();
            for i in 0..n {
                std::fs::copy(fx.join(format!("{prefix}{i}.{ext}")), parts.join(track).join(format!("{i:012}.seg"))).unwrap();
            }
        }
        // A file already named like the target: the MP4 gets a fresh name.
        std::fs::write(d.path().join("Show.mp4"), b"taken").unwrap();
        let out = builtin_remux(&parts, true, &final_path).expect("remuxed");
        assert_eq!(out.extension().unwrap(), "mp4");
        assert_ne!(out, d.path().join("Show.mp4"));
        let data = std::fs::read(&out).unwrap();
        assert_eq!(&data[4..8], b"ftyp");
        assert!(!filename::with_suffix(&out, ".tmp").exists());
        // Not TS: no output, caller keeps the raw stream.
        std::fs::write(parts.join("v").join("000000000000.seg"), vec![7u8; 100_000]).unwrap();
        assert!(builtin_remux(&parts, true, &final_path).is_none());
    }

    fn encrypt(data: &[u8], key: &[u8; 16], iv: &[u8; 16]) -> Vec<u8> {
        use aes::cipher::{BlockEncryptMut, block_padding::Pkcs7};
        let mut buf = data.to_vec();
        buf.resize(data.len() + 16, 0);
        let n = cbc::Encryptor::<aes::Aes128>::new(key.into(), iv.into()).encrypt_padded_mut::<Pkcs7>(&mut buf, data.len()).unwrap().len();
        buf.truncate(n);
        buf
    }

    #[test]
    fn streaming_decryption_matches_whole_segment() {
        let (key, iv) = (*b"0123456789abcdef", [7u8; 16]);
        let mut seed = 0x1234_5678_9abc_def0u64;
        let mut next = move || {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            seed
        };
        // Lengths around the block size (a whole padding block when it divides evenly).
        for len in [0usize, 1, 15, 16, 17, 31, 32, 33, 1000, 4096, 70_001] {
            let plain: Vec<u8> = (0..len).map(|i| (i * 31 % 251) as u8).collect();
            let enc = encrypt(&plain, &key, &iv);
            for _ in 0..8 {
                let mut c = CbcStream::new(&key, &iv);
                let mut out = Vec::new();
                let mut rest = &enc[..];
                while !rest.is_empty() {
                    let n = (next() as usize % 40).min(rest.len()).max(1);
                    out.extend_from_slice(c.update(&rest[..n]));
                    rest = &rest[n..];
                }
                out.extend(c.finish().expect("valid padding"));
                assert_eq!(out, plain, "len {len}");
            }
        }
        // Not whole blocks, empty, or the wrong key: an error, never a panic.
        let enc = encrypt(b"hello world, this is a test", &key, &iv);
        let mut c = CbcStream::new(&key, &iv);
        c.update(&enc[..enc.len() - 1]);
        assert!(c.finish().is_none());
        assert!(CbcStream::new(&key, &iv).finish().is_none());
        let mut bad = 0;
        for k in 0..50u8 {
            let mut c = CbcStream::new(&[k; 16], &iv);
            c.update(&enc);
            bad += c.finish().is_none() as u32;
        }
        assert!(bad > 40, "a wrong key is caught by the padding check (almost always)");
    }

    #[test]
    fn runs_split_where_the_init_section_changes() {
        let d = tempfile::tempdir().unwrap();
        let w = |n: &str, b: &[u8]| std::fs::write(d.path().join(n), b).unwrap();
        w("init.seg", b"I0");
        for s in [0u64, 1, 2, 3, 5] {
            w(&format!("{s:012}.seg"), format!("s{s}").as_bytes());
        }
        w("000000000002.init", b"I1");
        w("000000000004.init", b"I2"); // its segment (4) expired: no run
        w("000000000005.init", b"I3");
        w("track.id", b"x");
        let r = runs(d.path()).unwrap();
        let names = |v: &[PathBuf]| v.iter().map(|p| p.file_name().unwrap().to_string_lossy().into_owned()).collect::<Vec<_>>();
        assert_eq!(r.len(), 3);
        assert_eq!(r[0].0.as_deref(), Some(d.path().join("init.seg").as_path()));
        assert_eq!(names(&r[0].1), ["000000000000.seg", "000000000001.seg"]);
        assert_eq!(names(&r[1].1), ["000000000002.seg", "000000000003.seg"]);
        assert_eq!(names(&r[2].1), ["000000000005.seg"]);
        assert_eq!(segment_files(d.path()).unwrap().len(), 5);
        let out = d.path().join("out.mp4");
        concat(d.path(), &out).unwrap();
        assert_eq!(std::fs::read(&out).unwrap(), b"I0s0s1I1s2s3I3s5");
        // One run: plain concatenation, and nothing for ffmpeg to do.
        let one = tempfile::tempdir().unwrap();
        std::fs::write(one.path().join("init.seg"), b"I").unwrap();
        std::fs::write(one.path().join("000000000000.seg"), b"a").unwrap();
        assert!(!join_runs(Path::new("no-such-ffmpeg"), one.path(), &out).unwrap());
        concat(one.path(), &out).unwrap();
        assert_eq!(std::fs::read(&out).unwrap(), b"Ia");
        // ffmpeg missing: false, and the run files are cleaned up.
        assert!(!join_runs(Path::new("no-such-ffmpeg"), d.path(), &d.path().join("joined.mp4")).unwrap());
        assert!(!d.path().join("run-0.mp4").exists() && !d.path().join("runs.txt").exists());
    }

    #[test]
    fn views_bucketed() {
        let v = progress_views(&[true, true, false, false], 400);
        assert_eq!(v.len(), 4);
        assert_eq!(v[0].done, v[0].end);
        assert_eq!(v[3].done, v[3].start);
    }
}
