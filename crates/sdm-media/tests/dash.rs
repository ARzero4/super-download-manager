use sdm_engine::{ClientConfig, Error, Phase, Progress, build_client};
use sdm_media::MediaOutcome;
use sdm_media::dash::{DashOptions, DashRequest, run};
use sdm_media::mux::fmp4;
use sdm_testserver::{DASH_SEGMENTS, Server, dash_expected};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Duration;
use tokio::sync::watch;
use tokio_util::sync::CancellationToken;

fn req(url: String, dir: &Path) -> DashRequest {
    DashRequest {
        url,
        headers: vec![],
        dest_dir: dir.to_path_buf(),
        file_name: None,
        existing_path: None,
        max_height: None,
        audio_only: false,
        audio_lang: None,
    }
}

fn opts(ffmpeg: Option<PathBuf>) -> DashOptions {
    DashOptions { concurrency: 4, limiters: vec![], ffmpeg }
}

async fn go_with(r: DashRequest, o: DashOptions, cancel: CancellationToken) -> (sdm_engine::Result<MediaOutcome>, watch::Receiver<Progress>) {
    let (tx, rx) = watch::channel(Progress::new(""));
    let client = build_client(&ClientConfig::default()).unwrap();
    let out = tokio::time::timeout(Duration::from_secs(60), run(client, r, o, tx, cancel)).await.expect("timeout");
    (out, rx)
}

/// ffmpeg deliberately off so outputs are byte-comparable.
async fn go(r: DashRequest, cancel: CancellationToken) -> (sdm_engine::Result<MediaOutcome>, watch::Receiver<Progress>) {
    go_with(r, opts(None), cancel).await
}

fn done(r: sdm_engine::Result<MediaOutcome>) -> PathBuf {
    match r.expect("dash failed") {
        MediaOutcome::Completed { path, .. } => path,
        o => panic!("unexpected {o:?}"),
    }
}

fn no_parts(dir: &Path) {
    for e in std::fs::read_dir(dir).unwrap() {
        let n = e.unwrap().file_name().to_string_lossy().into_owned();
        assert!(!n.ends_with(".sdmparts"), "leftover {n}");
    }
}

/// Each addressing style, video + separate audio, without ffmpeg: the test segments are
/// not real MP4, so the built-in joiner declines and both tracks are kept byte-exact.
async fn style(flags: &str) {
    let s = Server::start().await;
    let d = tempfile::tempdir().unwrap();
    let (r, rx) = go(req(s.url(&format!("/dash/{flags}-audio/manifest.mpd")), d.path()), CancellationToken::new()).await;
    let p = done(r);
    assert_eq!(rx.borrow().phase, Phase::Completed);
    assert_eq!(p.extension().unwrap(), "mp4");
    // "manifest" says nothing: the folder name is used.
    assert_eq!(p.file_stem().unwrap().to_string_lossy(), format!("{flags}-audio"));
    assert!(std::fs::read(&p).unwrap() == dash_expected("v1080"), "{flags}: video differs");
    let audio = d.path().join(format!("{flags}-audio (audio).m4a"));
    assert!(std::fs::read(&audio).unwrap() == dash_expected("aud"), "{flags}: audio differs");
    no_parts(d.path());
}

#[tokio::test]
async fn template_number() {
    style("number").await;
}

#[tokio::test]
async fn template_timeline() {
    style("timeline").await;
}

#[tokio::test]
async fn segment_list() {
    style("list").await;
}

#[tokio::test]
async fn segment_base_with_sidx() {
    style("base").await;
}

#[tokio::test]
async fn video_only_track_and_requested_name() {
    let s = Server::start().await;
    let d = tempfile::tempdir().unwrap();
    let mut r = req(s.url("/dash/timeline/manifest.mpd"), d.path());
    r.file_name = Some("Concert.mkv".into());
    let p = done(go(r, CancellationToken::new()).await.0);
    assert_eq!(p.file_name().unwrap(), "Concert.mp4");
    assert!(std::fs::read(&p).unwrap() == dash_expected("v1080"));
    assert_eq!(std::fs::read_dir(d.path()).unwrap().count(), 1);
}

#[tokio::test]
async fn quality_cap_and_audio_only() {
    let s = Server::start().await;
    let d = tempfile::tempdir().unwrap();
    let mut r = req(s.url("/dash/number-audio/manifest.mpd"), d.path());
    r.max_height = Some(720);
    let p = done(go(r.clone(), CancellationToken::new()).await.0);
    assert!(std::fs::read(&p).unwrap() == dash_expected("v720"), "720p picked");
    r.max_height = Some(100);
    let p = done(go(r.clone(), CancellationToken::new()).await.0);
    assert!(std::fs::read(&p).unwrap() == dash_expected("v360"), "nothing fits: the lowest");
    r.audio_only = true;
    let p = done(go(r, CancellationToken::new()).await.0);
    assert_eq!(p.extension().unwrap(), "m4a");
    assert!(std::fs::read(&p).unwrap() == dash_expected("aud"));

    let client = build_client(&ClientConfig::default()).unwrap();
    let c = sdm_media::quality::dash_choices(&client, &s.url("/dash/base-audio/manifest.mpd"), &[]).await.unwrap();
    assert_eq!(c.choices.iter().map(|c| c.key.as_str()).collect::<Vec<_>>(), ["h1080", "h720", "h360", "audio"]);
    assert_eq!(c.choices[1].size, Some((3_128_000.0 * 14.0 / 8.0) as u64));
}

