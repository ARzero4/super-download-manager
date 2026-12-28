use sdm_engine::{ClientConfig, Error, Phase, Progress, build_client};
use sdm_media::MediaOutcome;
use sdm_media::hls::{HlsOptions, HlsRequest, run};
use sdm_testserver::{HLS_SEGMENTS, Server, hls_expected, hls_segment};
use std::path::{Path, PathBuf};
use std::time::Duration;
use tokio::sync::watch;
use tokio_util::sync::CancellationToken;

fn req(url: String, dir: &Path) -> HlsRequest {
    HlsRequest { url, headers: vec![], dest_dir: dir.to_path_buf(), file_name: None, existing_path: None, max_height: None }
}

fn opts() -> HlsOptions {
    // ffmpeg deliberately off so outputs are byte-comparable.
    HlsOptions { concurrency: 4, limiters: vec![], ffmpeg: None }
}

async fn go(r: HlsRequest, cancel: CancellationToken) -> (sdm_engine::Result<MediaOutcome>, watch::Receiver<Progress>) {
    let (tx, rx) = watch::channel(Progress::new(""));
    let client = build_client(&ClientConfig::default()).unwrap();
    let out = tokio::time::timeout(Duration::from_secs(60), run(client, r, opts(), tx, cancel)).await.expect("timeout");
    (out, rx)
}

fn done(r: sdm_engine::Result<MediaOutcome>) -> PathBuf {
    match r.expect("hls failed") {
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

#[tokio::test]
async fn master_picks_best_variant_ts() {
    let s = Server::start().await;
    let d = tempfile::tempdir().unwrap();
    let (r, rx) = go(req(s.url("/hls/plain/master.m3u8"), d.path()), CancellationToken::new()).await;
    let p = done(r);
    assert_eq!(p.extension().unwrap(), "ts");
    assert_eq!(std::fs::read(&p).unwrap(), hls_expected("hi", false));
    assert_eq!(rx.borrow().phase, Phase::Completed);
    no_parts(d.path());
}

#[tokio::test]
async fn aes128_decrypted() {
    let s = Server::start().await;
    let d = tempfile::tempdir().unwrap();
    let mut r = req(s.url("/hls/aes/master.m3u8"), d.path());
    r.file_name = Some("Lecture 1.mp4".into());
    let p = done(go(r, CancellationToken::new()).await.0);
    assert_eq!(p.file_name().unwrap(), "Lecture 1.ts");
    assert_eq!(std::fs::read(&p).unwrap(), hls_expected("hi", false));
}

#[tokio::test]
async fn fmp4_with_init_segment() {
    let s = Server::start().await;
    let d = tempfile::tempdir().unwrap();
    let p = done(go(req(s.url("/hls/fmp4-aes/hi/media.m3u8"), d.path()), CancellationToken::new()).await.0);
    assert_eq!(p.extension().unwrap(), "mp4");
    assert_eq!(std::fs::read(&p).unwrap(), hls_expected("hi", true));
}

#[tokio::test]
async fn drm_is_refused() {
    let s = Server::start().await;
    let d = tempfile::tempdir().unwrap();
    let (r, rx) = go(req(s.url("/hls/drm/master.m3u8"), d.path()), CancellationToken::new()).await;
    assert!(matches!(r, Err(Error::Drm(_))), "{r:?}");
    assert!(rx.borrow().error.as_deref().unwrap().contains("DRM"));
}

#[tokio::test]
async fn separate_audio_kept_without_ffmpeg() {
    let s = Server::start().await;
    let d = tempfile::tempdir().unwrap();
    let p = done(go(req(s.url("/hls/audio/master.m3u8"), d.path()), CancellationToken::new()).await.0);
    assert_eq!(std::fs::read(&p).unwrap(), hls_expected("hi", false));
    let stem = p.file_stem().unwrap().to_string_lossy().into_owned();
    let audio = d.path().join(format!("{stem} (audio).ts"));
    assert_eq!(std::fs::read(audio).unwrap(), hls_expected("aud", false));
}

#[tokio::test]
async fn pause_and_resume() {
    let s = Server::start().await;
    let d = tempfile::tempdir().unwrap();
    let cancel = CancellationToken::new();
    let c2 = cancel.clone();
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(250)).await;
        c2.cancel();
    });
    let mut r = req(s.url("/hls/slow/master.m3u8"), d.path());
    let (out, rx) = go(r.clone(), cancel).await;
    assert!(matches!(out, Ok(MediaOutcome::Paused)), "{out:?}");
    let path = rx.borrow().file_path.clone().unwrap();
    let parts = PathBuf::from(format!("{}.sdmparts", path.display()));
    let have = std::fs::read_dir(parts.join("v")).unwrap().count() as u64;
    assert!(have > 0 && have < HLS_SEGMENTS, "had {have} segments");
    r.existing_path = Some(path.clone());
    let p = done(go(r, CancellationToken::new()).await.0);
    assert_eq!(p, path);
    assert_eq!(std::fs::read(&p).unwrap(), hls_expected("hi", false));
}

