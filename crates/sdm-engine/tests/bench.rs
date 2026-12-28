//! Throughput benchmark of the HTTP engine's hot path (ignored by default).
//!
//! ```text
//! cargo test -p sdm-engine --release --test bench -- --ignored --nocapture
//! ```
//!
//! Downloads `SDM_BENCH_MB` MiB (default 1024) with 16 connections and prints wall time,
//! throughput and this process's CPU time. The server runs in this process unless
//! `SDM_BENCH_SERVER` names a running `sdm-testserver` (e.g. `127.0.0.1:8787`), which
//! keeps the server's own CPU out of the numbers.

use sdm_engine::{ClientConfig, DownloadOptions, DownloadRequest, Job, Outcome, Progress, build_client};
use std::time::{Duration, Instant};
use tokio::sync::watch;
use tokio_util::sync::CancellationToken;

/// (user, kernel) CPU time of this process so far.
#[cfg(windows)]
fn cpu_time() -> (Duration, Duration) {
    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn GetCurrentProcess() -> isize;
        fn GetProcessTimes(h: isize, created: *mut u64, exited: *mut u64, kernel: *mut u64, user: *mut u64) -> i32;
    }
    let (mut c, mut e, mut k, mut u) = (0u64, 0u64, 0u64, 0u64);
    // SAFETY: the pseudo handle is always valid; the out pointers point at live u64s
    // (FILETIME is two u32s, 8 bytes).
    let ok = unsafe { GetProcessTimes(GetCurrentProcess(), &mut c, &mut e, &mut k, &mut u) };
    assert_ne!(ok, 0);
    (Duration::from_nanos(u * 100), Duration::from_nanos(k * 100))
}

#[cfg(not(windows))]
fn cpu_time() -> (Duration, Duration) {
    (Duration::ZERO, Duration::ZERO)
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "benchmark: run in release with --ignored --nocapture"]
async fn bench_16_connections() {
    let mb: u64 = std::env::var("SDM_BENCH_MB").ok().and_then(|v| v.parse().ok()).unwrap_or(1024);
    let runs: u32 = std::env::var("SDM_BENCH_RUNS").ok().and_then(|v| v.parse().ok()).unwrap_or(1);
    let (_server, base, seed) = match std::env::var("SDM_BENCH_SERVER") {
        Ok(addr) => (None, format!("http://{addr}"), 1),
        Err(_) => {
            let s = sdm_testserver::Server::start().await;
            let base = format!("http://{}", s.addr);
            let seed = s.seed();
            (Some(s), base, seed)
        }
    };
    for _ in 0..runs {
        once(&base, seed, mb).await;
    }
}

async fn once(base: &str, seed: u64, mb: u64) {
    let size = mb << 20;
    let dir = tempfile::tempdir().unwrap();
    let opts = DownloadOptions {
        max_connections: 16,
        initial_connections: 16,
        min_connections: 16,
        ..Default::default()
    };
    let client = build_client(&ClientConfig::default()).unwrap();
    let (tx, _rx) = watch::channel(Progress::new(""));
    let url = format!("{base}/f/{size}");
    let cpu0 = cpu_time();
    let t0 = Instant::now();
    let r = sdm_engine::run(client, Job::New(DownloadRequest::new(url, dir.path())), opts, tx, CancellationToken::new()).await;
    let wall = t0.elapsed();
    let cpu1 = cpu_time();
    let (user, kernel) = (cpu1.0 - cpu0.0, cpu1.1 - cpu0.1);
    let cpu = user + kernel;
    let path = match r.expect("download failed") {
        Outcome::Completed { path, .. } => path,
        o => panic!("unexpected outcome {o:?}"),
    };
    // Spot-check the content (outside the timed part).
    let data = std::fs::read(&path).unwrap();
    assert_eq!(data.len() as u64, size);
    let mut i = 0u64;
    while i < size {
        assert_eq!(data[i as usize], sdm_testserver::byte_at(seed, i), "byte {i}");
        i += 4093;
    }
    let mibs = mb as f64 / wall.as_secs_f64();
    println!(
        "BENCH size={mb} MiB wall={:.3}s throughput={mibs:.0} MiB/s cpu={:.3}s (user {:.3}s, kernel {:.3}s) cpu_per_GiB={:.3}s",
        wall.as_secs_f64(),
        cpu.as_secs_f64(),
        user.as_secs_f64(),
        kernel.as_secs_f64(),
        cpu.as_secs_f64() / (mb as f64 / 1024.0)
    );
}
