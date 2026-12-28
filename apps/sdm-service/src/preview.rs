//! "Watch while downloading": streams a download that is still running (or finished) to
//! a player over a private local address, `http://127.0.0.1:<port>/<secret>/<id>/<name>`.
//!
//! Only bytes already on disk are sent. A request for bytes that aren't there yet waits
//! for them (up to a minute), so a player simply buffers. The partial file is opened for
//! reading only, so it never blocks the download or its finishing rename.

use bytes::Bytes;
use http_body_util::Full;
use hyper::body::Incoming;
use hyper::header::{self, HeaderValue};
use hyper::{Method, Request, Response, StatusCode};
use hyper_util::rt::TokioIo;
use sdm_core::Manager;
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::{Duration, Instant};

/// Most bytes sent per answer; players ask for the next range themselves.
const CHUNK: u64 = 4 << 20;
/// How long a request waits for bytes that aren't downloaded yet.
const WAIT: Duration = Duration::from_secs(60);

pub struct Preview {
    addr: tokio::sync::OnceCell<SocketAddr>,
    secret: String,
}

impl Default for Preview {
    fn default() -> Self {
        let mut b = [0u8; 16];
        let _ = getrandom::fill(&mut b);
        Self { addr: tokio::sync::OnceCell::new(), secret: b.iter().map(|x| format!("{x:02x}")).collect() }
    }
}

impl Preview {
    /// The address that streams download `id` (starts the local server on first use).
    pub async fn url(&self, m: Arc<Manager>, id: i64, name: &str) -> std::io::Result<String> {
        let secret = self.secret.clone();
        let addr = self
            .addr
            .get_or_try_init(|| async move {
                let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
                let addr = listener.local_addr()?;
                tokio::spawn(serve(listener, m, secret));
                Ok::<_, std::io::Error>(addr)
            })
            .await?;
        // Percent-encoded UTF-8, so players see the real name and extension.
        let name: String = name.bytes().map(|b| if b.is_ascii_alphanumeric() || b"._-".contains(&b) { (b as char).to_string() } else { format!("%{b:02X}") }).collect();
        Ok(format!("http://{addr}/{}/{id}/{}", self.secret, if name.is_empty() { "video".into() } else { name }))
    }
}

async fn serve(listener: tokio::net::TcpListener, m: Arc<Manager>, secret: String) {
    loop {
        let stream = match listener.accept().await {
            Ok((s, _)) => s,
            Err(_) => {
                // E.g. out of sockets or handles: retrying at once would spin a core.
                tokio::time::sleep(std::time::Duration::from_millis(100)).await;
                continue;
            }
        };
        let (m, secret) = (m.clone(), secret.clone());
        tokio::spawn(async move {
            let svc = hyper::service::service_fn(move |req: Request<Incoming>| {
                let (m, secret) = (m.clone(), secret.clone());
                async move { Ok::<_, std::convert::Infallible>(handle(req, &m, &secret).await) }
            });
            let _ = hyper::server::conn::http1::Builder::new().serve_connection(TokioIo::new(stream), svc).await;
        });
    }
}

fn status(code: StatusCode, msg: &str) -> Response<Full<Bytes>> {
    let mut r = Response::new(Full::new(Bytes::from(msg.to_string())));
    *r.status_mut() = code;
    r
}

fn same(a: &str, b: &str) -> bool {
    a.len() == b.len() && a.bytes().zip(b.bytes()).fold(0u8, |acc, (x, y)| acc | (x ^ y)) == 0
}

/// `bytes=a-` / `bytes=a-b` → (a, b + 1). Other forms (suffix, several ranges) → None.
pub fn parse_range(v: &str) -> Option<(u64, Option<u64>)> {
    let r = v.trim().strip_prefix("bytes=")?;
    if r.contains(',') {
        return None;
    }
    let (a, b) = r.split_once('-')?;
    let a: u64 = a.trim().parse().ok()?;
    let b = match b.trim() {
        "" => None,
        b => Some(b.parse::<u64>().ok()?.checked_add(1)?),
    };
    Some((a, b))
}

pub fn content_type(name: &str) -> &'static str {
    match name.rsplit_once('.').map(|(_, e)| e.to_ascii_lowercase()).as_deref() {
        Some("mp4" | "m4v") => "video/mp4",
        Some("webm") => "video/webm",
        Some("mkv") => "video/x-matroska",
        Some("mov") => "video/quicktime",
        Some("avi") => "video/x-msvideo",
        Some("ts") => "video/mp2t",
        Some("mp3") => "audio/mpeg",
        Some("m4a") => "audio/mp4",
        Some("ogg" | "oga" | "opus") => "audio/ogg",
        Some("wav") => "audio/wav",
        Some("flac") => "audio/flac",
        _ => "application/octet-stream",
    }
}