#[tokio::test]
async fn live_recording_until_stopped() {
    let s = Server::start().await;
    let d = tempfile::tempdir().unwrap();
    let cancel = CancellationToken::new();
    let c2 = cancel.clone();
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(3500)).await;
        c2.cancel();
    });
    let p = done(go(req(s.url("/hls/live/media.m3u8"), d.path()), cancel).await.0);
    let data = std::fs::read(&p).unwrap();
    // Must be a run of consecutive segments starting at the first one seen.
    let mut first = None;
    for i in 0..10 {
        let seg = hls_segment("live", i);
        if data.starts_with(&seg) {
            first = Some(i);
            break;
        }
    }
    let first = first.expect("recording starts with a known segment");
    let mut expected = Vec::new();
    let mut i = first;
    while expected.len() < data.len() {
        expected.extend(hls_segment("live", i));
        i += 1;
    }
    assert_eq!(data, expected);
    assert!(i - first >= 3, "recorded only {} segments", i - first);
}

/// A tiny HTTP server for streams the shared test server doesn't offer: `route` maps a
/// path to `(status, body)`.
async fn mini_server(route: impl Fn(&str) -> (u16, Vec<u8>) + Send + Sync + 'static) -> String {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = l.local_addr().unwrap();
    let route = std::sync::Arc::new(route);
    tokio::spawn(async move {
        loop {
            let Ok((mut c, _)) = l.accept().await else { return };
            let route = route.clone();
            tokio::spawn(async move {
                let mut buf = Vec::new();
                let mut chunk = [0u8; 1024];
                while !buf.windows(4).any(|w| w == b"\r\n\r\n") {
                    match c.read(&mut chunk).await {
                        Ok(0) | Err(_) => return,
                        Ok(n) => buf.extend_from_slice(&chunk[..n]),
                    }
                }
                let head = String::from_utf8_lossy(&buf).into_owned();
                let path = head.split_whitespace().nth(1).unwrap_or("/").to_string();
                let (status, body) = route(&path);
                let mut resp = format!("HTTP/1.1 {status} X\r\nContent-Length: {}\r\nConnection: close\r\n\r\n", body.len()).into_bytes();
                resp.extend(body);
                let _ = c.write_all(&resp).await;
                let _ = c.shutdown().await;
            });
        }
    });
    format!("http://{addr}")
}

fn live_seg(track: &str, i: u64) -> Vec<u8> {
    format!("[{track}{i:03}]").repeat(50).into_bytes()
}