#[tokio::test]
async fn drm_is_refused() {
    let s = Server::start().await;
    let d = tempfile::tempdir().unwrap();
    let (r, rx) = go(req(s.url("/dash/number-drm-audio/manifest.mpd"), d.path()), CancellationToken::new()).await;
    assert!(matches!(&r, Err(Error::Drm(s)) if s == "Widevine"), "{r:?}");
    assert!(rx.borrow().error.as_deref().unwrap().contains("DRM"));
    assert_eq!(std::fs::read_dir(d.path()).unwrap().count(), 0, "nothing written");
}

#[tokio::test]
async fn pause_and_resume() {
    let s = Server::start().await;
    let d = tempfile::tempdir().unwrap();
    let cancel = CancellationToken::new();
    let c2 = cancel.clone();
    // Pause once the first segment is on disk (a fixed delay failed under heavy load:
    // nothing had arrived yet).
    let watch = d.path().to_path_buf();
    tokio::spawn(async move {
        let has_segment = |root: &std::path::Path| -> bool {
            let Ok(rd) = std::fs::read_dir(root) else { return false };
            rd.flatten().filter(|e| e.file_name().to_string_lossy().ends_with(".sdmparts")).any(|p| {
                ["v", "a"].iter().any(|t| std::fs::read_dir(p.path().join(t)).is_ok_and(|mut d| d.any(|e| e.is_ok_and(|e| e.file_name().to_string_lossy().starts_with('0')))))
            })
        };
        let t = std::time::Instant::now();
        while !has_segment(&watch) && t.elapsed() < Duration::from_secs(20) {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        c2.cancel();
    });
    let mut r = req(s.url("/dash/timeline-slow-audio/manifest.mpd"), d.path());
    let (out, rx) = go(r.clone(), cancel).await;
    assert!(matches!(out, Ok(MediaOutcome::Paused)), "{out:?}");
    assert_eq!(rx.borrow().phase, Phase::Paused);
    let path = rx.borrow().file_path.clone().unwrap();
    let parts = PathBuf::from(format!("{}.sdmparts", path.display()));
    let count = |t: &str| std::fs::read_dir(parts.join(t)).map_or(0, |d| d.filter(|e| e.as_ref().unwrap().file_name().to_string_lossy().starts_with('0')).count() as u64);
    let have = count("v") + count("a");
    assert!(have > 0 && have < 2 * DASH_SEGMENTS, "had {have} segments");
    r.existing_path = Some(path.clone());
    let p = done(go(r, CancellationToken::new()).await.0);
    assert_eq!(p, path);
    assert!(std::fs::read(&p).unwrap() == dash_expected("v1080"));
    no_parts(d.path());
}

#[tokio::test]
async fn resume_with_another_quality_starts_that_track_over() {
    let s = Server::start().await;
    let d = tempfile::tempdir().unwrap();
    let cancel = CancellationToken::new();
    let c2 = cancel.clone();
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(150)).await;
        c2.cancel();
    });
    let mut r = req(s.url("/dash/number-slow/manifest.mpd"), d.path());
    let (out, rx) = go(r.clone(), cancel).await;
    assert!(matches!(out, Ok(MediaOutcome::Paused)), "{out:?}");
    let path = rx.borrow().file_path.clone().unwrap();
    r.existing_path = Some(path.clone());
    r.max_height = Some(360);
    let p = done(go(r, CancellationToken::new()).await.0);
    assert_eq!(p, path);
    assert!(std::fs::read(&p).unwrap() == dash_expected("v360"), "no 1080p segments mixed in");
}

// ------------------------------------------------------------------ real fMP4 (ffmpeg-made fixture)

fn fixture() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/dash")
}

fn ffmpeg() -> Option<PathBuf> {
    sdm_media::tools::find_ffmpeg()
}

