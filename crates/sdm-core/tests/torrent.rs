//! Torrents end to end through the real sidecar (`sdm-torrent.exe`, built by
//! `cargo build -p sdm-torrent-sidecar`). The torrent's only source is an HTTP web seed
//! on the test server, so this runs offline. Skipped when the sidecar isn't built.

use sdm_core::{Manager, Store};
use sdm_proto::{AddRequest, Settings, Status};
use sdm_testserver::{Server, expected};
use sha1::Digest as _;
use std::path::PathBuf;
use std::time::Duration;

fn sidecar() -> Option<PathBuf> {
    let p = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../target/debug/sdm-torrent.exe");
    p.is_file().then_some(p)
}

fn bstr(s: &[u8]) -> Vec<u8> {
    let mut v = format!("{}:", s.len()).into_bytes();
    v.extend_from_slice(s);
    v
}

/// The v1 info-hash of `torrent_file(name, data, _)`, as hex.
fn info_hash(name: &str, data: &[u8]) -> String {
    let t = torrent_file(name, data, "");
    let info = &t[b"d4:info".len()..t.len() - b"8:url-list0:e".len()];
    sha1::Sha1::digest(info).iter().map(|b| format!("{b:02x}")).collect()
}

/// A single-file .torrent for `data` named `name`, with `web_seed` as its BEP 19 mirror.
fn torrent_file(name: &str, data: &[u8], web_seed: &str) -> Vec<u8> {
    let piece = 16 * 1024;
    let mut pieces = Vec::new();
    for c in data.chunks(piece) {
        pieces.extend_from_slice(&sha1::Sha1::digest(c));
    }
    let mut info = b"d".to_vec();
    info.extend(bstr(b"length"));
    info.extend(format!("i{}e", data.len()).into_bytes());
    info.extend(bstr(b"name"));
    info.extend(bstr(name.as_bytes()));
    info.extend(bstr(b"piece length"));
    info.extend(format!("i{piece}e").into_bytes());
    info.extend(bstr(b"pieces"));
    info.extend(bstr(&pieces));
    info.push(b'e');
    let mut t = b"d".to_vec();
    t.extend(bstr(b"info"));
    t.extend(info);
    t.extend(bstr(b"url-list"));
    t.extend(bstr(web_seed.as_bytes()));
    t.push(b'e');
    t
}

