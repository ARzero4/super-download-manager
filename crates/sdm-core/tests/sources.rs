//! Link sources for the Link Grabber: the Site Grabber (a local test site), video
//! playlists (media links added as yt-dlp downloads) and Hugging Face models (a fake API).

use sdm_core::{Manager, Store};
use sdm_proto::grab::{CrawlOptions, Grab, GrabAdd, GrabLink};
use sdm_proto::{Event, Settings, SiteProfile, Status};
use sdm_testserver::Server;
use std::collections::BTreeMap;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::broadcast::Receiver;

fn manager(dir: &Path) -> Arc<Manager> {
    let m = Manager::new(Store::open(&dir.join("db.sqlite")).unwrap()).unwrap();
    m.set_settings(Settings { download_dir: dir.to_string_lossy().into_owned(), use_category_folders: false, ..Settings::default() }).unwrap();
    m.start();
    m
}

/// Wait for an event of grab `id` that `f` accepts.
async fn wait_for<T>(ev: &mut Receiver<Event>, secs: u64, mut f: impl FnMut(Event) -> Option<T>) -> T {
    tokio::time::timeout(Duration::from_secs(secs), async {
        loop {
            match ev.recv().await {
                Ok(e) => {
                    if let Some(t) = f(e) {
                        return t;
                    }
                }
                Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => {}
                Err(e) => panic!("events closed: {e}"),
            }
        }
    })
    .await
    .expect("timed out waiting for an event")
}

/// Run a crawl to its end; the files offered, as paths (`localhost:` marks the other host).
async fn crawl(s: &Server, m: &Arc<Manager>, start: &str, opts: CrawlOptions) -> (u64, Vec<String>) {
    let mut ev = m.subscribe();
    let id = m.crawl(&s.url(start), opts).unwrap();
    wait_for(&mut ev, 60, |e| matches!(e, Event::GrabMore { id: g, busy: None, .. } if g == id).then_some(())).await;
    let g = m.pending_grabs().into_iter().find(|g| g.id == id).expect("the list is open");
    let here = s.url("");
    let other = format!("http://localhost:{}", s.addr.port());
    let mut files: Vec<String> = g.links.iter().map(|l| l.url.replace(&here, "").replace(&other, "localhost:")).collect();
    files.sort();
    (id, files)
}

fn sorted(v: &[&str]) -> Vec<String> {
    let mut v: Vec<String> = v.iter().map(|s| s.to_string()).collect();
    v.sort();
    v
}

const DEPTH_0: &[&str] = &["/site/root.zip", "/site/logo.png"];
const DEPTH_1: &[&str] = &[
    "/site/root.zip",
    "/site/logo.png",
    "/site/get?id=7",
    "/site/a1.pdf",
    "/site/a2.mp3",
    "/site/a3.mp4",
    "/site/A4.ZIP?dl=1",
    "/site/files/one.zip",
    "/site/files/two.iso",
];

#[tokio::test(flavor = "multi_thread")]
async fn site_grabber_follows_links_to_the_set_depth() {
    let s = Server::start().await;
    let dir = tempfile::tempdir().unwrap();
    let m = manager(dir.path());

    let (_, files) = crawl(&s, &m, "/site/index.html", CrawlOptions { depth: 0, ..Default::default() }).await;
    assert_eq!(files, sorted(DEPTH_0), "the start page only");

    s.state.site_log.lock().clear();
    let (id, files) = crawl(&s, &m, "/site/index.html", CrawlOptions::default()).await;
    assert_eq!(files, sorted(DEPTH_1), "default depth 1: the start page and the pages it links to");
    let log = s.state.site_log.lock().clone();
    assert!(!log.iter().any(|p| p.contains("/private/")), "robots.txt keeps out of /site/private/: {log:?}");
    assert!(!log.iter().any(|p| p.contains("offsite") || p.contains("commented") || p.contains("deep/")), "{log:?}");
    assert!(log.iter().any(|p| p == "/site/get?id=7"), "a link without a file type is read to see what it is");
    // Page links themselves are not offered; text from the page is kept.
    let g = m.pending_grabs().into_iter().find(|g| g.id == id).unwrap();
    assert!(g.links.iter().any(|l| l.url.ends_with("/site/root.zip") && l.text == "Root zip"));
    m.close_grab(id);

    let (_, files) = crawl(&s, &m, "/site/index.html", CrawlOptions { depth: 3, ..Default::default() }).await;
    let mut want = DEPTH_1.to_vec();
    // `deep/b.html` has <base href="/site/deep/sub/">; c.html links one folder up.
    want.extend(["/site/deep/sub/b1.7z", "/site/deep/c1.tar.gz", "/site/files/sub/three.rar"]);
    assert_eq!(files, sorted(&want));
}

