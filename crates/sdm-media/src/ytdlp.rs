//! Video pages via yt-dlp (thousands of supported sites). Runs the managed yt-dlp as a
//! subprocess and translates its machine-readable progress into SDM progress.

use crate::MediaOutcome;
use crate::tools;
use sdm_engine::{Error, Phase, Progress, Result, reqwest};
use std::path::PathBuf;
use std::process::Stdio;
use tokio::io::{AsyncBufReadExt, AsyncRead, BufReader};
use tokio::sync::mpsc;
use tokio::sync::watch;
use tokio_util::sync::CancellationToken;

/// How yt-dlp reaches the network: the proxy and adapter SDM's own downloads use for the
/// same link, so a video page never goes around the VPN binding or the proxy.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct ToolNet {
    /// `Some(url)`: this proxy. `Some("")`: no proxy at all (also none from Windows).
    /// `None`: yt-dlp's own default (the Windows proxy settings).
    pub proxy: Option<String>,
    /// Send from this local address (the bound network adapter).
    pub source_address: Option<std::net::IpAddr>,
}

impl ToolNet {
    /// yt-dlp options for this network policy.
    pub fn args(&self) -> Vec<String> {
        let mut a = Vec::new();
        if let Some(p) = &self.proxy {
            a.push("--proxy".into());
            a.push(p.clone());
        }
        if let Some(ip) = self.source_address {
            a.push("--source-address".into());
            a.push(ip.to_string());
            // Only this address family can leave through that adapter.
            a.push(if ip.is_ipv4() { "--force-ipv4" } else { "--force-ipv6" }.into());
        }
        if !a.is_empty() {
            // yt-dlp fetches HLS itself; ffmpeg as the downloader would ignore both options.
            a.extend(["--downloader".into(), "m3u8:native".into()]);
        }
        a
    }
}

#[derive(Debug, Clone)]
pub struct MediaRequest {
    pub url: String,
    pub headers: Vec<(String, String)>,
    pub dest_dir: PathBuf,
    pub file_name: Option<String>,
    /// yt-dlp format selector; default picks the best quality available.
    pub format: Option<String>,
    /// Conversion, subtitles, SponsorBlock, embedding.
    pub extras: MediaExtras,
    /// Proxy and adapter.
    pub net: ToolNet,
    /// This download's own speed limit, bytes/s.
    pub rate_limit: Option<u64>,
}

/// Post-processing for video pages (roadmap 6.3). Everything except plain subtitle
/// files needs ffmpeg; without it the options are skipped and [`notes`] says so.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct MediaExtras {
    /// Sound only (the "Audio only" quality).
    pub audio_only: bool,
    /// Convert the sound to "mp3", "m4a" or "opus".
    pub audio_format: Option<String>,
    /// Subtitle languages (`--sub-langs`, e.g. "en.*,de"); None = no subtitles.
    pub sub_langs: Option<String>,
    /// SponsorBlock categories to cut out (`--sponsorblock-remove`); None = off.
    pub sponsorblock_remove: Option<String>,
    /// Embed chapters, metadata and the thumbnail.
    pub embed_metadata: bool,
}

impl MediaExtras {
    /// The options for one download: the Settings plus its quality key ("audio", "audio-mp3", …).
    pub fn from_settings(s: &sdm_proto::Settings, quality: Option<&str>) -> Self {
        let audio_only = crate::quality::is_audio(quality);
        let some = |v: &str| Some(v.trim().to_string()).filter(|v| !v.is_empty());
        MediaExtras {
            audio_only,
            audio_format: crate::quality::audio_preset(quality, &s.media_audio_format),
            sub_langs: if s.media_subtitles && !audio_only { some(&s.media_sub_langs) } else { None },
            sponsorblock_remove: some(&s.media_sponsorblock),
            embed_metadata: s.media_embed_metadata,
        }
    }
}

/// `--sub-langs` value: comma-separated, blanks dropped.
fn clean_list(v: &str) -> Option<String> {
    let parts: Vec<&str> = v.split(',').map(str::trim).filter(|p| !p.is_empty()).collect();
    (!parts.is_empty()).then(|| parts.join(","))
}

/// SponsorBlock categories yt-dlp accepts for removal (an unknown one makes it fail).
const SPONSORBLOCK: [&str; 12] = ["all", "default", "sponsor", "intro", "outro", "selfpromo", "preview", "filler", "interaction", "music_offtopic", "hook", "chapter"];