/// `(codec_type, codec_name, duration)` of each stream, via ffprobe (None without it).
fn probe(p: &Path) -> Option<Vec<(String, String, f64)>> {
    let ffprobe = ffmpeg()?.with_file_name(if cfg!(windows) { "ffprobe.exe" } else { "ffprobe" });
    if !ffprobe.is_file() {
        return None;
    }
    let out = Command::new(ffprobe)
        .args(["-v", "error", "-show_entries", "stream=codec_type,codec_name:format=duration", "-of", "csv=p=0"])
        .arg(p)
        .output()
        .ok()?;
    assert!(out.status.success(), "ffprobe failed: {}", String::from_utf8_lossy(&out.stderr));
    let text = String::from_utf8_lossy(&out.stdout).into_owned();
    let lines: Vec<&str> = text.lines().filter(|l| !l.trim().is_empty()).collect();
    let duration: f64 = lines.last()?.trim().parse().ok()?;
    Some(lines[..lines.len() - 1].iter().map(|l| {
        let mut f = l.split(',');
        let name = f.next().unwrap_or("").to_string();
        let kind = f.next().unwrap_or("").to_string();
        (kind, name, duration)
    }).collect())
}

/// Decode the whole file; ffmpeg must report no errors.
fn decodes_clean(p: &Path) {
    let Some(ff) = ffmpeg() else { return };
    let out = Command::new(ff).args(["-v", "error", "-i"]).arg(p).args(["-f", "null", "-"]).output().unwrap();
    assert!(out.status.success());
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(err.trim().is_empty(), "decode errors: {err}");
}

fn check_av(p: &Path) {
    let data = std::fs::read(p).unwrap();
    assert_eq!(&data[4..8], b"ftyp");
    let Some(streams) = probe(p) else {
        eprintln!("ffprobe not found; skipping stream checks");
        return;
    };
    let kinds: Vec<(&str, &str)> = streams.iter().map(|(k, n, _)| (k.as_str(), n.as_str())).collect();
    assert_eq!(kinds, [("video", "h264"), ("audio", "aac")], "{streams:?}");
    let dur = streams[0].2;
    assert!((dur - 3.0).abs() < 0.1, "duration {dur}");
    decodes_clean(p);
}

fn track(prefix: &str, n: usize) -> fmp4::TrackInput {
    let f = fixture();
    fmp4::TrackInput { init: f.join(format!("init-{prefix}.m4s")), segments: (1..=n).map(|i| f.join(format!("chunk-{prefix}-{i:03}.m4s"))).collect() }
}

#[test]
fn builtin_join_of_real_fragments() {
    let d = tempfile::tempdir().unwrap();
    let out = d.path().join("joined.mp4");
    let s = fmp4::join(&[track("0", 3), track("1", 4)], &out).unwrap();
    assert_eq!((s.tracks, s.fragments), (2, 7));
    // The audio fragments are interleaved with the video ones by time.
    let data = std::fs::read(&out).unwrap();
    let ids: Vec<u32> = data.windows(4).enumerate().filter(|(_, w)| *w == b"tfhd").map(|(i, _)| u32::from_be_bytes(data[i + 8..i + 12].try_into().unwrap())).collect();
    assert_eq!(ids, [1, 2, 1, 2, 1, 2, 2]);
    let seqs: Vec<u32> = data.windows(4).enumerate().filter(|(_, w)| *w == b"mfhd").map(|(i, _)| u32::from_be_bytes(data[i + 8..i + 12].try_into().unwrap())).collect();
    assert_eq!(seqs, (1..=7).collect::<Vec<_>>());
    check_av(&out);
    // One track alone is a valid file too.
    let v = d.path().join("v.mp4");
    fmp4::join(&[track("0", 3)], &v).unwrap();
    if let Some(st) = probe(&v) {
        assert_eq!(st.len(), 1);
    }
    // Not fMP4 at all: refused, nothing half-written is trusted.
    let junk = d.path().join("junk.m4s");
    std::fs::write(&junk, vec![7u8; 4000]).unwrap();
    assert!(fmp4::join(&[fmp4::TrackInput { init: junk.clone(), segments: vec![junk] }], &d.path().join("x.mp4")).is_err());
    assert!(!fmp4::is_encrypted(&std::fs::read(fixture().join("init-0.m4s")).unwrap()));
}

#[tokio::test]
async fn real_stream_joined_without_ffmpeg() {
    let s = Server::start().await;
    s.serve_dir(fixture());
    let d = tempfile::tempdir().unwrap();
    let mut r = req(s.url("/files/manifest.mpd"), d.path());
    r.file_name = Some("Test pattern".into());
    let p = done(go(r, CancellationToken::new()).await.0);
    assert_eq!(p.file_name().unwrap(), "Test pattern.mp4");
    assert_eq!(std::fs::read_dir(d.path()).unwrap().count(), 1, "one file");
    check_av(&p);
}

#[tokio::test]
async fn real_stream_joined_with_ffmpeg() {
    let Some(ff) = ffmpeg() else {
        eprintln!("ffmpeg not found; skipping");
        return;
    };
    let s = Server::start().await;
    s.serve_dir(fixture());
    let d = tempfile::tempdir().unwrap();
    let p = done(go_with(req(s.url("/files/manifest.mpd"), d.path()), opts(Some(ff)), CancellationToken::new()).await.0);
    assert_eq!(p.extension().unwrap(), "mp4");
    check_av(&p);
    no_parts(d.path());
}