#[tokio::test(flavor = "multi_thread")]
async fn site_grabber_options_robots_other_sites_filters_and_listings() {
    let s = Server::start().await;
    let dir = tempfile::tempdir().unwrap();
    let m = manager(dir.path());

    let (_, files) = crawl(&s, &m, "/site/index.html", CrawlOptions { robots: false, ..Default::default() }).await;
    let mut want = DEPTH_1.to_vec();
    want.extend(["/site/private/secret.zip", "/site/private/hidden.zip"]);
    assert_eq!(files, sorted(&want), "robots.txt ignored on request");

    s.state.site_log.lock().clear();
    let (_, files) = crawl(&s, &m, "/site/index.html", CrawlOptions { same_site: false, ..Default::default() }).await;
    let mut want = DEPTH_1.to_vec();
    want.extend(["localhost:/site/offsite.zip", "localhost:/site/far.zip"]);
    assert_eq!(files, sorted(&want), "other sites: one hop");
    let log = s.state.site_log.lock().clone();
    assert!(log.iter().any(|p| p == "/site/offsite.html") && !log.iter().any(|p| p == "/site/farther.html"), "{log:?}");

    s.state.site_log.lock().clear();
    let opts = CrawlOptions { depth: 3, include: vec!["*.zip".into(), "7z".into()], exclude: vec!["*/files/*".into()], ..Default::default() };
    let (_, files) = crawl(&s, &m, "/site/index.html", opts).await;
    assert_eq!(files, sorted(&["/site/root.zip", "/site/A4.ZIP?dl=1", "/site/deep/sub/b1.7z"]));
    let log = s.state.site_log.lock().clone();
    // (Earlier lists may still be checking their files: only pages count here.)
    assert!(!log.iter().any(|p| p.starts_with("/site/files/") && p.ends_with('/')), "excluded folders aren't read: {log:?}");

    // A folder listing: sorting links and the parent folder are not followed.
    s.state.site_log.lock().clear();
    let (_, files) = crawl(&s, &m, "/site/files/", CrawlOptions { depth: 2, ..Default::default() }).await;
    assert_eq!(files, sorted(&["/site/files/one.zip", "/site/files/two.iso", "/site/files/sub/three.rar"]));
    let log = s.state.site_log.lock().clone();
    assert_eq!(log.iter().filter(|p| p.ends_with(".html") || p.ends_with('/') || p.contains("?C=")).cloned().collect::<Vec<_>>(), ["/site/files/", "/site/files/sub/"]);
}

#[tokio::test(flavor = "multi_thread")]
async fn site_grabber_size_limits_apply_after_the_check() {
    let s = Server::start().await;
    let dir = tempfile::tempdir().unwrap();
    let m = manager(dir.path());
    let mut ev = m.subscribe();
    let (id, files) = crawl(&s, &m, "/site/files/", CrawlOptions { depth: 0, min_size: Some(1 << 20), ..Default::default() }).await;
    assert_eq!(files.len(), 2);
    let g = m.pending_grabs().into_iter().find(|g| g.id == id).unwrap();
    let mut states = BTreeMap::new();
    while states.len() < 2 {
        let infos = wait_for(&mut ev, 20, |e| match e {
            Event::GrabInfo { id: g, infos } if g == id => Some(infos),
            _ => None,
        })
        .await;
        for i in infos {
            let name = g.links[i.index].url.rsplit('/').next().unwrap().to_string();
            states.insert(name, (i.state, i.size, i.note));
        }
    }
    assert_eq!(states["two.iso"], ("file".to_string(), Some(2 << 20), None));
    assert_eq!(states["one.zip"].0, "skipped");
    assert_eq!(states["one.zip"].2.as_deref(), Some("smaller than 1.0 MB"));
}