#[tokio::test]
async fn live_recording_keeps_audio_going_and_skips_expired_segments() {
    let started = std::time::Instant::now();
    let base = mini_server(move |path| {
        let window = |track: &str| {
            // Like a real live window: three segments, one new per second.
            let now = started.elapsed().as_secs();
            let first = now.saturating_sub(2);
            let mut t = format!("#EXTM3U\n#EXT-X-VERSION:3\n#EXT-X-TARGETDURATION:1\n#EXT-X-MEDIA-SEQUENCE:{first}\n");
            for i in first..=now {
                t += &format!("#EXTINF:1.0,\n{track}{i}.ts\n");
            }
            t.into_bytes()
        };
        match path {
            "/live/master.m3u8" => (
                200,
                b"#EXTM3U\n#EXT-X-MEDIA:TYPE=AUDIO,GROUP-ID=\"aud\",NAME=\"English\",DEFAULT=YES,URI=\"a.m3u8\"\n#EXT-X-STREAM-INF:BANDWIDTH=800000,AUDIO=\"aud\"\nv.m3u8\n".to_vec(),
            ),
            "/live/v.m3u8" => (200, window("v")),
            "/live/a.m3u8" => (200, window("a")),
            // Already gone from the CDN.
            "/live/v1.ts" => (404, Vec::new()),
            p => match p.strip_prefix("/live/").and_then(|f| f.strip_suffix(".ts")) {
                Some(f) if f.len() > 1 => match f[1..].parse::<u64>() {
                    Ok(i) => (200, live_seg(&f[..1], i)),
                    Err(_) => (404, Vec::new()),
                },
                _ => (404, Vec::new()),
            },
        }
    })
    .await;
    let d = tempfile::tempdir().unwrap();
    let cancel = CancellationToken::new();
    let c2 = cancel.clone();
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(4500)).await;
        c2.cancel();
    });
    let p = done(go(req(format!("{base}/live/master.m3u8"), d.path()), cancel).await.0);
    let video = std::fs::read(&p).unwrap();
    let stem = p.file_stem().unwrap().to_string_lossy().into_owned();
    let audio = std::fs::read(d.path().join(format!("{stem} (audio).ts"))).unwrap();
    let count = |data: &[u8], track: &str| (0..10).filter(|i| data.windows(50).any(|w| w == &live_seg(track, *i)[..50])).count();
    assert!(video.starts_with(&live_seg("v", 0)), "starts with the first segment");
    assert_eq!(count(&video, "v") as u64 * live_seg("v", 0).len() as u64, video.len() as u64);
    assert!(!video.windows(6).any(|w| w == b"[v001]"), "the expired segment is skipped");
    assert!(count(&video, "v") >= 3, "kept recording after the gap");
    // The audio playlist is followed too, not just its first window.
    assert!(count(&audio, "a") >= 3, "audio recorded {} segments", count(&audio, "a"));
    no_parts(d.path());
}

fn aes_encrypt(data: &[u8], key: &[u8; 16], iv: &[u8; 16]) -> Vec<u8> {
    use aes::cipher::{BlockEncryptMut, KeyIvInit, block_padding::Pkcs7};
    let mut buf = data.to_vec();
    buf.resize(data.len() + 16, 0);
    let n = cbc::Encryptor::<aes::Aes128>::new(key.into(), iv.into()).encrypt_padded_mut::<Pkcs7>(&mut buf, data.len()).unwrap().len();
    buf.truncate(n);
    buf
}