fn clean_sponsorblock(v: &str) -> Option<String> {
    let parts: Vec<String> = v
        .split(',')
        .map(|p| p.trim().to_ascii_lowercase())
        .filter(|p| SPONSORBLOCK.contains(&p.strip_prefix('-').unwrap_or(p)))
        .collect();
    (!parts.is_empty()).then(|| parts.join(","))
}

fn audio_format(x: &MediaExtras) -> Option<&str> {
    x.audio_format.as_deref().filter(|f| matches!(*f, "mp3" | "m4a" | "opus"))
}

/// What the options could not do without ffmpeg, for the download's activity log.
pub fn notes(x: &MediaExtras, ffmpeg: bool) -> Vec<String> {
    if ffmpeg {
        return Vec::new();
    }
    let mut n = Vec::new();
    if let Some(f) = audio_format(x) {
        n.push(format!("Kept the sound in its original format: converting to {} needs ffmpeg", f.to_ascii_uppercase()));
    }
    if x.sub_langs.as_deref().and_then(clean_list).is_some() {
        n.push("Subtitles saved next to the video: embedding them needs ffmpeg".into());
    }
    if x.sponsorblock_remove.as_deref().and_then(clean_sponsorblock).is_some() {
        n.push("SponsorBlock segments not cut: that needs ffmpeg".into());
    }
    if x.embed_metadata {
        n.push("Chapters, metadata and thumbnail not embedded: that needs ffmpeg".into());
    }
    n
}

const PROGRESS_TEMPLATE: &str = "download:SDMP|%(progress.status)s|%(progress.downloaded_bytes)s|%(progress.total_bytes)s|%(progress.total_bytes_estimate)s|%(progress.speed)s|%(progress.eta)s";

/// Forward lines from a child pipe, decoding lossily (yt-dlp may emit non-UTF-8 bytes).
fn pipe_lines<R: AsyncRead + Unpin + Send + 'static>(r: R) -> mpsc::UnboundedReceiver<String> {
    let (tx, rx) = mpsc::unbounded_channel();
    tokio::spawn(async move {
        let mut r = BufReader::new(r);
        let mut buf = Vec::new();
        loop {
            buf.clear();
            match r.read_until(b'\n', &mut buf).await {
                Ok(0) | Err(_) => break,
                Ok(_) => {
                    let line = String::from_utf8_lossy(&buf).trim_end_matches(['\r', '\n']).to_string();
                    if tx.send(line).is_err() {
                        break;
                    }
                }
            }
        }
    });
    rx
}

/// Lower-case ASCII letters and digits only: names compared this way survive console
/// encoding mix-ups and yt-dlp's character substitutions.
fn skeleton(s: &str) -> String {
    s.chars().filter(char::is_ascii_alphanumeric).map(|c| c.to_ascii_lowercase()).collect()
}

/// Newest finished file in `dir` modified after `since` (fallback when the reported path
/// doesn't exist, e.g. because of a console encoding mismatch). Another download may be
/// saving into the same folder, so when `hints` (the reported name, the title, the
/// requested name) say anything, the file's name must start like one of them.
fn newest_output(dir: &std::path::Path, since: std::time::SystemTime, hints: &[&str]) -> Option<PathBuf> {
    let keys: Vec<String> = hints.iter().map(|h| skeleton(h).chars().take(16).collect::<String>()).filter(|k| k.len() >= 3).collect();
    std::fs::read_dir(dir)
        .ok()?
        .filter_map(|e| e.ok())
        .filter(|e| {
            let n = e.file_name().to_string_lossy().to_ascii_lowercase();
            !(n.ends_with(".part") || n.ends_with(".ytdl") || n.contains(".part-frag") || n.ends_with(".temp"))
                // Subtitles and thumbnails written next to the video.
                && ![".vtt", ".srt", ".ass", ".ttml", ".srv3", ".json3", ".jpg", ".png", ".webp"].iter().any(|x| n.ends_with(x))
        })
        .filter_map(|e| Some((e.metadata().ok()?.modified().ok()?, e.path())))
        .filter(|(t, p)| *t >= since && p.is_file())
        .filter(|(_, p)| {
            let stem = skeleton(&p.file_stem().unwrap_or_default().to_string_lossy());
            keys.is_empty() || keys.iter().any(|k| stem.starts_with(k.as_str()))
        })
        .max_by_key(|(t, _)| *t)
        .map(|(_, p)| p)
}