#[tokio::test(flavor = "multi_thread")]
async fn closing_the_list_stops_the_crawl() {
    let s = Server::start().await;
    let dir = tempfile::tempdir().unwrap();
    let m = manager(dir.path());
    let mut ev = m.subscribe();
    let id = m.crawl(&s.url("/site/wide/0.html"), CrawlOptions { depth: 5, max_pages: 2000, ..Default::default() }).unwrap();
    // The list opens at once, still empty and busy; files arrive while pages are read.
    let g = wait_for(&mut ev, 10, |e| match e {
        Event::Grab { grab } if grab.id == id => Some(grab),
        _ => None,
    })
    .await;
    assert!(g.links.is_empty() && g.busy.is_some());
    wait_for(&mut ev, 30, |e| matches!(e, Event::GrabMore { id: g, ref links, busy: Some(_) } if g == id && !links.is_empty()).then_some(())).await;
    m.close_grab(id);
    tokio::time::sleep(Duration::from_millis(800)).await;
    let after_close = s.state.site_log.lock().len();
    tokio::time::sleep(Duration::from_millis(1500)).await;
    let later = s.state.site_log.lock().len();
    assert_eq!(after_close, later, "no more pages read once the list is closed");
    assert!(later < 100, "{later} pages");
    assert!(m.pending_grabs().is_empty());
}

