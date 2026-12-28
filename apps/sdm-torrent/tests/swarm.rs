//! End-to-end tests of sdm-torrent.exe, all on localhost (no internet): DHT, LSD,
//! UPnP and NAT-PMP are off and peers are connected directly.
//!
//! These need a libtorrent build (see build.rs); without one they are ignored.

use sdm_torrent::client::SidecarConfig;
use sdm_torrent::*;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

const SEED: u64 = 1; // sdm-testserver's content seed

fn exe() -> PathBuf {
    PathBuf::from(env!("CARGO_BIN_EXE_sdm-torrent"))
}

/// Local-only settings; status every 200 ms, resume data every second.
fn settings() -> SessionSettings {
    SessionSettings {
        status_interval_ms: 200,
        resume_save_interval_secs: 1,
        ..SessionSettings::local_only()
    }
}

/// A seeder that never stops seeding and uploads at most `limit` bytes/s (0 = unlimited).
fn seeder_settings(limit: u64) -> SessionSettings {
    SessionSettings {
        upload_limit: limit,
        seeding: SeedingRules {
            ratio_limit: None,
            time_limit_secs: None,
            stop_on_metered: false,
            disabled: false,
        },
        ..settings()
    }
}

async fn spawn(dir: &Path, s: &SessionSettings) -> (SidecarClient, StartInfo) {
    // RUST_LOG=sdm_torrent=debug (plus SDM_TORRENT_DEBUG=1 for libtorrent's alerts)
    // shows the sidecars' stderr.
    let _ = tracing_subscriber::fmt()
        .with_env_filter(tracing_subscriber::EnvFilter::from_default_env())
        .with_test_writer()
        .try_init();
    SidecarClient::spawn(&SidecarConfig::new(exe(), dir), s)
        .await
        .expect("sidecar starts")
}

/// Write `size` bytes of sdm-testserver content to `dir/name`.
fn gen_file(dir: &Path, name: &str, size: u64) -> PathBuf {
    std::fs::create_dir_all(dir).unwrap();
    let p = dir.join(name);
    std::fs::write(&p, sdm_testserver::expected(SEED, size)).unwrap();
    p
}

async fn status(c: &SidecarClient, id: &TorrentId) -> TorrentStatus {
    c.status(Some(id.clone()), false).await.unwrap().remove(0)
}