fn num(s: &str) -> Option<f64> {
    s.trim().parse::<f64>().ok().filter(|v| v.is_finite())
}

/// Build the yt-dlp argument list (pure; tested).
pub fn build_args(req: &MediaRequest, ffmpeg: Option<&std::path::Path>) -> Vec<String> {
    let mut a: Vec<String> = [
        "--newline",
        "--no-colors",
        "--no-playlist",
        "--continue",
        "--no-mtime",
        // `--print` implies `--quiet`, which turns the progress lines off unless asked for.
        "--progress",
        "--progress-template",
        PROGRESS_TEMPLATE,
        "--print",
        "before_dl:SDMT|%(title)s",
        "--print",
        "after_move:SDMF|%(filepath)s",
        "--no-simulate",
    ]
    .iter()
    .map(|s| s.to_string())
    .collect();
    a.push("-P".into());
    a.push(req.dest_dir.to_string_lossy().into_owned());
    let template = match req.file_name.as_deref().filter(|n| !n.trim().is_empty()) {
        Some(n) => {
            let stem = n.rsplit_once('.').map(|(s, _)| s).unwrap_or(n);
            format!("{}.%(ext)s", sdm_engine::filename::sanitize(stem).replace('%', "%%"))
        }
        None => "%(title).150B [%(id)s].%(ext)s".to_string(),
    };
    a.push("-o".into());
    a.push(template);
    let x = &req.extras;
    let mut push = |args: &[&str]| a.extend(args.iter().map(|s| s.to_string()));
    match (ffmpeg, audio_format(x)) {
        // Extract and convert the sound; take the closest original to avoid a lossy hop.
        (Some(ff), Some(fmt)) => {
            push(&["--ffmpeg-location", &ff.to_string_lossy()]);
            let pick = match fmt {
                "opus" => "ba[acodec^=opus]/ba/b",
                "m4a" => "ba[ext=m4a]/ba/b",
                _ => "ba/b",
            };
            push(&["-f", pick, "-x", "--audio-format", fmt]);
            if fmt == "mp3" {
                push(&["--audio-quality", "0"]);
            }
        }
        (Some(ff), None) => {
            push(&["--ffmpeg-location", &ff.to_string_lossy()]);
            push(&["-f", req.format.as_deref().unwrap_or("bv*+ba/b"), "--merge-output-format", "mp4/mkv"]);
        }
        // Without ffmpeg only single-file formats can be saved (and nothing converted).
        (None, _) => push(&["-f", req.format.as_deref().unwrap_or("b")]),
    }
    let video = !x.audio_only && audio_format(x).is_none();
    if let Some(langs) = x.sub_langs.as_deref().and_then(clean_list).filter(|_| video) {
        push(&["--write-subs", "--sub-langs", &langs]);
        if ffmpeg.is_some() {
            push(&["--convert-subs", "srt", "--embed-subs"]);
        }
    }
    if ffmpeg.is_some() {
        if let Some(cats) = x.sponsorblock_remove.as_deref().and_then(clean_sponsorblock) {
            push(&["--sponsorblock-remove", &cats]);
        }
        if x.embed_metadata {
            push(&["--embed-metadata", "--embed-chapters"]);
            // Thumbnails go into MP4/MKV/MP3/M4A/Opus; a WebM video becomes MKV so the
            // embedding cannot fail. Untouched sound-only files keep their format.
            if video || audio_format(x).is_some() {
                push(&["--embed-thumbnail"]);
            }
        }
        let embeds_into_video = video && (x.embed_metadata || x.sub_langs.as_deref().and_then(clean_list).is_some());
        if embeds_into_video {
            push(&["--remux-video", "webm>mkv"]);
        }
    }
    a.extend(req.net.args());
    if let Some(r) = req.rate_limit.filter(|r| *r > 0) {
        a.push("--limit-rate".into());
        a.push(r.to_string());
    }
    for (k, v) in &req.headers {
        a.push("--add-header".into());
        a.push(format!("{k}:{v}"));
    }
    a.push("--".into());
    a.push(req.url.clone());
    a
}