#[tokio::test(flavor = "multi_thread")]
async fn video_links_skip_the_check_and_become_ytdlp_downloads() {
    let s = Server::start().await;
    let dir = tempfile::tempdir().unwrap();
    let m = manager(dir.path());
    let mut ev = m.subscribe();
    let video = GrabLink { url: s.url("/page/video.html"), name: Some("Talk. Part 1".into()), text: "12:34".into(), kind: "media".into(), ..Default::default() };
    let id = m.open_grab(Grab { page: Some("https://video.test/playlist?list=1".into()), source: "ui".into(), links: vec![video], ..Default::default() }).unwrap();
    let infos = wait_for(&mut ev, 10, |e| match e {
        Event::GrabInfo { id: g, infos } if g == id => Some(infos),
        _ => None,
    })
    .await;
    assert_eq!(infos[0].state, "file", "a video page isn't probed (it would look like a web page)");
    let r = m.add_from_grab(GrabAdd { id, indices: vec![0], start: false, ..Default::default() }).unwrap();
    let d = &r.added[0];
    assert_eq!(d.kind, "media");
    assert_eq!(d.file_name, None, "yt-dlp names the file");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_model_lists_its_files_with_sizes_checksums_and_one_variant() {
    let s = Server::start().await;
    let dir = tempfile::tempdir().unwrap();
    let m = manager(dir.path());
    let mut ev = m.subscribe();
    let base = s.url("/hf");
    let id = m.open_model_at(&base, "test/gguf").await.unwrap();
    let g = wait_for(&mut ev, 10, |e| match e {
        Event::Grab { grab } if grab.id == id => Some(grab),
        _ => None,
    })
    .await;
    assert_eq!(g.title.as_deref(), Some("test/gguf"));
    type Row<'a> = (&'a str, Option<u64>, Option<&'a str>, Option<bool>, Option<&'a str>);
    let rows: Vec<Row> =
        g.links.iter().map(|l| (l.text.as_str(), l.size, l.group.as_deref(), l.checked, l.folder.as_deref())).collect();
    assert_eq!(
        rows,
        [
            (".gitattributes", Some(1519), None, Some(false), Some("gguf")),
            ("README.md", Some(300), None, Some(false), Some("gguf")),
            ("model-Q4_K_M.gguf", Some(3000), Some("Q4_K_M"), Some(true), Some("gguf")),
            ("model-Q2_K.gguf", Some(2000), Some("Q2_K"), Some(false), Some("gguf")),
            ("Q8_0/model-Q8_0-00001-of-00002.gguf", Some(4000), Some("Q8_0"), Some(false), Some("gguf/Q8_0")),
            ("Q8_0/model-Q8_0-00002-of-00002.gguf", Some(4100), Some("Q8_0"), Some(false), Some("gguf/Q8_0")),
            ("mmproj-model-f16.gguf", Some(500), Some("mmproj"), Some(false), Some("gguf")),
        ],
        "both pages of the list; Q4_K_M picked; folders kept"
    );
    assert_eq!(g.links[4].url, format!("{base}/test/gguf/resolve/main/Q8_0/model-Q8_0-00001-of-00002.gguf"));
    assert_eq!(g.links[4].name.as_deref(), Some("model-Q8_0-00001-of-00002.gguf"));
    use sha2::Digest as _;
    let want = format!("sha256:{}", hex::encode(sha2::Sha256::digest(sdm_testserver::site::hf_file(3000))));
    assert_eq!(g.links[2].checksum.as_deref(), Some(want.as_str()), "the LFS oid");
    assert_eq!(g.links[0].checksum, None, "small files have no SHA-256 in the list");

    // Sizes are known: no online check needed.
    let before = s.requests();
    let mut known = 0;
    while known < 7 {
        let infos = wait_for(&mut ev, 10, |e| match e {
            Event::GrabInfo { id: g, infos } if g == id => Some(infos),
            _ => None,
        })
        .await;
        assert!(infos.iter().all(|i| i.state == "file" && i.size.is_some()));
        known += infos.len();
    }
    assert_eq!(s.requests(), before);

    // Download the picked variant and one whose checksum is wrong: the engine checks.
    let out = dir.path().join("models");
    let r = m.add_from_grab(GrabAdd { id, indices: vec![2, 3], folder: Some(out.to_string_lossy().into_owned()), start: true, ..Default::default() }).unwrap();
    assert_eq!(r.added.len(), 2, "{:?}", r.failed);
    let (good, bad) = (r.added[0].id, r.added[1].id);
    let t = std::time::Instant::now();
    while [good, bad].iter().any(|&i| !matches!(m.get(i).unwrap().status, Status::Completed | Status::Failed)) {
        assert!(t.elapsed() < Duration::from_secs(30), "downloads didn't finish");
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    let d = m.get(good).unwrap();
    assert_eq!(d.status, Status::Completed, "{:?}", d.error);
    assert_eq!(Path::new(d.file_path.as_deref().unwrap()), out.join("gguf").join("model-Q4_K_M.gguf"));
    assert_eq!(std::fs::read(out.join("gguf").join("model-Q4_K_M.gguf")).unwrap(), sdm_testserver::site::hf_file(3000));
    let b = m.get(bad).unwrap();
    assert_eq!(b.status, Status::Failed);
    assert!(b.error.as_deref().unwrap_or("").to_lowercase().contains("sha-256 mismatch"), "{:?}", b.error);
}

#[tokio::test(flavor = "multi_thread")]
async fn model_links_revisions_plain_weights_and_logins() {
    let s = Server::start().await;
    let dir = tempfile::tempdir().unwrap();
    let m = manager(dir.path());
    let base = s.url("/hf");

    // A link with a revision; a safetensors model: everything but the older weights.
    let id = m.open_model_at(&base, "https://huggingface.co/test/plain/tree/v1").await.unwrap();
    let g = m.pending_grabs().into_iter().find(|g| g.id == id).unwrap();
    let checked: Vec<(&str, bool)> = g.links.iter().map(|l| (l.text.as_str(), l.checked.unwrap())).collect();
    assert_eq!(
        checked,
        [(".gitattributes", false), ("config.json", true), ("model.safetensors", true), ("pytorch_model.bin", false), ("tokenizer/tokenizer.json", true)]
    );
    assert!(g.links[2].url.ends_with("/hf/test/plain/resolve/v1/model.safetensors"));
    assert_eq!(g.links[4].folder.as_deref(), Some("plain/tokenizer"));
    assert!(g.links.iter().all(|l| l.group.is_none()));

    for repo in ["test/gated", "hf.co/test/private"] {
        let e = m.open_model_at(&base, repo).await.unwrap_err().to_string();
        assert!(e.contains(sdm_core::manager::HF_LOGIN), "{repo}: {e}");
    }
    assert!(m.open_model_at(&base, "not a model").await.is_err());

    // The token from a site profile goes with the API requests.
    let token = SiteProfile { site: "127.0.0.1".into(), headers: vec![("Authorization".into(), format!("Bearer {}", sdm_testserver::site::HF_TOKEN))], ..Default::default() };
    m.set_profiles(vec![token]).unwrap();
    let id = m.open_model_at(&base, "test/private").await.unwrap();
    let g = m.pending_grabs().into_iter().find(|g| g.id == id).unwrap();
    assert_eq!(g.links.len(), 1);
    assert_eq!(g.links[0].checked, Some(true));
}