/// An fMP4 stream whose `EXT-X-MAP` changes after `EXT-X-DISCONTINUITY` (an ad break in
/// another encoding), then switches back; the ad segments are AES-128 encrypted, one of
/// them large and an exact multiple of the block size (a whole padding block).
#[tokio::test]
async fn init_section_switches_midway_and_encrypted_segments_stream() {
    use std::sync::atomic::{AtomicUsize, Ordering};
    const KEY: [u8; 16] = *b"fedcba9876543210";
    let iv = |i: u8| [i; 16];
    let seg = |name: &str, len: usize| -> Vec<u8> { name.bytes().cycle().take(len).collect() };
    let main_init = b"MAIN-INIT".repeat(20);
    let ad_init = b"AD-INIT".repeat(30);
    let fetches = std::sync::Arc::new(AtomicUsize::new(0));
    let f2 = fetches.clone();
    let (mi, ai) = (main_init.clone(), ad_init.clone());
    let playlist = "#EXTM3U\n#EXT-X-VERSION:7\n#EXT-X-TARGETDURATION:1\n\
        #EXT-X-MAP:URI=\"main-init.mp4\"\n#EXTINF:1.0,\nm0.m4s\n#EXTINF:1.0,\nm1.m4s\n\
        #EXT-X-DISCONTINUITY\n#EXT-X-MAP:URI=\"ad-init.mp4\"\n\
        #EXT-X-KEY:METHOD=AES-128,URI=\"key.bin\",IV=0x01010101010101010101010101010101\n#EXTINF:1.0,\nad0.m4s\n\
        #EXT-X-KEY:METHOD=AES-128,URI=\"key.bin\",IV=0x02020202020202020202020202020202\n#EXTINF:1.0,\nad1.m4s\n\
        #EXT-X-KEY:METHOD=NONE\n#EXT-X-DISCONTINUITY\n#EXT-X-MAP:URI=\"main-init.mp4\"\n#EXTINF:1.0,\nm2.m4s\n\
        #EXT-X-MAP:URI=\"main-init.mp4?sig=2\"\n#EXTINF:1.0,\nm3.m4s\n#EXT-X-ENDLIST\n";
    let base = mini_server(move |path| match path {
        "/s/media.m3u8" => (200, playlist.as_bytes().to_vec()),
        "/s/main-init.mp4" => {
            f2.fetch_add(1, Ordering::SeqCst);
            (200, mi.clone())
        }
        "/s/main-init.mp4?sig=2" => (200, mi.clone()),
        "/s/ad-init.mp4" => (200, ai.clone()),
        "/s/key.bin" => (200, KEY.to_vec()),
        "/s/ad0.m4s" => (200, aes_encrypt(&seg("ad0", 3 << 20), &KEY, &iv(1))),
        "/s/ad1.m4s" => (200, aes_encrypt(&seg("ad1", 1001), &KEY, &iv(2))),
        p => match p.strip_prefix("/s/").and_then(|f| f.strip_suffix(".m4s")) {
            Some(n) if n.starts_with('m') => (200, seg(n, 5000)),
            _ => (404, Vec::new()),
        },
    })
    .await;
    let d = tempfile::tempdir().unwrap();
    let p = done(go(req(format!("{base}/s/media.m3u8"), d.path()), CancellationToken::new()).await.0);
    assert_eq!(p.extension().unwrap(), "mp4");
    // Without ffmpeg: each run of fragments follows its own init section.
    let mut expected = main_init.clone();
    expected.extend(seg("m0", 5000));
    expected.extend(seg("m1", 5000));
    expected.extend(&ad_init);
    expected.extend(seg("ad0", 3 << 20));
    expected.extend(seg("ad1", 1001));
    expected.extend(&main_init);
    expected.extend(seg("m2", 5000));
    // Same bytes under a re-signed URI: no new run.
    expected.extend(seg("m3", 5000));
    let got = std::fs::read(&p).unwrap();
    assert_eq!(got.len(), expected.len());
    assert!(got == expected, "output differs from the expected runs");
    assert_eq!(fetches.load(Ordering::SeqCst), 1, "each distinct init section is fetched once");
    no_parts(d.path());
}

#[tokio::test]
async fn a_server_ignoring_the_byte_range_is_an_error() {
    let s = Server::start().await;
    let d = tempfile::tempdir().unwrap();
    let files = d.path().join("www");
    std::fs::create_dir_all(&files).unwrap();
    let data: Vec<u8> = (0..1000u32).map(|i| (i * 7) as u8).collect();
    std::fs::write(files.join("all.ts"), &data).unwrap();
    let list = |uri: &str| format!("#EXTM3U\n#EXT-X-TARGETDURATION:1\n#EXTINF:1.0,\n#EXT-X-BYTERANGE:100@50\n{uri}\n#EXT-X-ENDLIST\n");
    // A server that honours Range: exactly those bytes.
    std::fs::write(files.join("ok.m3u8"), list("all.ts")).unwrap();
    // The test server's HLS segments ignore Range and send the whole segment (200).
    std::fs::write(files.join("bad.m3u8"), list(&s.url("/hls/plain/hi/seg0.ts"))).unwrap();
    s.serve_dir(&files);
    let out = d.path().join("out");
    let p = done(go(req(s.url("/files/ok.m3u8"), &out), CancellationToken::new()).await.0);
    assert_eq!(std::fs::read(&p).unwrap(), &data[50..150]);
    let (r, _) = go(req(s.url("/files/bad.m3u8"), &out), CancellationToken::new()).await;
    assert!(matches!(&r, Err(Error::Tool(m)) if m.contains("ignored the byte range")), "{r:?}");
}