#[tokio::test(flavor = "multi_thread")]
async fn a_torrent_link_downloads_like_any_other() {
    let Some(exe) = sidecar() else {
        eprintln!("skipped: build sdm-torrent-sidecar first");
        return;
    };
    // SAFETY: set before any thread reads it (the manager reads it when a torrent starts).
    unsafe { std::env::set_var("SDM_TORRENT_LOCAL_ONLY", "1") };
    let s = Server::start().await;
    let dir = tempfile::tempdir().unwrap();
    let size = 600_000u64;
    let data = expected(s.seed(), size);
    let files = dir.path().join("served");
    std::fs::create_dir_all(&files).unwrap();
    std::fs::write(files.join("pack.torrent"), torrent_file("pack.bin", &data, &s.url(&format!("/f/{size}")))).unwrap();
    s.serve_dir(&files);

    let dl = dir.path().join("dl");
    let m = Manager::new(Store::open(&dir.path().join("db.sqlite")).unwrap()).unwrap();
    m.set_settings(Settings { download_dir: dl.to_string_lossy().into_owned(), use_category_folders: false, ..Settings::default() }).unwrap();
    m.set_torrent_sidecar(exe, dir.path().join("torrents"));
    m.start();
    let d = m.add(AddRequest { url: s.url("/files/pack.torrent"), start: true, ..Default::default() }).unwrap();
    assert_eq!(d.kind, "torrent");
    let t = std::time::Instant::now();
    loop {
        let d = m.get(d.id).unwrap();
        match d.status {
            Status::Completed => break,
            Status::Failed => {
                if d.error.as_deref().is_some_and(|e| e.contains("unavailable") || e.contains("couldn't start")) {
                    eprintln!("skipped: the sidecar was built without libtorrent ({:?})", d.error);
                    return;
                }
                panic!("failed: {:?}", d.error);
            }
            _ => {}
        }
        assert!(t.elapsed() < Duration::from_secs(60), "timeout: {d:?}");
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
    let d = m.get(d.id).unwrap();
    assert_eq!(d.file_name.as_deref(), Some("pack.bin"));
    assert_eq!(std::fs::read(dl.join("pack.bin")).unwrap(), data, "byte-exact");
    assert!(m.details(d.id).unwrap().state_path.unwrap_or_default().starts_with("torrent:"), "the engine's id is kept");
    let details = m.torrent_details(d.id).await.unwrap();
    assert_eq!(details.status.files.len(), 1, "{:?}", details.status.files);
    assert_eq!(details.status.files[0].path, "pack.bin");
    assert_eq!(details.status.files[0].done, size);
    m.set_torrent_files(d.id, vec![true]).await.unwrap();
    assert!(m.set_torrent_files(d.id, vec![false]).await.is_err(), "at least one file");
    m.remove(d.id, false).unwrap();
    m.shutdown().await;
}

/// The same torrent added again, as a magnet with other trackers or as its .torrent file:
/// no second download; the new trackers join the one in the list (like qBittorrent).
#[tokio::test(flavor = "multi_thread")]
async fn the_same_torrent_added_again_merges_its_trackers() {
    let Some(exe) = sidecar() else {
        eprintln!("skipped: build sdm-torrent-sidecar first");
        return;
    };
    // SAFETY: set before any thread reads it.
    unsafe { std::env::set_var("SDM_TORRENT_LOCAL_ONLY", "1") };
    let s = Server::start().await;
    let dir = tempfile::tempdir().unwrap();
    let size = 200_000u64;
    let data = expected(s.seed(), size);
    let files = dir.path().join("served");
    std::fs::create_dir_all(&files).unwrap();
    let bytes = torrent_file("again.bin", &data, &s.url(&format!("/f/{size}")));
    std::fs::write(files.join("again.torrent"), &bytes).unwrap();
    std::fs::write(files.join("copy.torrent"), &bytes).unwrap();
    s.serve_dir(&files);

    let m = Manager::new(Store::open(&dir.path().join("db.sqlite")).unwrap()).unwrap();
    let dl = dir.path().join("dl");
    m.set_settings(Settings { download_dir: dl.to_string_lossy().into_owned(), use_category_folders: false, ..Settings::default() }).unwrap();
    m.set_torrent_sidecar(exe, dir.path().join("torrents"));
    m.start();
    let first = m.add(AddRequest { url: s.url("/files/again.torrent"), start: true, ..Default::default() }).unwrap();
    let t = std::time::Instant::now();
    while m.details(first.id).unwrap().state_path.is_none() {
        assert!(t.elapsed() < Duration::from_secs(30), "never started: {:?}", m.get(first.id).unwrap());
        tokio::time::sleep(Duration::from_millis(100)).await;
    }

    // A magnet for it (another name, a new tracker): the same download back.
    let hash = info_hash("again.bin", &data);
    let tracker = "udp://127.0.0.1:9/announce";
    let magnet = format!("magnet:?xt=urn:btih:{hash}&dn=Other+name&tr={}", tracker.replace(':', "%3A").replace('/', "%2F"));
    let rows = m.list().len();
    let again = m.add(AddRequest { url: magnet.clone(), start: true, source: Some("ui".into()), ..Default::default() }).unwrap();
    assert_eq!(again.id, first.id, "no second row");
    assert_eq!(m.list().len(), rows);
    let t = std::time::Instant::now();
    loop {
        let d = m.torrent_details(first.id).await.unwrap();
        if d.status.trackers.iter().any(|tr| tr.url == tracker) {
            break;
        }
        assert!(t.elapsed() < Duration::from_secs(10), "tracker not merged: {:?}", d.status.trackers);
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    // Upper-case hex finds it too.
    let upper = m.add(AddRequest { url: format!("magnet:?xt=urn:btih:{}", hash.to_uppercase()), start: true, ..Default::default() }).unwrap();
    assert_eq!(upper.id, first.id);

    // The .torrent file again from another link: the engine says which torrent it is.
    let copy = m.add(AddRequest { url: s.url("/files/copy.torrent"), start: true, ..Default::default() }).unwrap();
    assert_ne!(copy.id, first.id, "a .torrent's hash is only known once it is read");
    let t = std::time::Instant::now();
    let err = loop {
        let d = m.get(copy.id).unwrap();
        if d.status == Status::Failed {
            break d.error.unwrap_or_default();
        }
        assert!(t.elapsed() < Duration::from_secs(30), "timeout: {d:?}");
        tokio::time::sleep(Duration::from_millis(100)).await;
    };
    assert!(err.contains("“again.bin” is already in your list"), "{err}");
    m.shutdown().await;
}

/// A `.torrent` file on disk (opened with SDM, or dropped in a watched folder) is added as a
/// `file:///` link and downloads like one fetched from the web.
#[tokio::test(flavor = "multi_thread")]
async fn a_local_torrent_file_downloads() {
    let Some(exe) = sidecar() else {
        eprintln!("skipped: build sdm-torrent-sidecar first");
        return;
    };
    // SAFETY: set before any thread reads it.
    unsafe { std::env::set_var("SDM_TORRENT_LOCAL_ONLY", "1") };
    let s = Server::start().await;
    let dir = tempfile::tempdir().unwrap();
    let size = 300_000u64;
    let data = expected(s.seed(), size);
    let file = dir.path().join("my torrents").join("local pack.torrent");
    std::fs::create_dir_all(file.parent().unwrap()).unwrap();
    std::fs::write(&file, torrent_file("local.bin", &data, &s.url(&format!("/f/{size}")))).unwrap();
    let url = url::Url::from_file_path(&file).unwrap().to_string();

    let dl = dir.path().join("dl");
    let m = Manager::new(Store::open(&dir.path().join("db.sqlite")).unwrap()).unwrap();
    m.set_settings(Settings { download_dir: dl.to_string_lossy().into_owned(), use_category_folders: false, ..Settings::default() }).unwrap();
    m.set_torrent_sidecar(exe, dir.path().join("torrents"));
    m.start();
    let d = m.add(AddRequest { url, start: true, ..Default::default() }).unwrap();
    assert_eq!(d.kind, "torrent");
    let t = std::time::Instant::now();
    loop {
        let d = m.get(d.id).unwrap();
        match d.status {
            Status::Completed => break,
            Status::Failed => panic!("failed: {:?}", d.error),
            _ => {}
        }
        assert!(t.elapsed() < Duration::from_secs(60), "timeout: {d:?}");
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
    assert_eq!(std::fs::read(dl.join("local.bin")).unwrap(), data);
    // A file that isn't there can't be added.
    assert!(m.add(AddRequest { url: "file:///C:/no/such/x.torrent".into(), ..Default::default() }).is_err());
}

/// A watched folder: a dropped `.torrent` starts, a list of links opens in the Link
/// Grabber, a broken file goes to `failed`; used files move to `added`.
#[tokio::test(flavor = "multi_thread")]
async fn watched_folder_takes_dropped_files() {
    let Some(exe) = sidecar() else {
        eprintln!("skipped: build sdm-torrent-sidecar first");
        return;
    };
    // SAFETY: set before any thread reads it.
    unsafe { std::env::set_var("SDM_TORRENT_LOCAL_ONLY", "1") };
    let s = Server::start().await;
    let dir = tempfile::tempdir().unwrap();
    let watch = dir.path().join("drop here");
    std::fs::create_dir_all(&watch).unwrap();
    let size = 200_000u64;
    let data = expected(s.seed(), size);
    std::fs::write(watch.join("pack.torrent"), torrent_file("watched.bin", &data, &s.url(&format!("/f/{size}")))).unwrap();
    std::fs::write(watch.join("links.txt"), format!("{}\n{}\n", s.url("/f/1000"), s.url("/f/2000"))).unwrap();
    std::fs::write(watch.join("broken.torrent"), b"not a torrent").unwrap();
    std::fs::write(watch.join("notes.md"), b"ignored").unwrap();

    let dl = dir.path().join("dl");
    let m = Manager::new(Store::open(&dir.path().join("db.sqlite")).unwrap()).unwrap();
    m.set_settings(Settings { download_dir: dl.to_string_lossy().into_owned(), use_category_folders: false, ..Settings::default() }).unwrap();
    m.set_torrent_sidecar(exe, dir.path().join("torrents"));
    m.start();
    let mut events = m.subscribe();
    // Files younger than 2 s may still be being copied: left for the next look.
    assert_eq!(m.scan_watch_folder(&watch), 0);
    tokio::time::sleep(Duration::from_millis(2200)).await;
    // The broken .torrent is still "added" (it's read when it starts), so 3 are used.
    assert_eq!(m.scan_watch_folder(&watch), 3);
    assert!(watch.join("added").join("pack.torrent").is_file());
    assert!(watch.join("added").join("links.txt").is_file());
    assert!(watch.join("notes.md").is_file(), "other files stay");
    assert_eq!(m.scan_watch_folder(&watch), 0, "nothing twice");

    let list = m.list();
    let t = list.iter().find(|d| d.kind == "torrent" && d.url.ends_with("pack.torrent")).expect("the torrent was added");
    let t0 = std::time::Instant::now();
    while m.get(t.id).unwrap().status != Status::Completed {
        assert!(t0.elapsed() < Duration::from_secs(60), "{:?}", m.get(t.id).unwrap());
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
    assert_eq!(std::fs::read(dl.join("watched.bin")).unwrap(), data);
    // The list opened in the Link Grabber with its two links.
    let mut grabbed = None;
    while let Ok(e) = events.try_recv() {
        if let sdm_proto::Event::Grab { grab } = e {
            grabbed = Some(grab);
        }
    }
    assert_eq!(grabbed.map(|g| g.links.len()), Some(2));
    m.shutdown().await;
}

/// "Watch while downloading" for a torrent: it switches to in-order download, plays its
/// video file, and the preview source reports the checked bytes on disk, the start first.
#[tokio::test(flavor = "multi_thread")]
async fn a_torrent_can_be_watched_while_it_downloads() {
    let Some(exe) = sidecar() else {
        eprintln!("skipped: build sdm-torrent-sidecar first");
        return;
    };
    // SAFETY: set before any thread reads it.
    unsafe { std::env::set_var("SDM_TORRENT_LOCAL_ONLY", "1") };
    let s = Server::start().await;
    let dir = tempfile::tempdir().unwrap();
    let size = 2_000_000u64;
    let data = expected(s.seed(), size);
    let files = dir.path().join("served");
    std::fs::create_dir_all(&files).unwrap();
    std::fs::write(files.join("clip.torrent"), torrent_file("clip.mp4", &data, &s.url(&format!("/f/{size}")))).unwrap();
    s.serve_dir(&files);

    let dl = dir.path().join("dl");
    let m = Manager::new(Store::open(&dir.path().join("db.sqlite")).unwrap()).unwrap();
    // Slow (SDM's limit, which the torrent engine follows), so there is time to look.
    m.set_settings(Settings { download_dir: dl.to_string_lossy().into_owned(), use_category_folders: false, global_speed_limit: 400 * 1024, ..Settings::default() }).unwrap();
    m.set_torrent_sidecar(exe, dir.path().join("torrents"));
    m.start();
    let d = m.add(AddRequest { url: s.url("/files/clip.torrent"), start: true, ..Default::default() }).unwrap();
    // Wait for the engine to know the torrent, then watch it.
    let t = std::time::Instant::now();
    let name = loop {
        match m.watch_torrent(d.id).await {
            Ok(n) => break n,
            Err(e) => {
                assert!(t.elapsed() < Duration::from_secs(20), "{e}");
                tokio::time::sleep(Duration::from_millis(200)).await;
            }
        }
    };
    assert_eq!(name, "clip.mp4");
    // Some of the start is readable before the end is.
    let mut saw_partial = false;
    loop {
        let src = m.preview_source_any(d.id).await.unwrap();
        assert_eq!((src.name.as_str(), src.total), ("clip.mp4", Some(size)));
        if src.complete {
            break;
        }
        if src.readable.first().is_some_and(|&(a, b)| a == 0 && b > 0 && b < size) {
            saw_partial = true;
        }
        assert!(t.elapsed() < Duration::from_secs(60), "{src:?}
{:?}
{:?}", m.get(d.id).unwrap(), m.torrent_details(d.id).await.map(|x| (x.status.state, x.status.progress, x.status.total_wanted_done, x.status.web_seeds, x.status.error)));
        tokio::time::sleep(Duration::from_millis(150)).await;
    }
    assert!(saw_partial, "the beginning came first");
    let src = m.preview_source_any(d.id).await.unwrap();
    assert_eq!(std::fs::read(&src.path).unwrap(), data);
    m.shutdown().await;
}

/// Wait for a torrent row to complete; `None` when the sidecar has no libtorrent.
async fn completes(m: &Manager, id: i64) -> Option<()> {
    let t = std::time::Instant::now();
    loop {
        let d = m.get(id).unwrap();
        match d.status {
            Status::Completed => return Some(()),
            Status::Failed => {
                if d.error.as_deref().is_some_and(|e| e.contains("unavailable") || e.contains("couldn't start")) {
                    eprintln!("skipped: the sidecar was built without libtorrent ({:?})", d.error);
                    return None;
                }
                panic!("failed: {:?}", d.error);
            }
            _ => {}
        }
        assert!(t.elapsed() < Duration::from_secs(60), "timeout: {d:?}");
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
}

/// A torrent row removed while the engine isn't running (SDM just started, no torrent has
/// run yet) leaves the engine when it next starts, instead of seeding on with no row; with
/// "delete files" its content goes too.
#[tokio::test(flavor = "multi_thread")]
async fn a_torrent_removed_before_the_engine_starts_leaves_it() {
    let Some(exe) = sidecar() else {
        eprintln!("skipped: build sdm-torrent-sidecar first");
        return;
    };
    // SAFETY: set before any thread reads it (the manager reads it when a torrent starts).
    unsafe { std::env::set_var("SDM_TORRENT_LOCAL_ONLY", "1") };
    let s = Server::start().await;
    let dir = tempfile::tempdir().unwrap();
    let size = 300_000u64;
    let data = expected(s.seed(), size);
    let files = dir.path().join("served");
    std::fs::create_dir_all(&files).unwrap();
    std::fs::write(files.join("gone.torrent"), torrent_file("gone.bin", &data, &s.url(&format!("/f/{size}")))).unwrap();
    s.serve_dir(&files);
    let dl = dir.path().join("dl");
    let db = dir.path().join("db.sqlite");
    let start = || {
        let m = Manager::new(Store::open(&db).unwrap()).unwrap();
        m.set_settings(Settings { download_dir: dl.to_string_lossy().into_owned(), use_category_folders: false, ..Settings::default() }).unwrap();
        m.set_torrent_sidecar(exe.clone(), dir.path().join("torrents"));
        m.start();
        m
    };
    let url = s.url("/files/gone.torrent");

    let m = start();
    let d = m.add(AddRequest { url: url.clone(), start: true, ..Default::default() }).unwrap();
    if completes(&m, d.id).await.is_none() {
        return;
    }
    m.shutdown().await;

    // SDM again: the engine (which restores the torrent) starts with the first torrent.
    let m = start();
    m.remove(d.id, false).unwrap();
    let pending = || Store::open(&db).unwrap().load_value::<Vec<(String, bool)>>("torrent_removals").unwrap_or_default();
    assert_eq!(pending().len(), 1, "noted for the engine");
    assert!(dl.join("gone.bin").is_file(), "its file stays");
    // Added again, it starts the engine, which no longer has it: no "already in your list".
    let again = m.add(AddRequest { url: url.clone(), start: true, ..Default::default() }).unwrap();
    completes(&m, again.id).await.unwrap();
    assert!(pending().is_empty());
    m.shutdown().await;

    // Removed with its files while the engine isn't running: the content goes at once.
    let m = start();
    m.remove(again.id, true).unwrap();
    assert!(!dl.join("gone.bin").exists());
    assert_eq!(pending().first().map(|p| p.1), Some(true));
    m.shutdown().await;
}

/// An HTTP server for `data` (Range, keep-alive) that sends about 400 KB/s per connection.
/// Returns the file's link.
async fn slow_web_seed(data: Vec<u8>) -> String {
    slow_web_seed_counted(data).await.0
}

/// [`slow_web_seed`], with the number of bytes it has sent.
async fn slow_web_seed_counted(data: Vec<u8>) -> (String, std::sync::Arc<std::sync::atomic::AtomicU64>) {
    let sent = std::sync::Arc::new(std::sync::atomic::AtomicU64::new(0));
    let counter = sent.clone();
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}/crash.bin", l.local_addr().unwrap());
    let data = std::sync::Arc::new(data);
    tokio::spawn(async move {
        loop {
            let Ok((mut sock, _)) = l.accept().await else { return };
            let data = data.clone();
            let counter = counter.clone();
            tokio::spawn(async move {
                let mut buf = Vec::new();
                let mut chunk = [0u8; 4096];
                loop {
                    let end = loop {
                        if let Some(i) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                            break i + 4;
                        }
                        match sock.read(&mut chunk).await {
                            Ok(0) | Err(_) => return,
                            Ok(n) => buf.extend_from_slice(&chunk[..n]),
                        }
                    };
                    let head = String::from_utf8_lossy(&buf[..end]).to_string();
                    buf.drain(..end);
                    let total = data.len();
                    let range = head.lines().find_map(|l| {
                        let (k, v) = l.split_once(':')?;
                        let (a, b) = k.trim().eq_ignore_ascii_case("range").then_some(v)?.trim().strip_prefix("bytes=")?.split_once('-')?;
                        let a: usize = a.parse().ok()?;
                        let b: usize = if b.is_empty() { total - 1 } else { b.parse::<usize>().ok()?.min(total - 1) };
                        Some((a, b))
                    });
                    let (from, to) = range.unwrap_or((0, total - 1));
                    let mut resp = match range {
                        Some(_) => format!("HTTP/1.1 206 Partial Content\r\nContent-Range: bytes {from}-{to}/{total}\r\n"),
                        None => "HTTP/1.1 200 OK\r\n".to_string(),
                    };
                    resp.push_str(&format!("Content-Length: {}\r\nAccept-Ranges: bytes\r\nContent-Type: application/octet-stream\r\n\r\n", to - from + 1));
                    if sock.write_all(resp.as_bytes()).await.is_err() {
                        return;
                    }
                    for piece in data[from..=to].chunks(16 * 1024) {
                        if sock.write_all(piece).await.is_err() {
                            return;
                        }
                        counter.fetch_add(piece.len() as u64, std::sync::atomic::Ordering::Relaxed);
                        tokio::time::sleep(Duration::from_millis(40)).await;
                    }
                }
            });
        }
    });
    (url, sent)
}

/// The torrent engine crashes (here: killed) mid-download: SDM starts a new one and the
/// row carries on to the end, byte-exact.
#[tokio::test(flavor = "multi_thread")]
async fn a_torrent_continues_after_the_engine_crashes() {
    let Some(exe) = sidecar() else {
        eprintln!("skipped: build sdm-torrent-sidecar first");
        return;
    };
    // SAFETY: set before any thread reads it (the manager reads it when a torrent starts).
    unsafe { std::env::set_var("SDM_TORRENT_LOCAL_ONLY", "1") };
    let s = Server::start().await;
    let dir = tempfile::tempdir().unwrap();
    let size = 4_000_000u64;
    let data = expected(s.seed(), size);
    let files = dir.path().join("served");
    std::fs::create_dir_all(&files).unwrap();
    // A slow web seed (about 400 KB/s per connection), so the engine can be killed midway.
    let seed = slow_web_seed(data.clone()).await;
    std::fs::write(files.join("crash.torrent"), torrent_file("crash.bin", &data, &seed)).unwrap();
    s.serve_dir(&files);
    let dl = dir.path().join("dl");
    let m = Manager::new(Store::open(&dir.path().join("db.sqlite")).unwrap()).unwrap();
    m.set_settings(Settings { download_dir: dl.to_string_lossy().into_owned(), use_category_folders: false, ..Settings::default() }).unwrap();
    m.set_torrent_sidecar(exe, dir.path().join("torrents"));
    m.start();
    let d = m.add(AddRequest { url: s.url("/files/crash.torrent"), start: true, ..Default::default() }).unwrap();
    let t = std::time::Instant::now();
    let pid = loop {
        let now = m.get(d.id).unwrap();
        if now.status == Status::Failed {
            eprintln!("skipped: the torrent didn't start ({:?})", now.error);
            return;
        }
        if now.status == Status::Downloading && now.downloaded > 0 && now.downloaded < size {
            break m.torrent_engine_pid().expect("the engine runs");
        }
        assert!(now.status != Status::Completed, "finished before it could be killed");
        assert!(t.elapsed() < Duration::from_secs(30), "never got going: {now:?}");
        tokio::time::sleep(Duration::from_millis(100)).await;
    };
    let killed = std::process::Command::new("taskkill").args(["/F", "/PID", &pid.to_string()]).output().unwrap();
    assert!(killed.status.success(), "{}", String::from_utf8_lossy(&killed.stderr));
    completes(&m, d.id).await.unwrap();
    let new_pid = m.torrent_engine_pid().expect("a new engine runs");
    assert_ne!(new_pid, pid);
    assert_eq!(std::fs::read(dl.join("crash.bin")).unwrap(), data, "byte-exact");
    let log = m.log(d.id).unwrap();
    assert!(log.iter().any(|e| e.message.contains("continuing with a new one")), "{log:?}");
    m.shutdown().await;
}

// ---------------------------------------------------------------- S-1: SDM fetches mirror pieces

/// A v1 .torrent: one file (`single`, `files` = [(name, data)]) or a folder `name` holding
/// `files` (paths `/`-separated), with `piece`-byte pieces and `web_seed` as its url-list.
fn torrent_v1(name: &str, files: &[(&str, &[u8])], single: bool, piece: usize, web_seed: &str) -> Vec<u8> {
    let all: Vec<u8> = files.iter().flat_map(|(_, d)| d.iter().copied()).collect();
    let mut pieces = Vec::new();
    for c in all.chunks(piece) {
        pieces.extend_from_slice(&sha1::Sha1::digest(c));
    }
    let mut info = b"d".to_vec();
    if single {
        info.extend(bstr(b"length"));
        info.extend(format!("i{}e", all.len()).into_bytes());
    } else {
        info.extend(bstr(b"files"));
        info.push(b'l');
        for (path, data) in files {
            info.push(b'd');
            info.extend(bstr(b"length"));
            info.extend(format!("i{}e", data.len()).into_bytes());
            info.extend(bstr(b"path"));
            info.push(b'l');
            for c in path.split('/') {
                info.extend(bstr(c.as_bytes()));
            }
            info.extend(b"ee");
        }
        info.push(b'e');
    }
    info.extend(bstr(b"name"));
    info.extend(bstr(name.as_bytes()));
    info.extend(bstr(b"piece length"));
    info.extend(format!("i{piece}e").into_bytes());
    info.extend(bstr(b"pieces"));
    info.extend(bstr(&pieces));
    info.push(b'e');
    let mut t = b"d".to_vec();
    t.extend(bstr(b"info"));
    t.extend(info);
    t.extend(bstr(b"url-list"));
    t.extend(bstr(web_seed.as_bytes()));
    t.push(b'e');
    t
}

/// A manager with the sidecar, downloading into `dir/dl`; `None` when the sidecar isn't built.
fn manager(dir: &std::path::Path, settings: Settings) -> Option<std::sync::Arc<Manager>> {
    let exe = sidecar()?;
    // SAFETY: set before any thread reads it (the manager reads it when a torrent starts).
    unsafe { std::env::set_var("SDM_TORRENT_LOCAL_ONLY", "1") };
    let m = Manager::new(Store::open(&dir.join("db.sqlite")).unwrap()).unwrap();
    m.set_settings(Settings { download_dir: dir.join("dl").to_string_lossy().into_owned(), use_category_folders: false, ..settings }).unwrap();
    m.set_torrent_sidecar(exe, dir.join("torrents"));
    m.start();
    Some(m)
}

fn logged(m: &Manager, id: i64, what: &str) -> bool {
    m.log(id).unwrap().iter().any(|e| e.message.contains(what))
}

/// (1) The torrent's only source is a mirror whose link has a query string (signed links
/// look like that): libtorrent won't use it on a local address, SDM's engine fetches every
/// piece, over several connections, byte-exact.
#[tokio::test(flavor = "multi_thread")]
async fn a_mirror_link_with_a_query_string_is_fetched_by_sdm() {
    let s = Server::start().await;
    let dir = tempfile::tempdir().unwrap();
    let Some(m) = manager(dir.path(), Settings::default()) else {
        eprintln!("skipped: build sdm-torrent-sidecar first");
        return;
    };
    let size = 2_000_000u64;
    let data = expected(s.seed(), size);
    let served = dir.path().join("served");
    std::fs::create_dir_all(&served).unwrap();
    let mirror = s.url(&format!("/f/{size}?sig=abc%2Bdef&expires=1"));
    std::fs::write(served.join("q.torrent"), torrent_v1("q.bin", &[("q.bin", &data[..])], true, 64 * 1024, &mirror)).unwrap();
    s.serve_dir(&served);
    let d = m.add(AddRequest { url: s.url("/files/q.torrent"), start: true, ..Default::default() }).unwrap();
    if completes(&m, d.id).await.is_none() {
        return;
    }
    assert_eq!(std::fs::read(dir.path().join("dl").join("q.bin")).unwrap(), data, "byte-exact");
    assert!(logged(&m, d.id, "Fetching pieces from 1 HTTP mirror"), "{:?}", m.log(d.id).unwrap());
    assert!(s.max_active() >= 2, "several connections to the mirror: {}", s.max_active());
    m.shutdown().await;
}

/// (2) A multi-file torrent whose mirror is a folder (BEP 19: folder + torrent name + file
/// path), with a query string after it: pieces that span files are put together from
/// several files, byte-exact.
#[tokio::test(flavor = "multi_thread")]
async fn a_multi_file_torrent_from_a_mirror_folder() {
    let s = Server::start().await;
    let dir = tempfile::tempdir().unwrap();
    let Some(m) = manager(dir.path(), Settings::default()) else {
        eprintln!("skipped: build sdm-torrent-sidecar first");
        return;
    };
    let sizes = [100_000usize, 333_333, 5, 70_000];
    let names = ["a.bin", "sub/my file.bin", "z.txt", "sub/deeper/#4.dat"];
    let all = expected(s.seed(), sizes.iter().sum::<usize>() as u64);
    let mut files: Vec<(&str, &[u8])> = Vec::new();
    let mut off = 0;
    let served = dir.path().join("served");
    for (n, sz) in names.iter().zip(sizes) {
        let part = &all[off..off + sz];
        let p = served.join("mirror").join("Pack").join(n);
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        std::fs::write(&p, part).unwrap();
        files.push((*n, part));
        off += sz;
    }
    std::fs::write(served.join("pack.torrent"), torrent_v1("Pack", &files, false, 32 * 1024, &s.url("/files/mirror/?k=v"))).unwrap();
    s.serve_dir(&served);
    let d = m.add(AddRequest { url: s.url("/files/pack.torrent"), start: true, ..Default::default() }).unwrap();
    if completes(&m, d.id).await.is_none() {
        return;
    }
    for (n, part) in &files {
        assert_eq!(&std::fs::read(dir.path().join("dl").join("Pack").join(n)).unwrap()[..], *part, "{n} byte-exact");
    }
    assert!(logged(&m, d.id, "Fetching pieces from 1 HTTP mirror"));
    m.shutdown().await;
}

/// (3) A mirror sends one corrupt piece: the hash check throws it away, the row says so,
/// that mirror isn't asked for it again, and a mirror added later supplies it: byte-exact.
#[tokio::test(flavor = "multi_thread")]
async fn a_bad_piece_from_a_mirror_is_rejected_and_fetched_elsewhere() {
    let s = Server::start().await;
    let dir = tempfile::tempdir().unwrap();
    let Some(m) = manager(dir.path(), Settings::default()) else {
        eprintln!("skipped: build sdm-torrent-sidecar first");
        return;
    };
    let size = 1_000_000u64;
    let piece = 64 * 1024;
    let data = expected(s.seed(), size);
    let mut bad = data.clone();
    bad[3 * piece + 777] ^= 0x5a;
    let served = dir.path().join("served");
    std::fs::create_dir_all(served.join("bad")).unwrap();
    std::fs::write(served.join("bad").join("x.bin"), &bad).unwrap();
    std::fs::write(served.join("x.torrent"), torrent_v1("x.bin", &[("x.bin", &data[..])], true, piece, &s.url("/files/bad/x.bin?v=1"))).unwrap();
    s.serve_dir(&served);
    let d = m.add(AddRequest { url: s.url("/files/x.torrent"), start: true, ..Default::default() }).unwrap();
    let t = std::time::Instant::now();
    while !logged(&m, d.id, "sent a bad piece (3)") {
        let now = m.get(d.id).unwrap();
        if now.status == Status::Failed {
            eprintln!("skipped: the torrent didn't start ({:?})", now.error);
            return;
        }
        assert!(t.elapsed() < Duration::from_secs(30), "no bad piece seen: {now:?} {:?}", m.log(d.id).unwrap());
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    // Everything else arrives; piece 3 can't come from that mirror.
    tokio::time::sleep(Duration::from_secs(2)).await;
    let now = m.get(d.id).unwrap();
    assert_ne!(now.status, Status::Completed, "{now:?}");
    let left = m.torrent_details(d.id).await.unwrap().status;
    assert_eq!(left.total_wanted - left.total_wanted_done, piece as u64, "only the bad piece is missing");
    // A good mirror, added by hand, fills it in.
    assert_eq!(m.add_torrent_sources(d.id, &[s.url(&format!("/f/{size}?sig=good"))]).await.unwrap(), (0, 1));
    completes(&m, d.id).await.unwrap();
    assert_eq!(std::fs::read(dir.path().join("dl").join("x.bin")).unwrap(), data, "byte-exact");
    m.shutdown().await;
}

/// Time for a torrent row to complete.
async fn timed(m: &Manager, url: String) -> Option<Duration> {
    let t = std::time::Instant::now();
    let d = m.add(AddRequest { url, start: true, ..Default::default() }).unwrap();
    completes(m, d.id).await?;
    Some(t.elapsed())
}

/// (4) A seed capped at 512 KiB/s alone, then with an HTTP mirror that caps each connection
/// at 1 MiB/s (`throttle`, a query string: only SDM's engine can use it here): the mirror
/// makes it several times faster.
#[tokio::test(flavor = "multi_thread")]
async fn a_capped_mirror_through_sdm_beats_the_seed_and_libtorrent_alone() {
    use sdm_torrent::{AddTorrent, SeedingRules, SessionSettings, TorrentBackend, TorrentSource, TorrentState};
    let Some(exe) = sidecar() else {
        eprintln!("skipped: build sdm-torrent-sidecar first");
        return;
    };
    let s = Server::start().await;
    let tmp = tempfile::tempdir().unwrap();
    let size = 6 * 1024 * 1024u64;
    let src = tmp.path().join("seed-data");
    std::fs::create_dir_all(&src).unwrap();
    std::fs::write(src.join("payload.bin"), expected(s.seed(), size)).unwrap();
    let seeding = SessionSettings {
        upload_limit: 512 * 1024,
        status_interval_ms: 200,
        seeding: SeedingRules { ratio_limit: None, time_limit_secs: None, stop_on_metered: false, disabled: false },
        ..SessionSettings::local_only()
    };
    let cfg = sdm_torrent::client::SidecarConfig::new(&exe, tmp.path().join("seed-state"));
    let Ok((seed, _)) = sdm_torrent::SidecarClient::spawn(&cfg, &seeding).await else {
        eprintln!("skipped: the sidecar was built without libtorrent");
        return;
    };
    let t = seed
        .create_torrent(sdm_torrent::CreateTorrent { path: src.join("payload.bin"), piece_size: 64 * 1024, v1_only: true, ..Default::default() })
        .await
        .unwrap();
    let added = seed.add(AddTorrent { source: TorrentSource::File(t.bytes.clone()), save_path: src.clone(), ..Default::default() }).await.unwrap();
    let t0 = std::time::Instant::now();
    loop {
        let st = seed.status(Some(added.id.clone()), false).await.unwrap().remove(0);
        if st.state == TorrentState::Seeding {
            break;
        }
        assert!(t0.elapsed() < Duration::from_secs(30), "{st:?}");
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    let port = loop {
        if let Some(p) = seed.session_status().await.unwrap().listen_port {
            break p;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    };
    let magnet = format!("magnet:?xt=urn:btih:{}&dn=payload.bin&x.pe=127.0.0.1:{port}", added.id);
    let enc = |u: &str| u.replace('%', "%25").replace(':', "%3A").replace('/', "%2F").replace('?', "%3F").replace('=', "%3D").replace('&', "%26");

    let run = |name: &'static str, settings: Settings, url: String| {
        let dir = tmp.path().join(name);
        async move {
            let m = manager(&dir, settings).unwrap();
            let took = timed(&m, url).await;
            let got = std::fs::read(dir.join("dl").join("payload.bin")).ok();
            m.shutdown().await;
            let took = took?;
            assert!(got.is_some_and(|g| g == expected(1, size)), "{name}: byte-exact");
            Some(took)
        }
    };
    let Some(alone) = run("alone", Settings::default(), magnet.clone()).await else { return };
    let mirror = s.url(&format!("/f/{size}?throttle={}", 1024 * 1024));
    let with_mirror = run("mirror", Settings::default(), format!("{magnet}&ws={}", enc(&mirror))).await.unwrap();
    eprintln!("seed (512 KiB/s) alone: {alone:?}; seed + mirror (1 MiB/s per connection) through SDM: {with_mirror:?}");
    assert!(with_mirror * 3 < alone, "seed alone {alone:?}, with the mirror {with_mirror:?}");
    seed.shutdown().await.unwrap();
}

/// (5) A mirror that caps each connection (~400 KB/s, no query string, so libtorrent uses
/// it too): libtorrent alone (Speed Boost off) gets one connection; with SDM's engine the
/// row is several times faster. Prints how many bytes the mirror sent in all (pieces
/// fetched twice by libtorrent's own connection and SDM's).
#[tokio::test(flavor = "multi_thread")]
async fn sdm_beats_libtorrent_on_a_capped_mirror() {
    let s = Server::start().await;
    let size = 4_000_000u64;
    let data = expected(s.seed(), size);
    let mut times = Vec::new();
    for boost in [false, true] {
        let dir = tempfile::tempdir().unwrap();
        let Some(m) = manager(dir.path(), Settings { torrent_boost: boost, ..Settings::default() }) else {
            eprintln!("skipped: build sdm-torrent-sidecar first");
            return;
        };
        let (url, sent) = slow_web_seed_counted(data.clone()).await;
        let served = dir.path().join("served");
        std::fs::create_dir_all(&served).unwrap();
        std::fs::write(served.join("c.torrent"), torrent_v1("c.bin", &[("c.bin", &data[..])], true, 64 * 1024, &url)).unwrap();
        s.serve_dir(&served);
        let Some(took) = timed(&m, s.url("/files/c.torrent")).await else { return };
        assert_eq!(std::fs::read(dir.path().join("dl").join("c.bin")).unwrap(), data, "byte-exact");
        let sent = sent.load(std::sync::atomic::Ordering::Relaxed);
        eprintln!("Speed Boost {boost}: {took:?}, mirror sent {sent} bytes for {size} ({:.0} % extra)", (sent as f64 / size as f64 - 1.0) * 100.0);
        times.push(took);
        m.shutdown().await;
    }
    assert!(times[1] * 3 < times[0], "libtorrent alone {:?}, with SDM's engine {:?}", times[0], times[1]);
}

/// "Recheck files" on a finished torrent whose file was damaged on disk: the check finds
/// the bad pieces, only those are fetched again, and the row is Completed again with the
/// file byte-exact.
#[tokio::test(flavor = "multi_thread")]
async fn recheck_downloads_only_the_damaged_pieces() {
    let dir = tempfile::tempdir().unwrap();
    let Some(m) = manager(dir.path(), Settings::default()) else {
        eprintln!("skipped: build sdm-torrent-sidecar first");
        return;
    };
    const PIECE: usize = 16 * 1024;
    let data: Vec<u8> = (0..40 * PIECE).map(|i| (i * 31 % 251) as u8).collect();
    let (seed, sent) = slow_web_seed_counted(data.clone()).await;
    let torrent = dir.path().join("fix.torrent");
    std::fs::write(&torrent, torrent_file("fix.bin", &data, &seed)).unwrap();
    let d = m.add(AddRequest { url: url::Url::from_file_path(&torrent).unwrap().to_string(), start: true, ..Default::default() }).unwrap();
    if completes(&m, d.id).await.is_none() {
        return;
    }
    let file = dir.path().join("dl").join("fix.bin");
    assert_eq!(std::fs::read(&file).unwrap(), data, "byte-exact before the damage");

    // Damage two pieces in place (the engine may still have the file open to seed it).
    {
        use std::io::{Seek, SeekFrom, Write};
        let mut f = std::fs::OpenOptions::new().write(true).open(&file).unwrap();
        for piece in [5u64, 20] {
            f.seek(SeekFrom::Start(piece * PIECE as u64 + 100)).unwrap();
            f.write_all(&[0xAA; 64]).unwrap();
        }
        f.sync_all().unwrap();
    }
    assert_ne!(std::fs::read(&file).unwrap(), data);
    let before = sent.load(std::sync::atomic::Ordering::Relaxed);

    m.recheck_torrent(d.id).await.unwrap();
    assert_eq!(m.get(d.id).unwrap().status, Status::Queued, "a finished row runs again");
    completes(&m, d.id).await.unwrap();
    assert_eq!(std::fs::read(&file).unwrap(), data, "byte-exact after the repair");
    let again = sent.load(std::sync::atomic::Ordering::Relaxed) - before;
    assert!(again >= 2 * PIECE as u64, "the two damaged pieces were fetched again: {again} bytes");
    assert!(again <= 8 * PIECE as u64, "only the damaged pieces were fetched again, not the file: {again} bytes of {}", data.len());
    assert!(logged(&m, d.id, "Checking the files again"), "{:?}", m.log(d.id).unwrap());
    assert!(logged(&m, d.id, "Check finished:") && logged(&m, d.id, "downloaded into the same files"), "{:?}", m.log(d.id).unwrap());
    m.shutdown().await;
}

/// "Locate files…" on a finished torrent whose file the user moved to another folder (and
/// damaged on the way): the engine uses the new folder, checks it, fetches only the bad
/// piece, and the row points at the new place. Nothing is written to the old folder.
#[tokio::test(flavor = "multi_thread")]
async fn a_moved_torrent_is_linked_up_and_continues() {
    let dir = tempfile::tempdir().unwrap();
    let Some(m) = manager(dir.path(), Settings::default()) else {
        eprintln!("skipped: build sdm-torrent-sidecar first");
        return;
    };
    const PIECE: usize = 16 * 1024;
    let data: Vec<u8> = (0..40 * PIECE).map(|i| (i * 17 % 241) as u8).collect();
    let (seed, sent) = slow_web_seed_counted(data.clone()).await;
    let torrent = dir.path().join("moved.torrent");
    std::fs::write(&torrent, torrent_file("moved.bin", &data, &seed)).unwrap();
    let d = m.add(AddRequest { url: url::Url::from_file_path(&torrent).unwrap().to_string(), start: true, ..Default::default() }).unwrap();
    if completes(&m, d.id).await.is_none() {
        return;
    }
    let old = dir.path().join("dl");
    let new = dir.path().join("elsewhere");
    std::fs::create_dir_all(&new).unwrap();
    // Seeding keeps the file open: stop seeding so Windows lets it move.
    m.set_torrent_seeding(d.id, "never").await.unwrap();
    let t = std::time::Instant::now();
    while std::fs::rename(old.join("moved.bin"), new.join("moved.bin")).is_err() {
        assert!(t.elapsed() < Duration::from_secs(20), "the engine never let go of the file");
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    {
        use std::io::{Seek, SeekFrom, Write};
        let mut f = std::fs::OpenOptions::new().write(true).open(new.join("moved.bin")).unwrap();
        f.seek(SeekFrom::Start(7 * PIECE as u64 + 9)).unwrap();
        f.write_all(&[0x55; 32]).unwrap();
    }
    let before = sent.load(std::sync::atomic::Ordering::Relaxed);

    assert!(m.locate_files(d.id, &old).await.is_err(), "the file isn't in the old folder");
    assert_eq!(m.locate_files(d.id, &new).await.unwrap(), new);
    completes(&m, d.id).await.unwrap();
    assert_eq!(std::fs::read(new.join("moved.bin")).unwrap(), data, "byte-exact in the new folder");
    let again = sent.load(std::sync::atomic::Ordering::Relaxed) - before;
    assert!(again >= PIECE as u64 && again <= 6 * PIECE as u64, "only the damaged piece was fetched again: {again} bytes");
    let info = m.get(d.id).unwrap();
    assert_eq!(std::path::Path::new(info.file_path.as_deref().unwrap()), new.join("moved.bin"));
    assert!(!old.join("moved.bin").exists(), "nothing written to the old folder");
    assert!(logged(&m, d.id, "Files found in"), "{:?}", m.log(d.id).unwrap());
    assert!(logged(&m, d.id, "Check finished:"), "{:?}", m.log(d.id).unwrap());
    m.shutdown().await;
}

/// The torrent row actions (docs/FEATURE_PLAN.md F-4.8): "Copy magnet link" gives the
/// info-hash and name, "Ask trackers for peers now" is accepted, and "Save .torrent file"
/// writes a file with the same info dictionary, byte for byte (the same info-hash).
#[tokio::test(flavor = "multi_thread")]
async fn a_torrent_gives_its_magnet_link_and_torrent_file() {
    let dir = tempfile::tempdir().unwrap();
    let Some(m) = manager(dir.path(), Settings::default()) else {
        eprintln!("skipped: build sdm-torrent-sidecar first");
        return;
    };
    let data: Vec<u8> = (0..20 * 16 * 1024).map(|i| (i * 7 % 253) as u8).collect();
    let seed = slow_web_seed(data.clone()).await;
    let torrent = dir.path().join("share.torrent");
    let original = torrent_file("share me.bin", &data, &seed);
    std::fs::write(&torrent, &original).unwrap();
    let d = m.add(AddRequest { url: url::Url::from_file_path(&torrent).unwrap().to_string(), start: true, ..Default::default() }).unwrap();
    if completes(&m, d.id).await.is_none() {
        return;
    }
    let hash = info_hash("share me.bin", &data);
    let magnet = m.torrent_magnet(d.id).await.unwrap();
    assert_eq!(magnet, format!("magnet:?xt=urn:btih:{hash}&dn=share+me.bin"));

    m.reannounce_torrent(d.id).await.unwrap();
    assert!(logged(&m, d.id, "Asked the trackers"), "{:?}", m.log(d.id).unwrap());

    let out = dir.path().join("saved.torrent");
    m.export_torrent(d.id, &out).await.unwrap();
    let saved = std::fs::read(&out).unwrap();
    let info = &original[b"d4:info".len()..original.len() - (bstr(b"url-list").len() + bstr(seed.as_bytes()).len() + 1)];
    assert!(saved.windows(info.len()).any(|w| w == info), "the info dictionary is the original's");
    // The saved file's info-hash is the torrent's.
    let at = saved.windows(6).position(|w| w == b"4:info").unwrap() + 6;
    let saved_hash: String = sha1::Sha1::digest(&saved[at..saved.len() - 1]).iter().map(|b| format!("{b:02x}")).collect();
    assert_eq!(saved_hash, hash);
    m.shutdown().await;
}