pub async fn run(
    client: reqwest::Client,
    req: MediaRequest,
    progress: watch::Sender<Progress>,
    cancel: CancellationToken,
) -> Result<MediaOutcome> {
    let mut p = Progress::new(&req.url);
    p.phase = Phase::Probing;
    progress.send_replace(p.clone());
    // A reading of the page made for its quality list (SDM's dialog, the browser button's
    // early lookup) spares yt-dlp reading it again: the download starts at once. One
    // still being made is waited for, which is sooner than starting over.
    let reading = tokio::select! {
        r = crate::info::existing(&req.url) => r,
        _ = cancel.cancelled() => {
            p.phase = Phase::Paused;
            progress.send_replace(p);
            return Ok(MediaOutcome::Paused);
        }
    };
    tracing::info!(url = %req.url, kept = reading.is_some(), "yt-dlp download: page reading");
    if let Some(json) = reading {
        match run_once(&client, &req, &progress, &cancel, Some(&json)).await {
            // Its links may have expired: read the page again, once.
            Err(e) if !cancel.is_cancelled() && progress.borrow().downloaded == 0 => {
                tracing::info!(url = %req.url, "yt-dlp failed with the kept reading ({e}); reading the page again");
                crate::info::forget(&req.url);
            }
            r => return r,
        }
    }
    run_once(&client, &req, &progress, &cancel, None).await
}