async fn handle(req: Request<Incoming>, m: &Manager, secret: &str) -> Response<Full<Bytes>> {
    if req.method() != Method::GET && req.method() != Method::HEAD {
        return status(StatusCode::METHOD_NOT_ALLOWED, "");
    }
    let parts: Vec<&str> = req.uri().path().split('/').collect();
    let (Some(s), Some(id)) = (parts.get(1), parts.get(2).and_then(|i| i.parse::<i64>().ok())) else {
        return status(StatusCode::NOT_FOUND, "");
    };
    if !same(s, secret) {
        return status(StatusCode::NOT_FOUND, "");
    }
    let range = req.headers().get(header::RANGE).and_then(|v| v.to_str().ok()).and_then(parse_range);
    let start = range.map_or(0, |r| r.0);
    let deadline = Instant::now() + WAIT;
    // Wait until the asked-for byte is on disk.
    let (src, until) = loop {
        let src = match m.preview_source_any(id).await {
            Ok(s) => s,
            // Just switched to "watch" (restarting), queued, or not started yet: wait.
            Err(e) if Instant::now() < deadline && (e.to_string().contains("not started") || e.to_string().contains("isn't running")) => {
                tokio::time::sleep(Duration::from_millis(300)).await;
                continue;
            }
            Err(e) => return status(StatusCode::NOT_FOUND, &e.to_string()),
        };
        if let Some(&(_, to)) = src.readable.iter().find(|(a, b)| *a <= start && start < *b) {
            break (src, to);
        }
        if Instant::now() >= deadline {
            return status(StatusCode::SERVICE_UNAVAILABLE, "not downloaded yet");
        }
        tokio::time::sleep(Duration::from_millis(300)).await;
    };
    let path = src.path.clone();
    let total = match src.total {
        Some(t) => t,
        None => match tokio::fs::metadata(&path).await {
            Ok(md) if src.complete => md.len(),
            _ => return status(StatusCode::SERVICE_UNAVAILABLE, "size unknown"),
        },
    };
    if start >= total {
        let mut r = status(StatusCode::RANGE_NOT_SATISFIABLE, "");
        r.headers_mut().insert(header::CONTENT_RANGE, HeaderValue::from_str(&format!("bytes */{total}")).unwrap());
        return r;
    }
    let want_end = range.and_then(|r| r.1).unwrap_or(total).min(total);
    let end = want_end.min(until).min(total).min(start + CHUNK).max(start + 1);
    let body = if req.method() == Method::HEAD {
        Bytes::new()
    } else {
        let read = tokio::task::spawn_blocking(move || -> std::io::Result<Vec<u8>> {
            use std::io::{Read, Seek, SeekFrom};
            let mut f = std::fs::File::open(&path)?;
            f.seek(SeekFrom::Start(start))?;
            let mut buf = vec![0u8; (end - start) as usize];
            f.read_exact(&mut buf)?;
            Ok(buf)
        })
        .await;
        match read {
            Ok(Ok(b)) => Bytes::from(b),
            _ => return status(StatusCode::INTERNAL_SERVER_ERROR, "could not read the file"),
        }
    };
    let mut r = Response::new(Full::new(body));
    *r.status_mut() = StatusCode::PARTIAL_CONTENT;
    let h = r.headers_mut();
    h.insert(header::CONTENT_TYPE, HeaderValue::from_static(content_type(&src.name)));
    h.insert(header::ACCEPT_RANGES, HeaderValue::from_static("bytes"));
    h.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    h.insert(header::CONTENT_RANGE, HeaderValue::from_str(&format!("bytes {start}-{}/{total}", end - 1)).unwrap());
    h.insert(header::CONTENT_LENGTH, HeaderValue::from(end - start));
    r
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ranges_and_types() {
        assert_eq!(parse_range("bytes=0-"), Some((0, None)));
        assert_eq!(parse_range("bytes=100-199"), Some((100, Some(200))));
        assert_eq!(parse_range("bytes=-500"), None, "suffix ranges aren't used by players here");
        assert_eq!(parse_range("bytes=0-1,5-6"), None);
        assert_eq!(content_type("Talk.MP4"), "video/mp4");
        assert_eq!(content_type("x.mkv"), "video/x-matroska");
        assert_eq!(content_type("x"), "application/octet-stream");
        assert!(same("abc", "abc") && !same("abc", "abd") && !same("abc", "ab"));
    }

    /// A download switched to "watch" streams its start while it still runs, and a byte
    /// that isn't there yet is waited for, not refused.
    #[tokio::test(flavor = "multi_thread")]
    async fn streams_a_running_download() {
        use sdm_proto::{AddRequest, Settings, Status};
        let s = sdm_testserver::Server::start().await;
        let dir = tempfile::tempdir().unwrap();
        let m = Manager::new(sdm_core::Store::open(&dir.path().join("db.sqlite")).unwrap()).unwrap();
        m.set_settings(Settings { download_dir: dir.path().to_string_lossy().into_owned(), use_category_folders: false, ..Settings::default() }).unwrap();
        m.start();
        let size = 6u64 << 20;
        let d = m.add(AddRequest { url: s.url(&format!("/f/{size}?cd=clip.mp4&throttle=700000")), start: true, ..Default::default() }).unwrap();
        m.watch(d.id).unwrap();
        let p = Preview::default();
        let url = p.url(m.clone(), d.id, "clip.mp4").await.unwrap();
        assert!(url.starts_with("http://127.0.0.1:") && url.ends_with("/clip.mp4"), "{url}");
        let client = reqwest::Client::new();
        let r = client.get(&url).header("Range", "bytes=0-99999").send().await.unwrap();
        assert_eq!(r.status(), 206);
        assert_eq!(r.headers()["content-type"], "video/mp4");
        assert!(r.headers()["content-range"].to_str().unwrap().starts_with("bytes 0-"), "{:?}", r.headers());
        let body = r.bytes().await.unwrap();
        let want = sdm_testserver::expected(s.seed(), size);
        assert!(!body.is_empty() && body[..] == want[..body.len()], "the start, byte-exact");
        assert_ne!(m.get(d.id).unwrap().status, Status::Completed, "while it still downloads");
        // A byte further on: answered once it's there.
        let r = client.get(&url).header("Range", "bytes=2000000-2000099").send().await.unwrap();
        assert_eq!(r.status(), 206);
        assert_eq!(&r.bytes().await.unwrap()[..], &want[2_000_000..2_000_100]);
        // A wrong secret finds nothing.
        let mut parts: Vec<&str> = url.split('/').collect();
        parts[3] = "00000000000000000000000000000000";
        let bad = parts.join("/");
        assert_eq!(client.get(&bad).send().await.unwrap().status(), 404);
    }
}