async fn wait_for(
    c: &SidecarClient,
    id: &TorrentId,
    timeout: Duration,
    what: &str,
    f: impl Fn(&TorrentStatus) -> bool,
) -> TorrentStatus {
    let end = Instant::now() + timeout;
    loop {
        let s = status(c, id).await;
        if f(&s) {
            return s;
        }
        assert!(Instant::now() < end, "timed out waiting for {what}: {s:#?}");
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}

async fn port_of(c: &SidecarClient) -> u16 {
    let end = Instant::now() + Duration::from_secs(10);
    loop {
        if let Some(p) = c.session_status().await.unwrap().listen_port {
            return p;
        }
        assert!(Instant::now() < end, "sidecar never started listening");
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

fn local(port: u16) -> SocketAddr {
    SocketAddr::from(([127, 0, 0, 1], port))
}

/// Start a seeder for `file` (already on disk) and wait until it seeds.
async fn start_seeder(
    dir: &Path,
    file: &Path,
    torrent: &[u8],
    limit: u64,
) -> (SidecarClient, TorrentId, u16) {
    let (c, _) = spawn(&dir.join("seed-state"), &seeder_settings(limit)).await;
    let added = c
        .add(AddTorrent {
            source: TorrentSource::File(torrent.to_vec()),
            save_path: file.parent().unwrap().to_path_buf(),
            boost: false,
            ..Default::default()
        })
        .await
        .unwrap();
    wait_for(
        &c,
        &added.id,
        Duration::from_secs(30),
        "the seeder to seed",
        |s| s.state == TorrentState::Seeding,
    )
    .await;
    let port = port_of(&c).await;
    (c, added.id, port)
}

async fn create(
    c: &SidecarClient,
    path: &Path,
    web_seeds: Vec<String>,
    private: bool,
    v1_only: bool,
) -> CreatedTorrent {
    c.create_torrent(CreateTorrent {
        path: path.to_path_buf(),
        piece_size: 64 * 1024,
        web_seeds,
        private,
        v1_only,
        trackers: if private {
            vec!["http://127.0.0.1:9/announce".into()]
        } else {
            Vec::new()
        },
        ..Default::default()
    })
    .await
    .unwrap()
}

fn assert_same(path: &Path, size: u64) {
    let got = std::fs::read(path).unwrap();
    assert_eq!(got.len() as u64, size, "size of {}", path.display());
    assert!(
        got == sdm_testserver::expected(SEED, size),
        "content of {} differs",
        path.display()
    );
}

#[tokio::test(flavor = "multi_thread")]
#[cfg_attr(not(sdm_libtorrent), ignore = "built without libtorrent")]
async fn local_swarm_magnet_download_is_byte_exact_and_seeding_rules_apply() {
    let tmp = tempfile::tempdir().unwrap();
    let size = 3 * 1024 * 1024 + 12345;
    let file = gen_file(&tmp.path().join("seed-data"), "payload.bin", size);

    let (seed, seed_id, seed_port) = {
        let (helper, info) = spawn(&tmp.path().join("helper"), &settings()).await;
        assert!(info.engine.starts_with("libtorrent 2.1"), "{}", info.engine);
        let t = create(&helper, &file, Vec::new(), false, true).await;
        helper.shutdown().await.unwrap();
        start_seeder(tmp.path(), &file, &t.bytes, 0).await
    };

    let (dl, _) = spawn(&tmp.path().join("dl-state"), &settings()).await;
    let mut events = dl.subscribe();
    let save = tmp.path().join("dl-data");
    let added = dl
        .add(AddTorrent {
            source: TorrentSource::Magnet(format!("magnet:?xt=urn:btih:{seed_id}&dn=payload.bin")),
            save_path: save.clone(),
            peers: vec![local(seed_port)],
            ..Default::default()
        })
        .await
        .unwrap();
    assert_eq!(added.id, seed_id);
    assert_eq!(
        added.private, None,
        "a magnet's privacy is unknown until the metadata arrives"
    );
    let st = wait_for(
        &dl,
        &added.id,
        Duration::from_secs(60),
        "the download",
        |s| s.complete_on_disk,
    )
    .await;
    assert_eq!(st.total_wanted_done, size);
    assert_same(&save.join("payload.bin"), size);

    // The events told the story: metadata, then finished.
    let mut saw_meta = false;
    let mut saw_finished = false;
    while let Ok(e) = events.try_recv() {
        match e {
            Event::MetadataReceived { id, private, .. } if id == added.id => {
                assert!(!private);
                saw_meta = true;
            }
            Event::Finished { id } if id == added.id => saw_finished = true,
            _ => {}
        }
    }
    assert!(saw_meta && saw_finished);

    // Detailed status: files, peers, the seed is there.
    let d = dl
        .status(Some(added.id.clone()), true)
        .await
        .unwrap()
        .remove(0);
    assert_eq!(d.files.len(), 1);
    assert_eq!(d.files[0].done, size);

    // Seeding rules: a metered connection stops seeding, unmetered resumes it.
    let mut s = settings();
    s.metered = true;
    dl.apply_settings(s.clone()).await.unwrap();
    let st = wait_for(
        &dl,
        &added.id,
        Duration::from_secs(10),
        "seeding to stop",
        |s| s.paused,
    )
    .await;
    assert_eq!(st.seeding_stopped, Some(SeedingStopReason::Metered));
    s.metered = false;
    dl.apply_settings(s).await.unwrap();
    wait_for(
        &dl,
        &added.id,
        Duration::from_secs(10),
        "seeding to resume",
        |s| !s.paused,
    )
    .await;

    dl.shutdown().await.unwrap();
    seed.shutdown().await.unwrap();
}

#[tokio::test(flavor = "multi_thread")]
#[cfg_attr(not(sdm_libtorrent), ignore = "built without libtorrent")]
async fn web_seed_alone_completes_the_download() {
    let server = sdm_testserver::Server::start().await;
    let tmp = tempfile::tempdir().unwrap();
    let size: u64 = 2 * 1024 * 1024 + 777;
    let file = gen_file(&tmp.path().join("src"), "payload.bin", size);
    let (dl, _) = spawn(&tmp.path().join("dl-state"), &settings()).await;
    // BEP 19 url-list in the torrent itself.
    let t = create(
        &dl,
        &file,
        vec![server.url(&format!("/f/{size}"))],
        false,
        false,
    )
    .await;
    let save = tmp.path().join("dl-data");
    let added = dl
        .add(AddTorrent {
            source: TorrentSource::File(t.bytes),
            save_path: save.clone(),
            ..Default::default()
        })
        .await
        .unwrap();
    wait_for(
        &dl,
        &added.id,
        Duration::from_secs(60),
        "the web-seed download",
        |s| s.complete_on_disk,
    )
    .await;
    assert_same(&save.join("payload.bin"), size);
    assert!(server.requests() > 0);
    let d = dl.status(Some(added.id), true).await.unwrap().remove(0);
    assert_eq!(d.web_seeds, vec![server.url(&format!("/f/{size}"))]);
    dl.shutdown().await.unwrap();
}

/// Download `torrent` from the throttled seed, optionally with a user-added HTTP
/// mirror; returns the time taken.
/// Also returns the first BitTorrent peer seen during the download.
async fn timed_download(
    dir: &Path,
    torrent: &[u8],
    seed_port: u16,
    mirror: Option<String>,
    size: u64,
) -> (Duration, Option<PeerInfo>) {
    let (dl, _) = spawn(&dir.join("state"), &settings()).await;
    let save = dir.join("data");
    let t0 = Instant::now();
    let added = dl
        .add(AddTorrent {
            source: TorrentSource::File(torrent.to_vec()),
            save_path: save.clone(),
            peers: vec![local(seed_port)],
            web_seeds: mirror.into_iter().collect(),
            ..Default::default()
        })
        .await
        .unwrap();
    let mut peer = None;
    let end = Instant::now() + Duration::from_secs(90);
    loop {
        let s = status(&dl, &added.id).await;
        if s.complete_on_disk {
            break;
        }
        assert!(
            Instant::now() < end,
            "timed out waiting for the download: {s:#?}"
        );
        if peer.is_none() {
            peer = dl
                .peers(added.id.clone())
                .await
                .unwrap()
                .into_iter()
                .find(|p| !p.web_seed && p.seed);
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    let took = t0.elapsed();
    assert_same(&save.join("payload.bin"), size);
    dl.shutdown().await.unwrap();
    (took, peer)
}

#[tokio::test(flavor = "multi_thread")]
#[cfg_attr(not(sdm_libtorrent), ignore = "built without libtorrent")]
async fn user_mirror_plus_throttled_seed_beats_seed_alone() {
    let server = sdm_testserver::Server::start().await;
    let tmp = tempfile::tempdir().unwrap();
    let size: u64 = 4 * 1024 * 1024;
    let file = gen_file(&tmp.path().join("seed-data"), "payload.bin", size);
    let (helper, _) = spawn(&tmp.path().join("helper"), &settings()).await;
    let t = create(&helper, &file, Vec::new(), false, false).await;
    helper.shutdown().await.unwrap();
    // Seed capped at 512 KiB/s: ~8 s on its own.
    let (seed, _, seed_port) = start_seeder(tmp.path(), &file, &t.bytes, 512 * 1024).await;

    let (alone, peer) =
        timed_download(&tmp.path().join("a"), &t.bytes, seed_port, None, size).await;
    let (with_mirror, _) = timed_download(
        &tmp.path().join("b"),
        &t.bytes,
        seed_port,
        Some(server.url(&format!("/f/{size}"))),
        size,
    )
    .await;
    eprintln!(
        "seed only: {alone:?}, seed + HTTP mirror: {with_mirror:?}; seed connection: {peer:?}"
    );
    // Speed Boost defaults: encryption "prefer", and SDM connects out over TCP (F-8), so
    // two SDMs talk encrypted over TCP.
    let peer = peer.expect("the seed was connected");
    assert!(peer.encrypted, "{peer:?}");
    assert!(!peer.utp, "{peer:?}");
    assert!(
        with_mirror * 2 < alone,
        "mirror didn't help: seed only {alone:?}, with mirror {with_mirror:?}"
    );
    seed.shutdown().await.unwrap();
}

#[tokio::test(flavor = "multi_thread")]
#[cfg_attr(not(sdm_libtorrent), ignore = "built without libtorrent")]
async fn killed_sidecar_resumes_without_full_recheck() {
    let tmp = tempfile::tempdir().unwrap();
    let size: u64 = 6 * 1024 * 1024;
    let file = gen_file(&tmp.path().join("seed-data"), "payload.bin", size);
    let (helper, _) = spawn(&tmp.path().join("helper"), &settings()).await;
    let t = create(&helper, &file, Vec::new(), false, false).await;
    helper.shutdown().await.unwrap();
    let (seed, _, seed_port) = start_seeder(tmp.path(), &file, &t.bytes, 1024 * 1024).await;

    let state = tmp.path().join("dl-state");
    let save = tmp.path().join("dl-data");
    // TCP only: a killed process's TCP sockets are reset by the OS, so the seed drops
    // them at once. A dead uTP connection lingers on the seed until it times out, and
    // the seed refuses the restarted peer (same IP and port) as a duplicate meanwhile;
    // libtorrent then waits `min_reconnect_time` (60 s) before retrying.
    let dl_settings = SessionSettings {
        utp: false,
        ..settings()
    };
    let (dl, _) = spawn(&state, &dl_settings).await;
    let added = dl
        .add(AddTorrent {
            source: TorrentSource::File(t.bytes.clone()),
            save_path: save.clone(),
            peers: vec![local(seed_port)],
            ..Default::default()
        })
        .await
        .unwrap();
    wait_for(
        &dl,
        &added.id,
        Duration::from_secs(30),
        "some progress",
        |s| s.total_wanted_done >= size / 3,
    )
    .await;
    // Let at least one periodic resume save happen, then pull the plug.
    tokio::time::sleep(Duration::from_millis(1500)).await;
    let before = status(&dl, &added.id).await.total_wanted_done;
    assert!(
        before < size,
        "finished before the kill; make the seed slower"
    );
    dl.kill().await.unwrap();

    let (dl, info) = spawn(&state, &dl_settings).await;
    let mut events = dl.subscribe();
    assert_eq!(info.torrents, vec![added.id.clone()]);
    // Resume data was accepted: progress is back at once, not rebuilt by hashing.
    let restored = wait_for(&dl, &added.id, Duration::from_secs(5), "the restore", |s| {
        s.state != TorrentState::CheckingResume
    })
    .await;
    assert_ne!(
        restored.state,
        TorrentState::CheckingFiles,
        "a full recheck ran"
    );
    assert!(
        restored.total_wanted_done > 0,
        "resume data lost: {restored:#?}"
    );
    // Keep offering the seed, as trackers and DHT would.
    let end = Instant::now() + Duration::from_secs(60);
    loop {
        let s = status(&dl, &added.id).await;
        if s.complete_on_disk {
            break;
        }
        assert!(
            Instant::now() < end,
            "timed out waiting for the download to finish: {s:#?}"
        );
        if s.peers == 0 {
            dl.connect_peer(added.id.clone(), local(seed_port))
                .await
                .unwrap();
        }
        tokio::time::sleep(Duration::from_millis(1000)).await;
    }
    while let Ok(e) = events.try_recv() {
        if let Event::StateChanged { state, .. } = e {
            assert_ne!(state, TorrentState::CheckingFiles, "a full recheck ran");
        }
    }
    assert_same(&save.join("payload.bin"), size);
    dl.shutdown().await.unwrap();
    seed.shutdown().await.unwrap();
}

#[tokio::test(flavor = "multi_thread")]
#[cfg_attr(not(sdm_libtorrent), ignore = "built without libtorrent")]
async fn private_torrents_get_no_extra_trackers_and_torrents_survive_a_restart() {
    let tmp = tempfile::tempdir().unwrap();
    let file = gen_file(&tmp.path().join("src"), "payload.bin", 300_000);
    let extra = vec![
        "http://127.0.0.1:9/announce".to_string(),
        "udp://127.0.0.1:9/announce".to_string(),
    ];
    let s = SessionSettings {
        extra_trackers: extra.clone(),
        ..settings()
    };
    let state = tmp.path().join("state");
    let (c, _) = spawn(&state, &s).await;

    let private = create(&c, &file, Vec::new(), true, false).await;
    let public = create(&c, &file, Vec::new(), false, false).await;
    assert_ne!(private.id, public.id);

    let add = |bytes: Vec<u8>, boost: bool, sub: &str| AddTorrent {
        source: TorrentSource::File(bytes),
        save_path: tmp.path().join(sub),
        paused: true,
        boost,
        ..Default::default()
    };
    let p = c.add(add(private.bytes.clone(), true, "p")).await.unwrap();
    assert_eq!(p.private, Some(true));
    let d = c.status(Some(p.id.clone()), true).await.unwrap().remove(0);
    assert!(d.private);
    let urls: Vec<&str> = d.trackers.iter().map(|t| t.url.as_str()).collect();
    assert_eq!(
        urls,
        vec!["http://127.0.0.1:9/announce"],
        "a private torrent got extra trackers"
    );
    assert!(
        d.trackers
            .iter()
            .all(|t| t.source == TrackerSource::Torrent)
    );

    let q = c.add(add(public.bytes.clone(), true, "q")).await.unwrap();
    let d = c.status(Some(q.id.clone()), true).await.unwrap().remove(0);
    let added: Vec<&str> = d
        .trackers
        .iter()
        .filter(|t| t.source == TrackerSource::Extra)
        .map(|t| t.url.as_str())
        .collect();
    assert_eq!(
        added,
        extra.iter().map(String::as_str).collect::<Vec<_>>(),
        "public torrent with Boost on"
    );

    // Duplicate adds are refused with a clear code.
    let e = c
        .add(add(public.bytes.clone(), true, "q"))
        .await
        .unwrap_err();
    assert_eq!(e.code(), Some(ErrorCode::Duplicate));

    // A clean shutdown and restart brings both back, still paused.
    c.shutdown().await.unwrap();
    let (c, info) = spawn(&state, &s).await;
    let mut ids = info.torrents.clone();
    ids.sort();
    let mut want = vec![p.id.clone(), q.id.clone()];
    want.sort();
    assert_eq!(ids, want);
    assert!(status(&c, &p.id).await.paused);
    let d = c.status(Some(p.id.clone()), true).await.unwrap().remove(0);
    assert_eq!(
        d.trackers.len(),
        1,
        "a private torrent got extra trackers after a restart"
    );

    c.remove(q.id.clone(), false).await.unwrap();
    assert_eq!(
        c.status(Some(q.id.clone()), false)
            .await
            .unwrap_err()
            .code(),
        Some(ErrorCode::NotFound)
    );
    c.shutdown().await.unwrap();
}

/// Spike measurements for ADR-0002: idle RAM, and RAM with 50 small torrents.
/// Run with `cargo test -p sdm-torrent-sidecar --release -- --ignored --nocapture spike`.
#[tokio::test(flavor = "multi_thread")]
#[cfg_attr(not(sdm_libtorrent), ignore = "built without libtorrent")]
#[cfg_attr(sdm_libtorrent, ignore = "measurement, not a test: prints the spike numbers")]
async fn spike_memory_with_50_torrents() {
    let tmp = tempfile::tempdir().unwrap();
    let s = SessionSettings::local_only();
    let (c, info) = spawn(&tmp.path().join("state"), &s).await;
    tokio::time::sleep(Duration::from_secs(3)).await;
    let idle = c.session_status().await.unwrap();
    let data = tmp.path().join("data");
    let mut torrents = Vec::new();
    for i in 0..50 {
        let f = gen_file(
            &data.join(format!("t{i}")),
            &format!("file{i}.bin"),
            256 * 1024 + i,
        );
        torrents.push((create(&c, &f, Vec::new(), false, false).await, f));
    }
    for (t, f) in &torrents {
        c.add(AddTorrent {
            source: TorrentSource::File(t.bytes.clone()),
            save_path: f.parent().unwrap().to_path_buf(),
            ..Default::default()
        })
        .await
        .unwrap();
    }
    let end = Instant::now() + Duration::from_secs(60);
    loop {
        let all = c.status(None, false).await.unwrap();
        if all.iter().all(|s| s.state == TorrentState::Seeding) {
            break;
        }
        assert!(Instant::now() < end);
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
    tokio::time::sleep(Duration::from_secs(3)).await;
    let loaded = c.session_status().await.unwrap();
    println!(
        "SPIKE engine={} idle: working_set={} KiB private={} KiB | 50 torrents: working_set={} KiB private={} KiB",
        info.engine,
        idle.working_set / 1024,
        idle.private_bytes / 1024,
        loaded.working_set / 1024,
        loaded.private_bytes / 1024
    );
    c.shutdown().await.unwrap();
}

/// A port free for TCP and UDP on loopback.
///
/// Random ports in 20000–40000, not the OS's ephemeral ones: Windows hands those out
/// nearly in order, and Hyper-V/WSL reserve 100-port UDP blocks inside that range, so 50
/// tries in a row could all land in one reserved block ("no free port", 2026-12-06).
fn free_port() -> u16 {
    let mut x = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .subsec_nanos()
        ^ std::process::id();
    for _ in 0..200 {
        x ^= x << 13;
        x ^= x >> 17;
        x ^= x << 5;
        let p = 20000 + (x % 20000) as u16;
        if std::net::TcpListener::bind(("127.0.0.1", p)).is_ok() && std::net::UdpSocket::bind(("127.0.0.1", p)).is_ok() {
            return p;
        }
    }
    panic!("no free port");
}

async fn wait_port(c: &SidecarClient, want: u16) {
    let end = Instant::now() + Duration::from_secs(10);
    loop {
        let st = c.session_status().await.unwrap();
        if st.listen_port == Some(want) {
            return;
        }
        assert!(
            Instant::now() < end,
            "never listened on {want}: {:?} {:?}",
            st.listen_port,
            st.listen_error
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

#[tokio::test(flavor = "multi_thread")]
#[cfg_attr(not(sdm_libtorrent), ignore = "built without libtorrent")]
async fn fixed_port_is_used_and_can_change_while_running() {
    let tmp = tempfile::tempdir().unwrap();
    let size = 1024 * 1024 + 7;
    let file = gen_file(&tmp.path().join("seed-data"), "fixed.bin", size);
    let (helper, _) = spawn(&tmp.path().join("helper"), &settings()).await;
    let t = create(&helper, &file, Vec::new(), false, true).await;
    helper.shutdown().await.unwrap();

    // The seeder starts on the port the settings name.
    let first = free_port();
    let s = SessionSettings {
        listen_port: first,
        ..seeder_settings(0)
    };
    let (seed, _) = spawn(&tmp.path().join("seed-state"), &s).await;
    wait_port(&seed, first).await;
    let added = seed
        .add(AddTorrent {
            source: TorrentSource::File(t.bytes.clone()),
            save_path: file.parent().unwrap().to_path_buf(),
            boost: false,
            ..Default::default()
        })
        .await
        .unwrap();
    wait_for(&seed, &added.id, Duration::from_secs(30), "seeding", |s| {
        s.state == TorrentState::Seeding
    })
    .await;

    // A new port in the settings: the running engine moves to it.
    let second = free_port();
    seed.apply_settings(SessionSettings {
        listen_port: second,
        ..seeder_settings(0)
    })
    .await
    .unwrap();
    wait_port(&seed, second).await;

    // A second session finds the seeder on the new port.
    let (dl, _) = spawn(&tmp.path().join("dl-state"), &settings()).await;
    let save = tmp.path().join("dl-data");
    let got = dl
        .add(AddTorrent {
            source: TorrentSource::File(t.bytes.clone()),
            save_path: save.clone(),
            peers: vec![local(second)],
            ..Default::default()
        })
        .await
        .unwrap();
    wait_for(&dl, &got.id, Duration::from_secs(60), "the download", |s| {
        s.complete_on_disk
    })
    .await;
    assert_same(&save.join("fixed.bin"), size);

    dl.shutdown().await.unwrap();
    seed.shutdown().await.unwrap();
}

#[tokio::test(flavor = "multi_thread")]
#[cfg_attr(not(sdm_libtorrent), ignore = "built without libtorrent")]
async fn seeding_can_be_stopped_for_all_and_chosen_per_torrent() {
    let tmp = tempfile::tempdir().unwrap();
    let size = 256 * 1024 + 3;
    let file = gen_file(&tmp.path().join("seed-data"), "seeded.bin", size);
    let (helper, _) = spawn(&tmp.path().join("helper"), &settings()).await;
    let t = create(&helper, &file, Vec::new(), false, true).await;
    helper.shutdown().await.unwrap();
    let (c, id, _) = start_seeder(tmp.path(), &file, &t.bytes, 0).await;
    let wait = |what: &'static str, f: fn(&TorrentStatus) -> bool| {
        let (c, id) = (&c, &id);
        async move { wait_for(c, id, Duration::from_secs(10), what, f).await }
    };

    // This torrent: don't seed → stops now; follow the settings again → seeds again.
    c.set_seeding(id.clone(), Some(SeedingRules { disabled: true, ..SeedingRules::default() }))
        .await
        .unwrap();
    let st = wait("seeding to stop", |s| s.paused).await;
    assert_eq!(st.seeding_stopped, Some(SeedingStopReason::Disabled));
    assert!(st.seeding.is_some_and(|r| r.disabled));
    c.set_seeding(id.clone(), None).await.unwrap();
    let st = wait("seeding to resume", |s| !s.paused).await;
    assert_eq!((st.seeding_stopped, st.seeding), (None, None));

    // Seeding off for everything stops it; back on, it seeds again.
    let off = SessionSettings {
        seeding: SeedingRules { disabled: true, ..seeder_settings(0).seeding },
        ..seeder_settings(0)
    };
    c.apply_settings(off.clone()).await.unwrap();
    wait("seeding off for all", |s| s.paused).await;
    c.apply_settings(seeder_settings(0)).await.unwrap();
    wait("seeding back on for all", |s| !s.paused).await;

    // A torrent told to keep seeding does so even with seeding off for everything.
    c.set_seeding(
        id.clone(),
        Some(SeedingRules { ratio_limit: None, time_limit_secs: None, stop_on_metered: true, disabled: false }),
    )
    .await
    .unwrap();
    c.apply_settings(off).await.unwrap();
    tokio::time::sleep(Duration::from_millis(600)).await;
    assert!(!status(&c, &id).await.paused, "its own choice wins");

    c.shutdown().await.unwrap();
}

#[tokio::test(flavor = "multi_thread")]
#[cfg_attr(not(sdm_libtorrent), ignore = "built without libtorrent")]
async fn user_trackers_are_added_once_in_new_tiers() {
    let tmp = tempfile::tempdir().unwrap();
    let file = gen_file(&tmp.path().join("data"), "t.bin", 64 * 1024 + 1);
    let (c, _) = spawn(&tmp.path().join("state"), &settings()).await;
    let t = create(&c, &file, Vec::new(), false, true).await;
    let added = c
        .add(AddTorrent {
            source: TorrentSource::File(t.bytes.clone()),
            save_path: file.parent().unwrap().to_path_buf(),
            boost: false,
            ..Default::default()
        })
        .await
        .unwrap();
    let urls = vec!["udp://127.0.0.1:9/announce".to_string(), "http://127.0.0.1:9/announce".to_string()];
    c.add_trackers(added.id.clone(), urls.clone()).await.unwrap();
    // Again, with a trailing slash: nothing new.
    c.add_trackers(added.id.clone(), vec!["http://127.0.0.1:9/announce/".into()]).await.unwrap();
    let d = c.status(Some(added.id.clone()), true).await.unwrap().remove(0);
    let got: Vec<&str> = d.trackers.iter().map(|t| t.url.as_str()).collect();
    assert_eq!(got.len(), 2, "{got:?}");
    assert!(urls.iter().all(|u| got.contains(&u.as_str())), "{got:?}");
    assert!(c.add_trackers(added.id.clone(), vec!["ftp://x/announce".into()]).await.is_err());
    // Removing matches without case or a trailing slash; unknown ones are ignored.
    let n = c
        .remove_trackers(added.id.clone(), vec!["HTTP://127.0.0.1:9/announce/".into(), "udp://unknown:1/announce".into()])
        .await
        .unwrap();
    assert_eq!(n, 1);
    let d = c.status(Some(added.id.clone()), true).await.unwrap().remove(0);
    let got: Vec<&str> = d.trackers.iter().map(|t| t.url.as_str()).collect();
    assert_eq!(got, ["udp://127.0.0.1:9/announce"]);
    c.shutdown().await.unwrap();
}

/// `Tune` changes libtorrent settings by name until reset (and survives a settings change);
/// `Stats` returns the session counters.
#[tokio::test]
#[cfg_attr(not(sdm_libtorrent), ignore = "built without libtorrent")]
async fn settings_can_be_tuned_for_measuring_and_stats_read() {
    use sdm_torrent::{RawSetting, RawValue};
    let tmp = tempfile::tempdir().unwrap();
    let (c, _) = spawn(&tmp.path().join("state"), &settings()).await;
    let set = |name: &str, value: RawValue| RawSetting { name: name.into(), value };
    let now = c
        .tune(vec![set("mixed_mode_algorithm", RawValue::Int(1)), set("enable_outgoing_utp", RawValue::Bool(true))], vec![])
        .await
        .unwrap();
    assert!(now.contains(&set("mixed_mode_algorithm", RawValue::Int(1))), "{now:?}");
    assert!(now.contains(&set("enable_outgoing_utp", RawValue::Bool(true))), "{now:?}");
    // A settings change from SDM keeps the tuned values.
    c.apply_settings(settings()).await.unwrap();
    let st = c.stats(vec!["peer.".into()]).await.unwrap();
    assert!(st.tuned.contains(&set("mixed_mode_algorithm", RawValue::Int(1))), "{:?}", st.tuned);
    assert!(st.counters.keys().all(|k| k.starts_with("peer.")), "only the asked prefixes");
    // Reset: back to SDM's own value.
    let back = c.tune(vec![], vec!["mixed_mode_algorithm".into(), "enable_outgoing_utp".into()]).await.unwrap();
    assert!(back.contains(&set("enable_outgoing_utp", RawValue::Bool(false))), "{back:?}");
    assert!(c.stats(vec![]).await.unwrap().tuned.is_empty());
    // Unknown names and wrong types are refused, and nothing is applied.
    assert!(c.tune(vec![set("no_such_setting", RawValue::Int(1))], vec![]).await.is_err());
    assert!(c.tune(vec![set("connections_limit", RawValue::Str("x".into()))], vec![]).await.is_err());
    // Counters arrive with the next status update.
    tokio::time::sleep(std::time::Duration::from_millis(1500)).await;
    assert!(c.stats(vec![]).await.unwrap().counters.contains_key("net.recv_bytes"));
    c.shutdown().await.unwrap();
}

/// Names that aren't UTF-8 (a Latin-1 `dn=` in a magnet link) are reported with
/// replacement characters instead of failing the add, the status and the alerts.
#[tokio::test(flavor = "multi_thread")]
#[cfg_attr(not(sdm_libtorrent), ignore = "built without libtorrent")]
async fn names_that_are_not_utf8_are_reported_lossily() {
    let tmp = tempfile::tempdir().unwrap();
    let (c, _) = spawn(&tmp.path().join("state"), &settings()).await;
    let added = c
        .add(AddTorrent {
            source: TorrentSource::Magnet("magnet:?xt=urn:btih:0123456789abcdef0123456789abcdef01234567&dn=caf%E9%20cr%E8me".into()),
            save_path: tmp.path().join("data"),
            paused: true,
            ..Default::default()
        })
        .await
        .unwrap();
    assert!(added.name.starts_with("caf"), "{:?}", added.name);
    let st = status(&c, &added.id).await;
    assert!(st.name.contains('\u{FFFD}'), "{:?}", st.name);
    // The session still answers (alerts kept flowing).
    c.session_status().await.unwrap();
    c.shutdown().await.unwrap();
}

/// Measurement, not a check (run by hand: `cargo test -p sdm-torrent-sidecar --test swarm
/// transport_ab -- --ignored --nocapture`): the same 4 MiB from one seed capped at
/// 512 KiB/s over loopback, under different transport settings. The cap alone would take
/// ~8 s. docs/SPEED_PLAN.md §0 (F-8).
#[tokio::test(flavor = "multi_thread")]
#[cfg_attr(not(sdm_libtorrent), ignore = "built without libtorrent")]
#[cfg_attr(sdm_libtorrent, ignore = "measurement; run by hand")]
async fn transport_ab() {
    use sdm_torrent::{RawSetting, RawValue};
    let tmp = tempfile::tempdir().unwrap();
    let size: u64 = 4 * 1024 * 1024;
    let file = gen_file(&tmp.path().join("seed-data"), "payload.bin", size);
    let (helper, _) = spawn(&tmp.path().join("helper"), &settings()).await;
    let t = create(&helper, &file, Vec::new(), false, false).await;
    helper.shutdown().await.unwrap();
    let (seed, _, seed_port) = start_seeder(tmp.path(), &file, &t.bytes, 512 * 1024).await;
    let set = |n: &str, v: RawValue| RawSetting { name: n.into(), value: v };
    // SDM_AB_SEED_TUNE="name=int,name=int": settings for the seed, to find what slows it.
    if let Ok(spec) = std::env::var("SDM_AB_SEED_TUNE") {
        let list: Vec<RawSetting> = spec
            .split(',')
            .filter_map(|kv| kv.split_once('='))
            .map(|(k, v)| set(k.trim(), v.trim().parse().map(RawValue::Int).unwrap_or(RawValue::Bool(v.trim() == "true"))))
            .collect();
        eprintln!("seed tuned: {:?}", seed.tune(list, vec![]).await.unwrap());
    }
    let variants: Vec<(&str, SessionSettings, Vec<RawSetting>)> = vec![
        ("TCP only", SessionSettings { utp: false, ..settings() }, vec![]),
        ("as shipped (uTP on, prefer_tcp)", settings(), vec![]),
        ("uTP, peer_proportional", settings(), vec![set("mixed_mode_algorithm", RawValue::Int(1))]),
        ("uTP, target delay 300 ms", settings(), vec![set("utp_target_delay", RawValue::Int(300))]),
        ("uTP, no encryption", SessionSettings { encryption: sdm_torrent::EncryptionMode::Disabled, ..settings() }, vec![]),
    ];
    for (i, (name, s, tune)) in variants.into_iter().enumerate() {
        let dir = tmp.path().join(format!("v{i}"));
        let (dl, _) = spawn(&dir.join("state"), &s).await;
        if !tune.is_empty() {
            dl.tune(tune, vec![]).await.unwrap();
        }
        let t0 = Instant::now();
        let added = dl
            .add(AddTorrent {
                source: TorrentSource::File(t.bytes.clone()),
                save_path: dir.join("data"),
                peers: vec![local(seed_port)],
                ..Default::default()
            })
            .await
            .unwrap();
        let mut transport = String::new();
        loop {
            let st = status(&dl, &added.id).await;
            if st.complete_on_disk {
                break;
            }
            if transport.is_empty()
                && let Ok(p) = dl.peers(added.id.clone()).await
                && let Some(p) = p.first()
            {
                transport = format!("utp={} encrypted={}", p.utp, p.encrypted);
            }
            assert!(t0.elapsed() < Duration::from_secs(120), "{name}: timed out");
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        let secs = t0.elapsed().as_secs_f64();
        eprintln!("{name:<34} {secs:6.1} s  {:6.0} KiB/s  ({transport})", size as f64 / 1024.0 / secs);
        dl.shutdown().await.unwrap();
    }
    seed.shutdown().await.unwrap();
}

/// CPU time (user + kernel) a process has used so far, and its CPU cycles (exact, where
/// the time is counted in 15.6 ms clock ticks and misses short wake-ups).
#[cfg(windows)]
fn process_cpu(pid: u32) -> (Duration, u64) {
    use windows_sys::Win32::Foundation::{CloseHandle, FILETIME};
    use windows_sys::Win32::System::Threading::{
        GetProcessTimes, OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION,
    };
    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn QueryProcessCycleTime(h: *mut std::ffi::c_void, cycles: *mut u64) -> i32;
    }
    let ft = |f: FILETIME| (u64::from(f.dwHighDateTime) << 32) | u64::from(f.dwLowDateTime);
    // SAFETY: plain Win32 calls with valid out-pointers; the handle is closed.
    unsafe {
        let h = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid);
        assert!(!h.is_null(), "OpenProcess({pid}) failed");
        let zero = FILETIME { dwLowDateTime: 0, dwHighDateTime: 0 };
        let (mut c, mut e, mut k, mut u) = (zero, zero, zero, zero);
        let ok = GetProcessTimes(h, &mut c, &mut e, &mut k, &mut u);
        let mut cycles = 0u64;
        let ok2 = QueryProcessCycleTime(h, &mut cycles);
        CloseHandle(h);
        assert!(ok != 0 && ok2 != 0, "GetProcessTimes/QueryProcessCycleTime failed");
        (Duration::from_nanos((ft(k) + ft(u)) * 100), cycles)
    }
}

/// Measurement, not a check (run by hand: `cargo test -p sdm-torrent-sidecar --test swarm
/// idle_cpu -- --ignored --nocapture`): the idle sidecar's CPU use over 10 s with no
/// torrents, and how long a request takes to be answered.
#[cfg(windows)]
#[tokio::test(flavor = "multi_thread")]
#[cfg_attr(not(sdm_libtorrent), ignore = "built without libtorrent")]
#[cfg_attr(sdm_libtorrent, ignore = "measurement; run by hand")]
async fn idle_cpu_and_request_latency() {
    let tmp = tempfile::tempdir().unwrap();
    let (c, _) = spawn(&tmp.path().join("state"), &SessionSettings::local_only()).await;
    let pid = c.pid().unwrap();
    tokio::time::sleep(Duration::from_secs(2)).await;
    let (cpu0, cyc0) = process_cpu(pid);
    let t0 = Instant::now();
    tokio::time::sleep(Duration::from_secs(10)).await;
    let (cpu1, cyc1) = process_cpu(pid);
    let (idle, cycles) = (cpu1 - cpu0, cyc1 - cyc0);
    let wall = t0.elapsed();
    // Requests spaced out (as the app sends them), so each finds the engine waiting.
    let mut lat = Vec::new();
    for _ in 0..100 {
        tokio::time::sleep(Duration::from_millis(37)).await;
        let t = Instant::now();
        c.session_status().await.unwrap();
        lat.push(t.elapsed());
    }
    lat.sort();
    let avg = lat.iter().sum::<Duration>() / lat.len() as u32;
    eprintln!(
        "IDLE cpu {:.1} ms, {:.1} Mcycles over {:.1} s ({:.3} %); session_status latency avg {:.2} ms, p50 {:.2} ms, p90 {:.2} ms, max {:.2} ms",
        idle.as_secs_f64() * 1000.0,
        cycles as f64 / 1e6,
        wall.as_secs_f64(),
        idle.as_secs_f64() / wall.as_secs_f64() * 100.0,
        avg.as_secs_f64() * 1000.0,
        lat[50].as_secs_f64() * 1000.0,
        lat[90].as_secs_f64() * 1000.0,
        lat[99].as_secs_f64() * 1000.0,
    );
    c.shutdown().await.unwrap();
}

/// Write `size` bytes (a multiple of 4 KiB) of fixed pseudo-random data to `path`, past the
/// Windows file cache. A non-cached write also drops the cached pages of the range it
/// writes, so rewriting the same bytes this way makes the next reads come from the disk.
/// The modified time is kept, so a seed's resume data still matches the file.
#[cfg(windows)]
fn write_uncached(path: &Path, size: u64) {
    use std::io::Write;
    use std::os::windows::fs::OpenOptionsExt;
    const FILE_FLAG_NO_BUFFERING: u32 = 0x2000_0000;
    const FILE_FLAG_WRITE_THROUGH: u32 = 0x8000_0000;
    const CHUNK: usize = 4 << 20;
    assert_eq!(size % 4096, 0, "unbuffered writes need whole sectors");
    let mtime = std::fs::metadata(path).and_then(|m| m.modified()).ok();
    // Unbuffered I/O needs a sector-aligned buffer.
    let layout = std::alloc::Layout::from_size_align(CHUNK, 4096).unwrap();
    // SAFETY: the layout's size is non-zero; freed below with the same layout.
    let ptr = unsafe { std::alloc::alloc(layout) };
    assert!(!ptr.is_null());
    // SAFETY: `ptr` points to CHUNK bytes owned here until the dealloc below.
    let buf = unsafe { std::slice::from_raw_parts_mut(ptr, CHUNK) };
    let mut f = std::fs::OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(false)
        .custom_flags(FILE_FLAG_NO_BUFFERING | FILE_FLAG_WRITE_THROUGH)
        .open(path)
        .unwrap();
    let mut off = 0u64;
    while off < size {
        let n = CHUNK.min((size - off) as usize);
        let mut x = (off / CHUNK as u64 + 1).wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1;
        for w in buf[..n].chunks_exact_mut(8) {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            w.copy_from_slice(&x.to_le_bytes());
        }
        f.write_all(&buf[..n]).unwrap();
        off += n as u64;
    }
    drop(f);
    // SAFETY: allocated above with this layout; `buf` is no longer used.
    unsafe { std::alloc::dealloc(ptr, layout) };
    if let Some(t) = mtime {
        std::fs::File::options().write(true).open(path).unwrap().set_modified(t).unwrap();
    }
}

/// Read all of `path` through the file cache; MiB/s.
#[cfg(windows)]
fn read_rate(path: &Path) -> f64 {
    use std::io::Read;
    let t0 = Instant::now();
    let mut f = std::fs::File::open(path).unwrap();
    let mut buf = vec![0u8; 4 << 20];
    let mut total = 0u64;
    loop {
        let n = f.read(&mut buf).unwrap();
        if n == 0 {
            break;
        }
        total += n as u64;
    }
    total as f64 / 1048576.0 / t0.elapsed().as_secs_f64()
}

/// Start a sidecar with `SDM_TORRENT_DISK_IO=backend` (see `new_session` in
/// cpp/lt_bridge.cpp). The variable is set only while the process starts, so run the
/// measurement that uses this on its own.
#[cfg(windows)]
async fn spawn_with_disk_io(dir: &Path, s: &SessionSettings, backend: &str) -> (SidecarClient, StartInfo) {
    // SAFETY: only `disk_backend_seeding` calls this, and it is run alone, by name.
    unsafe { std::env::set_var("SDM_TORRENT_DISK_IO", backend) };
    let started = spawn(dir, s).await;
    // SAFETY: as above.
    unsafe { std::env::remove_var("SDM_TORRENT_DISK_IO") };
    started
}

/// Measurement, not a check (F-3.10, docs/SPEED_PLAN.md §4.2). Run by hand, alone:
/// `cargo test -p sdm-torrent-sidecar --release --test swarm disk_backend -- --ignored --nocapture`.
///
/// One seed serves a large file over loopback (TCP, no encryption, no rate limits) to a
/// sink that keeps nothing (disabled disk I/O, no hash checks), so only the seed's disk
/// path is measured, once per disk backend. Before each backend the file is rewritten
/// unbuffered, which drops it from the Windows cache: the first ("cold") run reads from
/// the disk, the second ("warm") mostly from the cache. Reports the throughput, both
/// sidecars' CPU, and the seed's peak working set and private bytes.
///
/// SDM_DISK_BENCH_MIB (default 2048), SDM_DISK_BENCH_DIR (default: target/tmp, on the
/// repo's disk), SDM_DISK_BENCH_BACKENDS (default "pread,mmap,posix"),
/// SDM_DISK_BENCH_ROUNDS (default 1).
#[cfg(windows)]
#[tokio::test(flavor = "multi_thread")]
#[cfg_attr(not(sdm_libtorrent), ignore = "built without libtorrent")]
#[cfg_attr(sdm_libtorrent, ignore = "measurement; run by hand")]
async fn disk_backend_seeding() {
    use sdm_torrent::{RawSetting, RawValue};
    const MIB: f64 = 1048576.0;
    let var = |k: &str| std::env::var(k).ok().filter(|v| !v.trim().is_empty());
    let size = var("SDM_DISK_BENCH_MIB").map_or(2048, |v| v.trim().parse::<u64>().unwrap()) << 20;
    let rounds = var("SDM_DISK_BENCH_ROUNDS").map_or(1, |v| v.trim().parse::<u32>().unwrap());
    let backends: Vec<String> = var("SDM_DISK_BENCH_BACKENDS")
        .unwrap_or_else(|| "pread,mmap,posix".into())
        .split(',')
        .map(|b| b.trim().to_string())
        .collect();
    let root = var("SDM_DISK_BENCH_DIR").map_or_else(|| PathBuf::from(env!("CARGO_TARGET_TMPDIR")), PathBuf::from);
    let tmp = tempfile::tempdir_in(&root).unwrap();
    let file = tmp.path().join("seed-data").join("big.bin");
    std::fs::create_dir_all(file.parent().unwrap()).unwrap();
    write_uncached(&file, size);
    let (cold, warm) = (read_rate(&file), read_rate(&file));
    eprintln!(
        "DISKIO data in {}: {} MiB; a plain buffered read: cold {cold:.0} MiB/s, warm {warm:.0} MiB/s",
        root.display(),
        size >> 20
    );

    let (helper, _) = spawn(&tmp.path().join("helper"), &settings()).await;
    let t = helper
        .create_torrent(CreateTorrent { path: file.clone(), ..Default::default() })
        .await
        .unwrap();
    helper.shutdown().await.unwrap();
    let fast = |s: SessionSettings| SessionSettings {
        utp: false,
        encryption: sdm_torrent::EncryptionMode::Disabled,
        ..s
    };
    // The seed checks the file once; under each backend it then resumes from its resume
    // data without reading the file.
    let seed_state = tmp.path().join("seed-state");
    let id = {
        let (seed, _) = spawn(&seed_state, &fast(seeder_settings(0))).await;
        let added = seed
            .add(AddTorrent {
                source: TorrentSource::File(t.bytes.clone()),
                save_path: file.parent().unwrap().to_path_buf(),
                boost: false,
                ..Default::default()
            })
            .await
            .unwrap();
        wait_for(&seed, &added.id, Duration::from_secs(600), "the first check", |s| {
            s.state == TorrentState::Seeding
        })
        .await;
        seed.shutdown().await.unwrap();
        added.id
    };

    let gib = size as f64 / MIB / 1024.0;
    for round in 1..=rounds {
        // Each round starts with a different backend, so none is always first.
        let mut order = backends.clone();
        order.rotate_left((round as usize - 1) % backends.len());
        for b in &order {
            write_uncached(&file, size);
            let (seed, _) = spawn_with_disk_io(&seed_state, &fast(seeder_settings(0)), b).await;
            let mut events = seed.subscribe();
            wait_for(&seed, &id, Duration::from_secs(60), "the seed to resume", |s| {
                s.state == TorrentState::Seeding
            })
            .await;
            while let Ok(e) = events.try_recv() {
                if let Event::StateChanged { state, .. } = e {
                    assert_ne!(state, TorrentState::CheckingFiles, "the seed rechecked (and cached) the file");
                }
            }
            let port = port_of(&seed).await;
            let seed_pid = seed.pid().unwrap();
            let idle = seed.session_status().await.unwrap();
            for run in ["cold", "warm"] {
                let dir = tmp.path().join(format!("sink-{round}-{b}-{run}"));
                let (sink, _) = spawn_with_disk_io(&dir, &fast(settings()), "disabled").await;
                let no_hash = RawSetting { name: "disable_hash_checks".into(), value: RawValue::Bool(true) };
                sink.tune(vec![no_hash], vec![]).await.unwrap();
                let sink_pid = sink.pid().unwrap();
                let (seed_cpu0, seed_cyc0) = process_cpu(seed_pid);
                let (sink_cpu0, _) = process_cpu(sink_pid);
                let t0 = Instant::now();
                let added = sink
                    .add(AddTorrent {
                        source: TorrentSource::File(t.bytes.clone()),
                        save_path: dir.join("data"),
                        peers: vec![local(port)],
                        boost: false,
                        ..Default::default()
                    })
                    .await
                    .unwrap();
                let mut first_byte = None;
                let mut last_kick = Instant::now();
                let (mut peak_ws, mut peak_private) = (0u64, 0u64);
                loop {
                    let st = status(&sink, &added.id).await;
                    if first_byte.is_none() && st.total_wanted_done > 0 {
                        first_byte = Some(t0.elapsed());
                    }
                    // A restarted seed sometimes misses the first connect; libtorrent would
                    // wait `min_reconnect_time` (60 s) to retry. Throughput counts from the
                    // first byte anyway.
                    if first_byte.is_none() && st.peers == 0 && last_kick.elapsed() > Duration::from_secs(1) {
                        sink.connect_peer(added.id.clone(), local(port)).await.unwrap();
                        last_kick = Instant::now();
                    }
                    let ss = seed.session_status().await.unwrap();
                    peak_ws = peak_ws.max(ss.working_set);
                    peak_private = peak_private.max(ss.private_bytes);
                    if st.total_wanted > 0 && st.total_wanted_done >= st.total_wanted {
                        break;
                    }
                    assert!(t0.elapsed() < Duration::from_secs(900), "{b} {run}: timed out: {st:#?}");
                    tokio::time::sleep(Duration::from_millis(25)).await;
                }
                let total = t0.elapsed();
                let (seed_cpu1, seed_cyc1) = process_cpu(seed_pid);
                let (sink_cpu1, _) = process_cpu(sink_pid);
                let secs = (total - first_byte.unwrap_or_default()).as_secs_f64();
                eprintln!(
                    "DISKIO round {round} {b:<5} {run}: {:6.0} MiB/s ({secs:.2} s from the first byte, {:.2} s from add) | seed CPU {:5.0} ms/GiB, {:6.0} Mcycles/GiB | sink CPU {:5.0} ms/GiB | seed working set {} -> peak {} MiB, private {} -> peak {} MiB",
                    size as f64 / MIB / secs,
                    total.as_secs_f64(),
                    (seed_cpu1 - seed_cpu0).as_secs_f64() * 1000.0 / gib,
                    (seed_cyc1 - seed_cyc0) as f64 / 1e6 / gib,
                    (sink_cpu1 - sink_cpu0).as_secs_f64() * 1000.0 / gib,
                    idle.working_set >> 20,
                    peak_ws >> 20,
                    idle.private_bytes >> 20,
                    peak_private >> 20,
                );
                sink.shutdown().await.unwrap();
            }
            seed.shutdown().await.unwrap();
        }
    }
}

/// Watch while downloading: with streaming on (sequential, first and last pieces first,
/// and deadlines on the pieces just ahead), pieces from a throttled seed arrive about in
/// order and the first MiB is readable long before the end. Turning streaming off midway
/// (which drops the deadlines) doesn't stop the download.
#[tokio::test(flavor = "multi_thread")]
#[cfg_attr(not(sdm_libtorrent), ignore = "built without libtorrent")]
async fn streaming_gets_pieces_in_order_and_the_start_early() {
    const MIB: u64 = 1024 * 1024;
    let tmp = tempfile::tempdir().unwrap();
    let size: u64 = 4 * MIB;
    let file = gen_file(&tmp.path().join("seed-data"), "movie.bin", size);
    let (helper, _) = spawn(&tmp.path().join("helper"), &settings()).await;
    // 64 KiB pieces: 64 of them.
    let t = create(&helper, &file, Vec::new(), false, false).await;
    helper.shutdown().await.unwrap();
    // Capped at 512 KiB/s: ~8 s for the whole file.
    let (seed, _, seed_port) = start_seeder(tmp.path(), &file, &t.bytes, 512 * 1024).await;

    let (dl, _) = spawn(&tmp.path().join("dl-state"), &settings()).await;
    let save = tmp.path().join("dl-data");
    let t0 = Instant::now();
    let added = dl
        .add(AddTorrent {
            source: TorrentSource::File(t.bytes.clone()),
            save_path: save.clone(),
            peers: vec![local(seed_port)],
            sequential: true,
            first_last_pieces_first: true,
            ..Default::default()
        })
        .await
        .unwrap();
    let mut first_mib = None;
    // At worst, how much was readable past the run from the file's start.
    let mut out_of_order = 0;
    let mut streaming = true;
    loop {
        let st = status(&dl, &added.id).await;
        let ranges = dl.readable_ranges(added.id.clone(), 0).await.unwrap();
        let start = ranges.first().filter(|r| r.0 == 0).map_or(0, |r| r.1);
        let have: u64 = ranges.iter().map(|(a, b)| b - a).sum();
        if streaming {
            out_of_order = out_of_order.max(have - start);
        }        if first_mib.is_none() && start >= MIB {
            first_mib = Some(t0.elapsed());
        }
        if st.complete_on_disk {
            break;
        }
        if streaming && start >= 3 * MIB {
            dl.set_streaming(added.id.clone(), false, false).await.unwrap();
            streaming = false;
        }
        assert!(t0.elapsed() < Duration::from_secs(90), "timed out: {st:#?}");
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    let total = t0.elapsed();
    let first_mib = first_mib.expect("the first MiB was readable");
    eprintln!(
        "streaming: first MiB after {first_mib:?}, all {size} bytes after {total:?}; at worst {out_of_order} bytes readable out of order"
    );
    assert!(!streaming, "the download finished before streaming was turned off");
    assert!(first_mib * 2 < total, "first MiB {first_mib:?} of {total:?}");
    // The last piece (asked for first) and a few that finished out of turn.
    assert!(out_of_order <= MIB / 2, "{out_of_order} bytes out of order");
    assert_same(&save.join("movie.bin"), size);
    dl.shutdown().await.unwrap();
    seed.shutdown().await.unwrap();
}

/// Every test here that starts a sidecar, itself or through a helper, is ignored when the
/// sidecar was built without libtorrent (it would only answer `unavailable`).
#[test]
fn sidecar_tests_are_ignored_without_libtorrent() {
    struct Item {
        name: String,
        attrs: String,
        body: String,
    }
    let src = std::fs::read_to_string(Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/swarm.rs")).unwrap();
    // Top-level functions, with the attribute and doc lines right above them.
    let mut items: Vec<Item> = Vec::new();
    let mut attrs = String::new();
    for line in src.lines() {
        if let Some(rest) = line.strip_prefix("async fn ").or_else(|| line.strip_prefix("fn ")) {
            let name = rest.split(|c: char| !(c.is_alphanumeric() || c == '_')).next().unwrap();
            items.push(Item { name: name.into(), attrs: std::mem::take(&mut attrs), body: String::new() });
        } else if line.starts_with("#[") || line.starts_with("///") {
            attrs.push_str(line);
            attrs.push('\n');
        } else {
            attrs.clear();
            if let Some(it) = items.last_mut() {
                it.body.push_str(line);
                it.body.push('\n');
            }
        }
    }
    // A call of `name`, not of a method or path that ends the same way.
    let calls = |body: &str, name: &str| {
        body.match_indices(&format!("{name}(")).any(|(i, _)| {
            !body[..i].ends_with(|c: char| c.is_alphanumeric() || c == '_' || c == '.' || c == ':')
        })
    };
    let mut spawning: Vec<String> = Vec::new();
    loop {
        let more: Vec<String> = items
            .iter()
            .filter(|it| !spawning.contains(&it.name))
            .filter(|it| it.body.contains(concat!("SidecarClient", "::spawn(")) || spawning.iter().any(|s| calls(&it.body, s)))
            .map(|it| it.name.clone())
            .collect();
        if more.is_empty() {
            break;
        }
        spawning.extend(more);
    }
    let tests: Vec<&Item> = items
        .iter()
        .filter(|it| it.attrs.contains("#[tokio::test") || it.attrs.contains("#[test]"))
        .filter(|it| spawning.contains(&it.name))
        .collect();
    assert!(tests.len() >= 10, "found only {} sidecar tests: is the parsing broken?", tests.len());
    let missing: Vec<&str> = tests
        .iter()
        .filter(|it| !it.attrs.contains("#[cfg_attr(not(sdm_libtorrent), ignore"))
        .map(|it| it.name.as_str())
        .collect();
    assert!(missing.is_empty(), "add #[cfg_attr(not(sdm_libtorrent), ignore = \"built without libtorrent\")] to {missing:?}");
}

async fn tracker_urls(c: &SidecarClient, id: &TorrentId) -> Vec<String> {
    c.status(Some(id.clone()), true).await.unwrap().remove(0).trackers.into_iter().map(|t| t.url).collect()
}

/// Speed Boost's tracker list reaches torrents added before it (a newer built-in list, or
/// "Get a fresh list"), and trackers the user removed stay removed, across a restart.
#[tokio::test]
#[cfg_attr(not(sdm_libtorrent), ignore = "built without libtorrent")]
async fn boost_trackers_reach_existing_torrents_and_removed_ones_stay_out() {
    let tmp = tempfile::tempdir().unwrap();
    let file = gen_file(&tmp.path().join("data"), "t.bin", 64 * 1024 + 3);
    let state = tmp.path().join("state");
    let (c, _) = spawn(&state, &settings()).await;
    let t = create(&c, &file, Vec::new(), false, true).await;
    let added = c
        .add(AddTorrent {
            source: TorrentSource::File(t.bytes.clone()),
            save_path: file.parent().unwrap().to_path_buf(),
            boost: true,
            ..Default::default()
        })
        .await
        .unwrap();
    assert!(tracker_urls(&c, &added.id).await.is_empty());
    let list = vec!["udp://127.0.0.1:9/announce".to_string(), "udp://127.0.0.1:10/announce".to_string()];
    c.apply_settings(SessionSettings { extra_trackers: list.clone(), ..settings() }).await.unwrap();
    assert_eq!(tracker_urls(&c, &added.id).await, list, "the new list reached an existing torrent");
    assert_eq!(c.remove_trackers(added.id.clone(), vec![list[0].clone()]).await.unwrap(), 1);
    // A changed list is applied again, but not the removed tracker.
    let longer = vec![list[0].clone(), list[1].clone(), "udp://127.0.0.1:11/announce".to_string()];
    c.apply_settings(SessionSettings { extra_trackers: longer.clone(), ..settings() }).await.unwrap();
    assert_eq!(tracker_urls(&c, &added.id).await, [list[1].clone(), longer[2].clone()]);
    c.shutdown().await.unwrap();
    // After a restart with the same list: still out.
    let (c, _) = spawn(&state, &SessionSettings { extra_trackers: longer.clone(), ..settings() }).await;
    let got = tracker_urls(&c, &added.id).await;
    assert!(!got.contains(&list[0]), "{got:?}");
    assert_eq!(got.len(), 2, "{got:?}");
    c.shutdown().await.unwrap();
}

/// SDM's HTTP engine hands pieces to the engine (docs/SPEED_PLAN.md S-1): the layout and
/// web seeds are reported, wanted pieces are listed, a bad piece is rejected by the hash
/// check, good ones pass, a piece already there isn't needed, and pieces alone complete
/// the download byte-exact.
#[tokio::test(flavor = "multi_thread")]
#[cfg_attr(not(sdm_libtorrent), ignore = "built without libtorrent")]
async fn pieces_added_by_sdm_are_hash_checked() {
    let tmp = tempfile::tempdir().unwrap();
    let size: u64 = 5 * 64 * 1024 + 1234;
    let file = gen_file(&tmp.path().join("src"), "payload.bin", size);
    let (dl, _) = spawn(&tmp.path().join("state"), &settings()).await;
    let mirror = "http://127.0.0.1:9/payload.bin?sig=abc".to_string();
    let t = create(&dl, &file, vec![mirror.clone()], false, true).await;
    let save = tmp.path().join("data");
    let added = dl
        .add(AddTorrent { source: TorrentSource::File(t.bytes), save_path: save.clone(), ..Default::default() })
        .await
        .unwrap();
    let mut events = dl.subscribe();
    let l = dl.piece_info(added.id.clone()).await.unwrap().expect("metadata of a .torrent is known");
    assert_eq!((l.piece_length, l.num_pieces, l.total_size), (64 * 1024, 6, size));
    assert_eq!(l.files, vec![PieceFile { path: "payload.bin".into(), offset: 0, size, pad: false }]);
    assert_eq!(l.web_seeds, vec![mirror]);
    // libtorrent itself may not use a local mirror whose link has a query (its SSRF rule).
    wait_for(&dl, &added.id, Duration::from_secs(10), "checking to end", |s| {
        matches!(s.state, TorrentState::Downloading)
    })
    .await;
    let w = dl.wanted_pieces(added.id.clone(), 100).await.unwrap();
    assert_eq!(w.free, (0..6).collect::<Vec<u32>>());
    assert!(w.busy.is_empty() && !w.finished && !w.checking, "{w:?}");

    let data = std::fs::read(&file).unwrap();
    let piece = |p: u32| data[(p as usize * 65536)..((p as usize + 1) * 65536).min(data.len())].to_vec();
    let mut bad = piece(2);
    bad[100] ^= 0xff;
    assert_eq!(dl.add_piece(added.id.clone(), 2, bad).await.unwrap(), PieceVerdict::Failed);
    assert!(dl.add_piece(added.id.clone(), 2, vec![0; 10]).await.is_err(), "a short piece is refused");
    assert_eq!(dl.add_piece(added.id.clone(), 2, piece(2)).await.unwrap(), PieceVerdict::Passed);
    assert_eq!(dl.add_piece(added.id.clone(), 2, piece(2)).await.unwrap(), PieceVerdict::NotNeeded);
    let w = dl.wanted_pieces(added.id.clone(), 3).await.unwrap();
    assert_eq!(w.free, vec![0, 1, 3], "at most `max`, the one here left out");
    let mut hash_failed = false;
    while let Ok(e) = events.try_recv() {
        hash_failed |= matches!(e, Event::HashFailed { piece: 2, .. });
    }
    assert!(hash_failed, "the bad piece is reported as an event too");
    for p in [0, 1, 3, 4, 5] {
        assert_eq!(dl.add_piece(added.id.clone(), p, piece(p)).await.unwrap(), PieceVerdict::Passed);
    }
    wait_for(&dl, &added.id, Duration::from_secs(20), "the download", |s| s.complete_on_disk).await;
    assert_same(&save.join("payload.bin"), size);
    assert!(dl.wanted_pieces(added.id.clone(), 10).await.unwrap().finished);
    dl.shutdown().await.unwrap();
}