/// One yt-dlp run; `reading` = the page's kept reading (`--load-info-json`) instead of the link.
async fn run_once(
    client: &reqwest::Client,
    req: &MediaRequest,
    progress: &watch::Sender<Progress>,
    cancel: &CancellationToken,
    reading: Option<&[u8]>,
) -> Result<MediaOutcome> {
    let mut p = Progress::new(&req.url);
    p.phase = Phase::Probing;
    progress.send_replace(p.clone());
    let fail = |p: &mut Progress, e: &Error| {
        p.phase = Phase::Failed;
        p.error = Some(e.to_string());
        progress.send_replace(p.clone());
    };

    let exe = match tools::ensure_ytdlp_with(client, &req.net).await {
        Ok(e) => e,
        Err(e) => {
            fail(&mut p, &e);
            return Err(e);
        }
    };
    if reading.is_none() {
        tools::ensure_js_runtime(client, &req.url).await;
    }
    std::fs::create_dir_all(&req.dest_dir)?;
    let ffmpeg = tools::find_ffmpeg();
    for n in notes(&req.extras, ffmpeg.is_some()) {
        tracing::info!("{n}");
    }
    let mut req_args = req.clone();
    // Lives until yt-dlp has finished (then the file is deleted).
    let cookies = tools::CookieFile::take(&mut req_args.headers, &req.url, &tools::tools_dir());
    let mut args = build_args(&req_args, ffmpeg.as_deref());
    if let Some(c) = &cookies {
        tools::add_cookies_arg(&mut args, c);
    }
    // Lives until yt-dlp has finished, like the cookies.
    let info_file = reading.and_then(|j| crate::info::InfoFile::write(j, &tools::tools_dir()));
    if let Some(f) = &info_file {
        crate::info::use_reading(&mut args, f);
    }
    let mut cmd = tools::ytdlp_command(&exe);
    cmd.args(args).stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::piped()).kill_on_drop(true);
    let started = std::time::SystemTime::now() - std::time::Duration::from_secs(2);
    let mut child = cmd.spawn().map_err(|e| Error::Tool(format!("cannot start yt-dlp: {e}")))?;
    // yt-dlp starts ffmpeg for merging and conversion; killing yt-dlp alone would leave it.
    let mut job = tools::KillTree::new(&child);
    let mut out = pipe_lines(child.stdout.take().unwrap());
    let mut err = pipe_lines(child.stderr.take().unwrap());
    let mut err_closed = false;

    p.phase = Phase::Downloading;
    p.resumable = true;
    progress.send_replace(p.clone());

    let mut final_path: Option<PathBuf> = None;
    let mut last_error = String::new();
    let mut logged = 0;
    // yt-dlp downloads video and audio streams one after another; keep a running base.
    let mut base: u64 = 0;
    let mut base_total: u64 = 0;
    let status = loop {
        tokio::select! {
            line = out.recv() => match line {
                Some(l) => {
                    if let Some(rest) = l.strip_prefix("SDMP|") {
                        let f: Vec<&str> = rest.split('|').collect();
                        if f.len() >= 6 {
                            let done = num(f[1]).unwrap_or(0.0) as u64;
                            let total = num(f[2]).or_else(|| num(f[3])).map(|t| t as u64);
                            p.downloaded = base + done;
                            p.total = total.map(|t| base_total + t);
                            p.speed = num(f[4]).unwrap_or(0.0);
                            p.eta_secs = num(f[5]);
                            p.connections = 1;
                            if f[0] == "finished" {
                                base += done;
                                base_total += total.unwrap_or(done);
                            }
                            progress.send_replace(p.clone());
                        }
                    } else if let Some(t) = l.strip_prefix("SDMT|") {
                        p.file_name = Some(t.to_string());
                        progress.send_replace(p.clone());
                    } else if let Some(f) = l.strip_prefix("SDMF|") {
                        final_path = Some(PathBuf::from(f.trim()));
                    }
                }
                None => break child.wait().await,
            },
            line = err.recv(), if !err_closed => match line {
                Some(l) => {
                    // Warnings and retries explain a slow or stalled start in the log.
                    if (l.contains("WARNING") || l.contains("Retrying") || l.contains("ERROR")) && logged < 20 {
                        logged += 1;
                        tracing::info!(url = %req.url, "yt-dlp: {}", l.trim());
                    }
                    if l.contains("ERROR") || last_error.is_empty() {
                        last_error = l.trim().to_string();
                    }
                }
                // Closed: stop polling it (it would return None at once, forever).
                None => err_closed = true,
            },
            _ = cancel.cancelled() => {
                // The job takes ffmpeg (and any other helper yt-dlp started) down too.
                drop(job.take());
                let _ = child.kill().await;
                p.phase = Phase::Paused;
                p.speed = 0.0;
                p.connections = 0;
                progress.send_replace(p);
                // Re-running the same request continues yt-dlp's .part files.
                return Ok(MediaOutcome::Paused);
            }
        }
    };
    // Drain remaining stderr for a useful message.
    while let Some(l) = err.recv().await {
        if l.contains("ERROR") {
            last_error = l.trim().to_string();
        }
    }
    let ok = status.as_ref().is_ok_and(|s| s.success());
    let reported_stem = final_path.as_ref().and_then(|f| f.file_stem()).map(|s| s.to_string_lossy().into_owned());
    let requested_stem = req.file_name.as_deref().map(|n| n.rsplit_once('.').map_or(n, |(s, _)| s));
    let hints: Vec<&str> = [reported_stem.as_deref(), p.file_name.as_deref(), requested_stem].into_iter().flatten().collect();
    let final_path = match final_path {
        Some(p) if p.is_file() => Some(p),
        Some(p) => {
            tracing::warn!(reported = %p.display(), "yt-dlp reported a missing path; locating output");
            newest_output(&req.dest_dir, started, &hints)
        }
        None if ok => newest_output(&req.dest_dir, started, &hints),
        None => None,
    };
    match (ok, final_path) {
        (true, Some(path)) => {
            let size = std::fs::metadata(&path).map(|m| m.len()).unwrap_or(p.downloaded);
            p.phase = Phase::Completed;
            p.file_name = path.file_name().map(|n| n.to_string_lossy().into_owned());
            p.file_path = Some(path.clone());
            p.downloaded = size;
            p.total = Some(size);
            p.speed = 0.0;
            p.connections = 0;
            progress.send_replace(p);
            Ok(MediaOutcome::Completed { path, size })
        }
        _ => {
            let msg = last_error.trim_start_matches("ERROR:").trim().to_string();
            let e = Error::Tool(if msg.is_empty() { "yt-dlp failed".into() } else { format!("yt-dlp: {msg}") });
            fail(&mut p, &e);
            Err(e)
        }
    }
}

/// The options for a one-shot yt-dlp call on `url` (format list, playlist): `first`, the
/// network policy, the headers, and the cookies as a cookies.txt (keep the returned file
/// until yt-dlp has finished).
pub(crate) fn page_args(first: &[&str], url: &str, headers: &[(String, String)], net: &ToolNet) -> (Vec<String>, Option<tools::CookieFile>) {
    let mut headers = headers.to_vec();
    let cookies = tools::CookieFile::take(&mut headers, url, &tools::tools_dir());
    let mut a: Vec<String> = first.iter().map(|s| s.to_string()).collect();
    a.extend(net.args());
    for (k, v) in &headers {
        a.push("--add-header".into());
        a.push(format!("{k}:{v}"));
    }
    a.push("--".into());
    a.push(url.to_string());
    if let Some(c) = &cookies {
        tools::add_cookies_arg(&mut a, c);
    }
    (a, cookies)
}

