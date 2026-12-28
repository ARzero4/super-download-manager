//! Cookies, sign-in headers and FTP passwords stay out of the `.sdmstate` file next to the
//! download; a resumed download still sends them (they come from SDM's own database).

use sdm_core::{Manager, Store};
use sdm_proto::{AddRequest, Settings, Status};
use sdm_testserver::expected;
use sdm_testserver::ftp::{Unftp, UnftpOptions};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};

const MB: u64 = 1024 * 1024;
const SEED: u64 = 5;
const COOKIE: &str = "sid=cookie-secret-123";
const TOKEN: &str = "Bearer token-secret-456";

fn manager(db: &Path, dir: &Path, speed: u64) -> Arc<Manager> {
    let m = Manager::new(Store::open(db).unwrap()).unwrap();
    m.set_settings(Settings {
        download_dir: dir.to_string_lossy().into_owned(),
        use_category_folders: false,
        global_speed_limit: speed,
        ..Settings::default()
    })
    .unwrap();
    m.start();
    m
}

async fn wait_status(m: &Manager, id: i64, want: Status, secs: u64) {
    let t = std::time::Instant::now();
    loop {
        let d = m.get(id).unwrap();
        if d.status == want {
            return;
        }
        assert!(t.elapsed() < Duration::from_secs(secs), "timeout waiting for {want:?}, still {:?} ({:?})", d.status, d.error);
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

/// A file server that answers only requests with the right cookie and token (403
/// otherwise), supports ranges, and remembers which requests came without them.
struct CookieServer {
    base: String,
    refused: Arc<Mutex<usize>>,
    served: Arc<Mutex<usize>>,
}

async fn cookie_server(size: u64) -> CookieServer {
    let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", l.local_addr().unwrap());
    let (refused, served) = (Arc::new(Mutex::new(0)), Arc::new(Mutex::new(0)));
    let (r2, s2) = (refused.clone(), served.clone());
    let data = Arc::new(expected(SEED, size));
    tokio::spawn(async move {
        loop {
            let Ok((mut sock, _)) = l.accept().await else { return };
            let (refused, served, data) = (r2.clone(), s2.clone(), data.clone());
            tokio::spawn(async move {
                let mut buf = Vec::new();
                let mut chunk = [0u8; 4096];
                while !buf.windows(4).any(|w| w == b"\r\n\r\n") {
                    match sock.read(&mut chunk).await {
                        Ok(0) | Err(_) => return,
                        Ok(n) => buf.extend_from_slice(&chunk[..n]),
                    }
                }
                let head = String::from_utf8_lossy(&buf).to_string();
                let header = |name: &str| {
                    head.lines().find_map(|l| {
                        let (k, v) = l.split_once(':')?;
                        k.trim().eq_ignore_ascii_case(name).then(|| v.trim().to_string())
                    })
                };
                if header("cookie").as_deref() != Some(COOKIE) || header("authorization").as_deref() != Some(TOKEN) {
                    *refused.lock().unwrap() += 1;
                    let _ = sock.write_all(b"HTTP/1.1 403 Forbidden\r\nContent-Length: 0\r\nConnection: close\r\n\r\n").await;
                    return;
                }
                *served.lock().unwrap() += 1;
                let total = data.len() as u64;
                let range = header("range").and_then(|r| {
                    let (a, b) = r.strip_prefix("bytes=")?.split_once('-')?;
                    let a: u64 = a.parse().ok()?;
                    let b: u64 = if b.is_empty() { total - 1 } else { b.parse::<u64>().ok()?.min(total - 1) };
                    Some((a, b))
                });
                let (status, from, to) = match range {
                    Some((a, b)) => ("206 Partial Content", a, b),
                    None => ("200 OK", 0, total - 1),
                };
                let mut resp = format!(
                    "HTTP/1.1 {status}\r\nContent-Length: {}\r\nAccept-Ranges: bytes\r\nETag: \"same\"\r\nContent-Type: application/octet-stream\r\nContent-Disposition: attachment; filename=\"secret.bin\"\r\nConnection: close\r\n",
                    to - from + 1
                );
                if range.is_some() {
                    resp.push_str(&format!("Content-Range: bytes {from}-{to}/{total}\r\n"));
                }
                resp.push_str("\r\n");
                if sock.write_all(resp.as_bytes()).await.is_err() {
                    return;
                }
                // About 2 MB/s per connection, so the test can pause it midway.
                for piece in data[from as usize..=to as usize].chunks(32 * 1024) {
                    if sock.write_all(piece).await.is_err() {
                        return;
                    }
                    tokio::time::sleep(Duration::from_millis(15)).await;
                }
            });
        }
    });
    CookieServer { base, refused, served }
}

fn state_file(m: &Manager, id: i64) -> PathBuf {
    PathBuf::from(m.details(id).unwrap().state_path.expect("a paused download has a state file"))
}

fn assert_no_secrets(text: &str, secrets: &[&str]) {
    for s in secrets {
        assert!(!text.contains(s), "{s} is in the state file: {text}");
    }
    let low = text.to_ascii_lowercase();
    assert!(!low.contains("cookie") && !low.contains("authorization"), "{text}");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_resumed_download_still_sends_its_cookie_but_the_state_file_has_none() {
    let size = 12 * MB;
    let s = cookie_server(size).await;
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("db.sqlite");
    let id;
    {
        let m = manager(&db, dir.path(), 3 * MB);
        id = m
            .add(AddRequest {
                url: format!("{}/secret.bin", s.base),
                headers: vec![("Cookie".into(), COOKIE.into()), ("Authorization".into(), TOKEN.into())],
                start: true,
                ..Default::default()
            })
            .unwrap()
            .id;
        wait_status(&m, id, Status::Downloading, 10).await;
        tokio::time::sleep(Duration::from_millis(1500)).await;
        m.pause(id).unwrap();
        wait_status(&m, id, Status::Paused, 10).await;
        let d = m.get(id).unwrap();
        assert!(d.downloaded > 0 && d.downloaded < size, "{}", d.downloaded);
        let text = std::fs::read_to_string(state_file(&m, id)).unwrap();
        assert_no_secrets(&text, &["cookie-secret", "token-secret"]);
        m.shutdown().await;
    }
    // A new SDM over the same database resumes the same file, with the cookie and token.
    let before = *s.served.lock().unwrap();
    let m = manager(&db, dir.path(), 0);
    m.resume(id).unwrap();
    wait_status(&m, id, Status::Completed, 60).await;
    assert_eq!(*s.refused.lock().unwrap(), 0, "a request went out without the cookie or token");
    assert!(*s.served.lock().unwrap() > before);
    let d = m.get(id).unwrap();
    assert_eq!(std::fs::read(d.file_path.unwrap()).unwrap(), expected(SEED, size));
}

/// A state file written by an older SDM, with the cookie in it, still resumes, and is
/// written again without it when SDM starts.
#[tokio::test(flavor = "multi_thread")]
async fn an_old_state_file_with_secrets_still_resumes_and_loses_them() {
    let size = 12 * MB;
    let s = cookie_server(size).await;
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("db.sqlite");
    let (id, sp);
    {
        let m = manager(&db, dir.path(), 3 * MB);
        id = m
            .add(AddRequest {
                url: format!("{}/secret.bin", s.base),
                headers: vec![("Cookie".into(), COOKIE.into()), ("Authorization".into(), TOKEN.into())],
                start: true,
                ..Default::default()
            })
            .unwrap()
            .id;
        wait_status(&m, id, Status::Downloading, 10).await;
        tokio::time::sleep(Duration::from_millis(1000)).await;
        m.pause(id).unwrap();
        wait_status(&m, id, Status::Paused, 10).await;
        sp = state_file(&m, id);
        m.shutdown().await;
    }
    // Make it look like an old one: the secrets written in plain text.
    let mut v: serde_json::Value = serde_json::from_slice(&std::fs::read(&sp).unwrap()).unwrap();
    v["headers"].as_array_mut().unwrap().push(serde_json::json!(["Cookie", COOKIE]));
    v["headers"].as_array_mut().unwrap().push(serde_json::json!(["Authorization", TOKEN]));
    std::fs::write(&sp, serde_json::to_vec_pretty(&v).unwrap()).unwrap();
    assert!(std::fs::read_to_string(&sp).unwrap().contains("cookie-secret"));

    let m = manager(&db, dir.path(), 0);
    assert_no_secrets(&std::fs::read_to_string(&sp).unwrap(), &["cookie-secret", "token-secret"]);
    m.resume(id).unwrap();
    wait_status(&m, id, Status::Completed, 60).await;
    assert_eq!(*s.refused.lock().unwrap(), 0);
    assert_eq!(std::fs::read(m.get(id).unwrap().file_path.unwrap()).unwrap(), expected(SEED, size));
}

#[tokio::test(flavor = "multi_thread")]
async fn an_ftp_password_stays_out_of_the_state_file() {
    let size = 8 * MB;
    let root = tempfile::tempdir().unwrap();
    std::fs::write(root.path().join("big.bin"), expected(SEED, size)).unwrap();
    let ftp = Unftp::start(root.path(), UnftpOptions { login: Some(("me".into(), "pw-secret-789".into())), tls: false }).await;
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("db.sqlite");
    let id;
    {
        let m = manager(&db, dir.path(), 2 * MB);
        id = m.add(AddRequest { url: ftp.url("big.bin", Some(("me", "pw-secret-789")), false), start: true, ..Default::default() }).unwrap().id;
        wait_status(&m, id, Status::Downloading, 10).await;
        tokio::time::sleep(Duration::from_millis(1200)).await;
        m.pause(id).unwrap();
        wait_status(&m, id, Status::Paused, 10).await;
        let d = m.get(id).unwrap();
        assert!(d.downloaded > 0 && d.downloaded < size, "{}", d.downloaded);
        let text = std::fs::read_to_string(state_file(&m, id)).unwrap();
        assert!(!text.contains("pw-secret") && !text.contains("me:"), "{text}");
        m.shutdown().await;
    }
    let m = manager(&db, dir.path(), 0);
    m.resume(id).unwrap();
    wait_status(&m, id, Status::Completed, 60).await;
    assert_eq!(std::fs::read(m.get(id).unwrap().file_path.unwrap()).unwrap(), expected(SEED, size));
}