/// `yt-dlp --flat-playlist -J`: a playlist's or channel's entries (link, title,
/// length) without reading every video.
pub async fn flat_playlist(client: &reqwest::Client, url: &str, headers: &[(String, String)], net: &ToolNet) -> Result<serde_json::Value> {
    let exe = tools::ensure_ytdlp_with(client, net).await?;
    tools::ensure_js_runtime(client, url).await;
    let (args, _cookies) = page_args(&["--flat-playlist", "-J", "--yes-playlist", "--no-warnings"], url, headers, net);
    let mut cmd = tools::ytdlp_command(&exe);
    cmd.args(args).stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::piped()).kill_on_drop(true);
    let out = tokio::time::timeout(std::time::Duration::from_secs(180), cmd.output())
        .await
        .map_err(|_| Error::Tool("yt-dlp took too long to list the playlist".into()))?
        .map_err(|e| Error::Tool(format!("cannot start yt-dlp: {e}")))?;
    if !out.status.success() {
        let err = String::from_utf8_lossy(&out.stderr);
        let line = err.lines().rev().find(|l| l.contains("ERROR")).unwrap_or("yt-dlp could not read this playlist").trim();
        return Err(Error::Tool(line.trim_start_matches("ERROR:").trim().to_string()));
    }
    serde_json::from_slice(&out.stdout).map_err(|e| Error::Tool(format!("unexpected yt-dlp output: {e}")))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn args() {
        let r = MediaRequest {
            url: "https://video.test/watch?v=1".into(),
            headers: vec![("Referer".into(), "https://video.test/".into())],
            dest_dir: PathBuf::from("C:/dl"),
            file_name: Some("50% off.mp4".into()),
            format: None,
            extras: MediaExtras::default(),
            net: ToolNet::default(),
            rate_limit: None,
        };
        let a = build_args(&r, None);
        assert_eq!(a.last().unwrap(), "https://video.test/watch?v=1");
        assert_eq!(a[a.len() - 2], "--");
        let o = a.iter().position(|x| x == "-o").unwrap();
        assert_eq!(a[o + 1], "50%% off.%(ext)s");
        let f = a.iter().position(|x| x == "-f").unwrap();
        assert_eq!(a[f + 1], "b");
        assert!(a.contains(&"Referer:https://video.test/".to_string()));
        let with_ff = build_args(&r, Some(std::path::Path::new("C:/ff/ffmpeg.exe")));
        assert!(with_ff.contains(&"bv*+ba/b".to_string()));
        assert!(!with_ff.iter().any(|x| x.starts_with("--embed") || x.contains("sub")), "defaults add nothing");
    }

    fn req(extras: MediaExtras) -> MediaRequest {
        MediaRequest {
            url: "https://video.test/watch?v=1".into(),
            headers: vec![],
            dest_dir: PathBuf::from("C:/dl"),
            file_name: None,
            format: Some("bv*[height<=720]+ba/b".into()),
            extras,
            net: ToolNet::default(),
            rate_limit: None,
        }
    }


    #[test]
    fn network_policy_reaches_ytdlp() {
        assert!(ToolNet::default().args().is_empty(), "nothing set: yt-dlp's defaults");
        let mut r = req(MediaExtras::default());
        r.net = ToolNet { proxy: Some("socks5://127.0.0.1:1080".into()), source_address: Some("10.2.0.2".parse().unwrap()) };
        let a = build_args(&r, None);
        let at = |k: &str| a.iter().position(|x| x == k).map(|i| a[i + 1].clone());
        assert_eq!(at("--proxy").as_deref(), Some("socks5://127.0.0.1:1080"));
        assert_eq!(at("--source-address").as_deref(), Some("10.2.0.2"));
        assert!(a.contains(&"--force-ipv4".to_string()));
        assert_eq!(at("--downloader").as_deref(), Some("m3u8:native"));
        r.rate_limit = Some(262144);
        assert!(build_args(&r, None).windows(2).any(|w| w[0] == "--limit-rate" && w[1] == "262144"));
        assert!(a.iter().position(|x| x == "--proxy") < a.iter().position(|x| x == "--"), "options come before the link");
        // Direct: an empty proxy, so the Windows proxy isn't used either.
        let direct = ToolNet { proxy: Some(String::new()), source_address: Some("fd00::2".parse().unwrap()) }.args();
        assert_eq!(&direct[..2], ["--proxy".to_string(), String::new()]);
        assert!(direct.contains(&"--force-ipv6".to_string()));
    }

    fn ff() -> Option<&'static std::path::Path> {
        Some(std::path::Path::new("C:/ff/ffmpeg.exe"))
    }

    /// The value after `flag`, if present.
    fn val<'a>(a: &'a [String], flag: &str) -> Option<&'a str> {
        a.iter().position(|x| x == flag).map(|i| a[i + 1].as_str())
    }

    fn has(a: &[String], flag: &str) -> bool {
        a.iter().any(|x| x == flag)
    }

    #[test]
    fn audio_conversion_presets() {
        for (fmt, pick) in [("mp3", "ba/b"), ("m4a", "ba[ext=m4a]/ba/b"), ("opus", "ba[acodec^=opus]/ba/b")] {
            let a = build_args(&req(MediaExtras { audio_only: true, audio_format: Some(fmt.into()), ..Default::default() }), ff());
            assert_eq!(val(&a, "-f"), Some(pick), "{fmt}");
            assert!(has(&a, "-x"));
            assert_eq!(val(&a, "--audio-format"), Some(fmt));
            assert_eq!(val(&a, "--audio-quality"), (fmt == "mp3").then_some("0"));
            assert!(!has(&a, "--merge-output-format"));
        }
        // Without ffmpeg: the native sound, nothing converted.
        let x = MediaExtras { audio_only: true, audio_format: Some("mp3".into()), ..Default::default() };
        let a = build_args(&req(x.clone()), None);
        assert!(!has(&a, "-x") && !has(&a, "--audio-format"));
        assert_eq!(val(&a, "-f"), Some("bv*[height<=720]+ba/b"));
        assert_eq!(notes(&x, false), ["Kept the sound in its original format: converting to MP3 needs ffmpeg"]);
        assert!(notes(&x, true).is_empty());
        // Unknown formats are ignored.
        let a = build_args(&req(MediaExtras { audio_format: Some("wav".into()), ..Default::default() }), ff());
        assert!(!has(&a, "-x"));
    }

    #[test]
    fn subtitles() {
        let x = MediaExtras { sub_langs: Some(" en.* , de,, ".into()), ..Default::default() };
        let a = build_args(&req(x.clone()), ff());
        assert!(has(&a, "--write-subs"));
        assert_eq!(val(&a, "--sub-langs"), Some("en.*,de"));
        assert_eq!(val(&a, "--convert-subs"), Some("srt"));
        assert!(has(&a, "--embed-subs"));
        assert_eq!(val(&a, "--remux-video"), Some("webm>mkv"), "srt cannot go into WebM");
        // No ffmpeg: the subtitle files are saved as they come.
        let a = build_args(&req(x.clone()), None);
        assert!(has(&a, "--write-subs") && !has(&a, "--convert-subs") && !has(&a, "--embed-subs") && !has(&a, "--remux-video"));
        assert_eq!(notes(&x, false).len(), 1);
        // Blank list or a sound-only download: no subtitles.
        assert!(!has(&build_args(&req(MediaExtras { sub_langs: Some(" , ".into()), ..Default::default() }), ff()), "--write-subs"));
        assert!(!has(&build_args(&req(MediaExtras { audio_only: true, sub_langs: Some("en".into()), ..Default::default() }), ff()), "--write-subs"));
    }

    #[test]
    fn sponsorblock() {
        let x = MediaExtras { sponsorblock_remove: Some("Sponsor, selfpromo,-filler,bogus;rm".into()), ..Default::default() };
        let a = build_args(&req(x.clone()), ff());
        assert_eq!(val(&a, "--sponsorblock-remove"), Some("sponsor,selfpromo,-filler"));
        assert!(!has(&build_args(&req(x.clone()), None), "--sponsorblock-remove"), "cutting needs ffmpeg");
        assert_eq!(notes(&x, false), ["SponsorBlock segments not cut: that needs ffmpeg"]);
        assert!(!has(&build_args(&req(MediaExtras { sponsorblock_remove: Some("nonsense".into()), ..Default::default() }), ff()), "--sponsorblock-remove"));
        assert!(!has(&build_args(&req(MediaExtras::default()), ff()), "--sponsorblock-remove"), "off by default");
    }

    #[test]
    fn chapters_metadata_thumbnail() {
        let x = MediaExtras { embed_metadata: true, ..Default::default() };
        let a = build_args(&req(x.clone()), ff());
        for f in ["--embed-metadata", "--embed-chapters", "--embed-thumbnail"] {
            assert!(has(&a, f), "{f}");
        }
        assert_eq!(val(&a, "--remux-video"), Some("webm>mkv"));
        // Converted sound: tags and cover art too.
        let a = build_args(&req(MediaExtras { audio_only: true, audio_format: Some("mp3".into()), ..x.clone() }), ff());
        assert!(has(&a, "--embed-metadata") && has(&a, "--embed-thumbnail") && !has(&a, "--remux-video"));
        // Original sound (could be WebM/Opus): no cover art, it might not fit.
        let a = build_args(&req(MediaExtras { audio_only: true, ..x.clone() }), ff());
        assert!(has(&a, "--embed-metadata") && !has(&a, "--embed-thumbnail"));
        // Without ffmpeg nothing is embedded.
        let a = build_args(&req(x.clone()), None);
        assert!(!a.iter().any(|f| f.starts_with("--embed") || f == "--remux-video"));
        assert_eq!(notes(&x, false), ["Chapters, metadata and thumbnail not embedded: that needs ffmpeg"]);
        // The URL stays last, after `--`.
        assert_eq!(a[a.len() - 2], "--");
    }

    #[test]
    fn progress_lines_survive_print() {
        // `--print` implies `--quiet`; without `--progress` yt-dlp prints no progress at all.
        let a = build_args(&req(MediaExtras::default()), None);
        assert!(has(&a, "--progress") && has(&a, "--print"));
        assert!(a.iter().position(|x| x == "--progress") < a.iter().position(|x| x == "--"));
    }

    #[test]
    fn fallback_output_is_this_downloads_file() {
        let d = tempfile::tempdir().unwrap();
        let since = std::time::SystemTime::now() - std::time::Duration::from_secs(5);
        std::fs::write(d.path().join("My Talk [abc123].mp4"), b"mine").unwrap();
        std::thread::sleep(std::time::Duration::from_millis(50));
        // Another download finishing later in the same folder.
        std::fs::write(d.path().join("Other video [zzz999].mp4"), b"theirs").unwrap();
        std::fs::write(d.path().join("My Talk [abc123].en.vtt"), b"subs").unwrap();
        let mine = d.path().join("My Talk [abc123].mp4");
        // Reported with a garbled name, the title as yt-dlp printed it.
        assert_eq!(newest_output(d.path(), since, &["My Talk� [abc123]", "My Talk"]), Some(mine.clone()));
        assert_eq!(newest_output(d.path(), since, &["My Talk"]), Some(mine));
        // Nothing to go by: the newest file, as before.
        assert_eq!(newest_output(d.path(), since, &[]), Some(d.path().join("Other video [zzz999].mp4")));
        assert_eq!(newest_output(d.path(), since, &["Unrelated"]), None);
    }

    #[test]
    fn extras_from_settings() {
        // Old settings files (without the new fields) still load, with the defaults.
        let s: sdm_proto::Settings = serde_json::from_str(r#"{"media_max_height":720}"#).unwrap();
        assert_eq!((s.media_max_height, s.media_sub_langs.as_str(), s.media_embed_metadata, s.media_subtitles), (720, "en.*", false, false));
        assert_eq!(s.media_sponsorblock, "", "SponsorBlock off by default");
        let x = MediaExtras::from_settings(&s, None);
        assert_eq!(x, MediaExtras::default(), "nothing embedded unless turned on");
        let s = sdm_proto::Settings {
            media_audio_format: "opus".into(),
            media_subtitles: true,
            media_sub_langs: "de".into(),
            media_sponsorblock: "sponsor".into(),
            ..s
        };
        let v = MediaExtras::from_settings(&s, Some("h1080"));
        assert_eq!((v.audio_only, v.audio_format, v.sub_langs.as_deref()), (false, None, Some("de")));
        let a = MediaExtras::from_settings(&s, Some("audio"));
        assert_eq!((a.audio_only, a.audio_format.as_deref(), a.sub_langs), (true, Some("opus"), None));
        assert_eq!(MediaExtras::from_settings(&s, Some("audio-mp3")).audio_format.as_deref(), Some("mp3"));
        assert_eq!(a.sponsorblock_remove.as_deref(), Some("sponsor"));
    }
}
