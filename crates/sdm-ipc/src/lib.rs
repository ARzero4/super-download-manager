//! Local IPC for SDM: newline-delimited JSON-RPC 2.0 over a per-user named pipe
//! (Windows) or Unix socket.
//!
//! - [`Client`] is used by the UI, CLI and browser host. It multiplexes concurrent calls and
//!   delivers server-pushed [`Event`]s after [`Client::subscribe`].
//! - [`serve`] runs the server side for any [`Handler`].

use sdm_proto::Event;
use sdm_proto::rpc::{self, Incoming, Request, Response};
use serde::de::DeserializeOwned;
use serde_json::Value;
use std::collections::HashMap;
use std::future::Future;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Mutex;
use tokio::io::{AsyncBufReadExt, AsyncRead, AsyncWrite, AsyncWriteExt, BufReader};
use tokio::sync::{broadcast, mpsc, oneshot};

/// Upper bound for one JSON line (protects against a misbehaving peer).
const MAX_LINE: usize = 16 * 1024 * 1024;

#[derive(Debug, thiserror::Error)]
pub enum IpcError {
    #[error("SDM service is not running")]
    NotRunning,
    #[error("connection to SDM service lost")]
    Disconnected,
    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),
    #[error("{message} (code {code})")]
    Rpc { code: i64, message: String },
    #[error("invalid response: {0}")]
    Decode(String),
}

// ---------------------------------------------------------------- transport

#[cfg(windows)]
mod transport {
    use std::io;
    use std::time::Duration;
    use tokio::net::windows::named_pipe::{ClientOptions, NamedPipeClient, NamedPipeServer, ServerOptions};

    pub type ClientStream = NamedPipeClient;
    pub type ServerStream = NamedPipeServer;

    const ERROR_PIPE_BUSY: i32 = 231;
    const ERROR_FILE_NOT_FOUND: i32 = 2;

    pub async fn connect(name: &str) -> io::Result<ClientStream> {
        for _ in 0..50 {
            match ClientOptions::new().open(name) {
                Ok(c) => return Ok(c),
                Err(e) if e.raw_os_error() == Some(ERROR_PIPE_BUSY) => {
                    tokio::time::sleep(Duration::from_millis(20)).await;
                }
                Err(e) if e.raw_os_error() == Some(ERROR_FILE_NOT_FOUND) => {
                    return Err(io::Error::new(io::ErrorKind::NotFound, "service not running"));
                }
                Err(e) => return Err(e),
            }
        }
        Err(io::Error::new(io::ErrorKind::TimedOut, "pipe busy"))
    }

    pub struct Listener {
        name: String,
        next: NamedPipeServer,
    }

    impl Listener {
        /// Fails with `AddrInUse`-like errors if another instance already owns the pipe.
        pub fn bind(name: &str) -> io::Result<Self> {
            let next = ServerOptions::new()
                .first_pipe_instance(true)
                .reject_remote_clients(true)
                .create(name)?;
            Ok(Self { name: name.to_string(), next })
        }

        pub async fn accept(&mut self) -> io::Result<ServerStream> {
            if let Err(e) = self.next.connect().await {
                // This instance may be unusable now (e.g. a client that went away
                // mid-connect): wait on a fresh one next time.
                if let Ok(fresh) = ServerOptions::new().reject_remote_clients(true).create(&self.name) {
                    self.next = fresh;
                }
                return Err(e);
            }
            // If this fails, `next` stays connected and the next call hands it out.
            let fresh = ServerOptions::new().reject_remote_clients(true).create(&self.name)?;
            Ok(std::mem::replace(&mut self.next, fresh))
        }
    }
}

#[cfg(unix)]
mod transport {
    use std::io;
    use tokio::net::{UnixListener, UnixStream};

    pub type ClientStream = UnixStream;
    pub type ServerStream = UnixStream;

    fn path(name: &str) -> std::path::PathBuf {
        let base = std::env::var("XDG_RUNTIME_DIR").unwrap_or_else(|_| "/tmp".into());
        let file = name.rsplit('\\').next().unwrap_or("sdm");
        std::path::Path::new(&base).join(format!("{file}.sock"))
    }

    pub async fn connect(name: &str) -> io::Result<ClientStream> {
        UnixStream::connect(path(name)).await
    }

    pub struct Listener(UnixListener);

    impl Listener {
        pub fn bind(name: &str) -> io::Result<Self> {
            let p = path(name);
            if std::os::unix::net::UnixStream::connect(&p).is_ok() {
                return Err(io::Error::new(io::ErrorKind::AddrInUse, "already running"));
            }
            let _ = std::fs::remove_file(&p);
            Ok(Self(UnixListener::bind(p)?))
        }

        pub async fn accept(&mut self) -> io::Result<ServerStream> {
            Ok(self.0.accept().await?.0)
        }
    }
}

pub use transport::Listener;

/// Read one newline-terminated line, bounded by `MAX_LINE`. Returns `None` on EOF.
async fn read_line<R: AsyncRead + Unpin>(r: &mut BufReader<R>, buf: &mut Vec<u8>) -> std::io::Result<Option<()>> {
    buf.clear();
    loop {
        let avail = r.fill_buf().await?;
        if avail.is_empty() {
            return Ok(if buf.is_empty() { None } else { Some(()) });
        }
        if let Some(i) = avail.iter().position(|&b| b == b'\n') {
            buf.extend_from_slice(&avail[..i]);
            r.consume(i + 1);
            return Ok(Some(()));
        }
        let n = avail.len();
        buf.extend_from_slice(avail);
        r.consume(n);
        if buf.len() > MAX_LINE {
            return Err(std::io::Error::new(std::io::ErrorKind::InvalidData, "line too long"));
        }
    }
}

// ---------------------------------------------------------------- client

/// Calls waiting for their response; `None` once the connection is gone (calls then fail
/// at once instead of waiting for an answer that can't come).
type Pending = Arc<Mutex<Option<HashMap<u64, oneshot::Sender<Response>>>>>;

/// Mark the connection closed and fail every outstanding call.
fn close(pending: &Pending) {
    pending.lock().unwrap().take();
}

#[derive(Clone)]
pub struct Client {
    out: mpsc::UnboundedSender<String>,
    pending: Pending,
    events: broadcast::Sender<Event>,
    next_id: Arc<AtomicU64>,
}

impl Client {
    /// Connect to the running service.
    pub async fn connect() -> Result<Client, IpcError> {
        Self::connect_to(&sdm_proto::pipe_name()).await
    }

    pub async fn connect_to(name: &str) -> Result<Client, IpcError> {
        let stream = transport::connect(name).await.map_err(|e| {
            if e.kind() == std::io::ErrorKind::NotFound { IpcError::NotRunning } else { IpcError::Io(e) }
        })?;
        let (rd, mut wr) = tokio::io::split(stream);
        let (out, mut out_rx) = mpsc::unbounded_channel::<String>();
        let pending: Pending = Arc::new(Mutex::new(Some(HashMap::new())));
        let (events, _) = broadcast::channel(256);

        {
            let pending = pending.clone();
            tokio::spawn(async move {
                while let Some(mut line) = out_rx.recv().await {
                    line.push('\n');
                    if wr.write_all(line.as_bytes()).await.is_err() {
                        // Requests can't reach the service any more.
                        close(&pending);
                        break;
                    }
                }
            });
        }
        {
            let pending = pending.clone();
            let events = events.clone();
            tokio::spawn(async move {
                let mut r = BufReader::new(rd);
                let mut buf = Vec::new();
                while let Ok(Some(())) = read_line(&mut r, &mut buf).await {
                    match serde_json::from_slice::<Incoming>(&buf) {
                        Ok(Incoming::Response(resp)) => {
                            let tx = resp.id.as_u64().and_then(|id| pending.lock().unwrap().as_mut()?.remove(&id));
                            if let Some(tx) = tx {
                                let _ = tx.send(resp);
                            }
                        }
                        Ok(Incoming::Notification(n)) if n.method == "event" => {
                            if let Ok(e) = serde_json::from_value::<Event>(n.params) {
                                let _ = events.send(e);
                            }
                        }
                        _ => tracing::debug!("ignoring unexpected IPC message"),
                    }
                }
                // Fail every outstanding call, and every later one.
                close(&pending);
            });
        }
        Ok(Client { out, pending, events, next_id: Arc::new(AtomicU64::new(1)) })
    }

    pub async fn call<T: DeserializeOwned>(&self, method: &str, params: Value) -> Result<T, IpcError> {
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let (tx, rx) = oneshot::channel();
        self.pending.lock().unwrap().as_mut().ok_or(IpcError::Disconnected)?.insert(id, tx);
        let line = serde_json::to_string(&Request::new(id, method, params)).expect("serialize");
        if self.out.send(line).is_err() {
            if let Some(p) = self.pending.lock().unwrap().as_mut() {
                p.remove(&id);
            }
            return Err(IpcError::Disconnected);
        }
        let resp = rx.await.map_err(|_| IpcError::Disconnected)?;
        if let Some(e) = resp.error {
            return Err(IpcError::Rpc { code: e.code, message: e.message });
        }
        serde_json::from_value(resp.result.unwrap_or(Value::Null)).map_err(|e| IpcError::Decode(e.to_string()))
    }

    /// Start receiving pushed events. Returns the receiver; call before the first event you need.
    pub async fn subscribe(&self) -> Result<broadcast::Receiver<Event>, IpcError> {
        let rx = self.events.subscribe();
        let _: Value = self.call("subscribe", Value::Null).await?;
        Ok(rx)
    }

    pub fn is_connected(&self) -> bool {
        !self.out.is_closed() && self.pending.lock().unwrap().is_some()
    }
}

/// Connect to the service, launching `sdm` from this executable's directory if it isn't
/// running yet (waits up to ~5 s for it to come up).
pub async fn connect_or_launch() -> Result<Client, IpcError> {
    match Client::connect().await {
        Ok(c) => return Ok(c),
        Err(IpcError::NotRunning) => {}
        Err(e) => return Err(e),
    }
    let exe = std::env::current_exe()
        .ok()
        .and_then(|p| p.parent().map(|d| d.join(if cfg!(windows) { "sdm.exe" } else { "sdm" })));
    if let Some(p) = exe.filter(|p| p.exists()) {
        let _ = std::process::Command::new(p).spawn();
    }
    for _ in 0..50 {
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        if let Ok(c) = Client::connect().await {
            return Ok(c);
        }
    }
    Err(IpcError::NotRunning)
}

// ---------------------------------------------------------------- server

pub type HandlerResult = Result<Value, (i64, String)>;

pub trait Handler: Send + Sync + 'static {
    fn handle(&self, method: String, params: Value) -> impl Future<Output = HandlerResult> + Send;
    fn events(&self) -> broadcast::Receiver<Event>;
}

/// Lines (responses and events) waiting to be written to one client. A client that falls
/// this far behind has stopped reading: it is disconnected (it reconnects and reloads)
/// instead of growing the queue without end. Normal bursts are far smaller.
const CLIENT_QUEUE: usize = 4096;

/// One outgoing line, `\n`-terminated; events are shared by every subscriber.
type Line = Arc<str>;

fn line<T: serde::Serialize>(v: &T) -> Line {
    let mut s = serde_json::to_string(v).expect("serialize");
    s.push('\n');
    s.into()
}

/// Accept clients forever on an already-bound listener. A failed accept is logged and
/// retried (pausing briefly when failures repeat): the service must keep its pipe.
pub async fn serve<H: Handler>(mut listener: Listener, handler: Arc<H>) -> std::io::Result<()> {
    // Serialize each event once for all subscribers.
    let (events, _) = broadcast::channel::<Line>(1024);
    {
        let mut ev = handler.events();
        let events = events.clone();
        tokio::spawn(async move {
            loop {
                match ev.recv().await {
                    Ok(e) => {
                        if events.receiver_count() > 0 {
                            let n = rpc::Notification { jsonrpc: "2.0".into(), method: "event".into(), params: serde_json::to_value(e).unwrap() };
                            let _ = events.send(line(&n));
                        }
                    }
                    Err(broadcast::error::RecvError::Lagged(_)) => continue,
                    Err(_) => break,
                }
            }
        });
    }
    let mut failures = 0u32;
    loop {
        let stream = match listener.accept().await {
            Ok(s) => {
                failures = 0;
                s
            }
            Err(e) => {
                failures += 1;
                tracing::warn!(error = %e, failures, "IPC accept failed");
                if failures > 1 {
                    let ms = 50u64 << (failures - 2).min(5);
                    tokio::time::sleep(std::time::Duration::from_millis(ms)).await;
                }
                continue;
            }
        };
        let h = handler.clone();
        let ev = events.clone();
        tokio::spawn(async move {
            if let Err(e) = connection(stream, h, ev).await {
                tracing::debug!(error = %e, "IPC client disconnected");
            }
        });
    }
}

async fn connection<S, H>(stream: S, handler: Arc<H>, events: broadcast::Sender<Line>) -> std::io::Result<()>
where
    S: AsyncRead + AsyncWrite + Send + 'static,
    H: Handler,
{
    let (rd, mut wr) = tokio::io::split(stream);
    let (out, mut out_rx) = mpsc::channel::<Line>(CLIENT_QUEUE);
    let writer = tokio::spawn(async move {
        while let Some(line) = out_rx.recv().await {
            if wr.write_all(line.as_bytes()).await.is_err() {
                break;
            }
        }
    });
    // Set when the client is too far behind on events.
    let overflow = Arc::new(tokio::sync::Notify::new());

    let mut subscriber: Option<tokio::task::JoinHandle<()>> = None;
    let mut r = BufReader::new(rd);
    let mut buf = Vec::new();
    let result = loop {
        let got = tokio::select! {
            r = read_line(&mut r, &mut buf) => r,
            _ = overflow.notified() => {
                tracing::warn!("IPC client stopped reading events; disconnecting it");
                writer.abort();
                if let Some(s) = subscriber.take() {
                    s.abort();
                }
                return Ok(());
            }
        };
        match got {
            Ok(Some(())) => {}
            Ok(None) => break Ok(()),
            Err(e) => break Err(e),
        }
        if buf.iter().all(u8::is_ascii_whitespace) {
            continue;
        }
        let req: Request = match serde_json::from_slice(&buf) {
            Ok(r) => r,
            Err(e) => {
                let _ = out.send(line(&rpc::err(Value::Null, rpc::PARSE_ERROR, e.to_string()))).await;
                continue;
            }
        };
        if req.method == "subscribe" {
            if subscriber.is_none() {
                let mut ev = events.subscribe();
                let out2 = out.clone();
                let overflow = overflow.clone();
                subscriber = Some(tokio::spawn(async move {
                    loop {
                        match ev.recv().await {
                            Ok(l) => match out2.try_send(l) {
                                Ok(()) => {}
                                Err(mpsc::error::TrySendError::Full(_)) => {
                                    overflow.notify_one();
                                    break;
                                }
                                Err(mpsc::error::TrySendError::Closed(_)) => break,
                            },
                            Err(broadcast::error::RecvError::Lagged(_)) => continue,
                            Err(_) => break,
                        }
                    }
                }));
            }
            if let Some(id) = req.id {
                let _ = out.send(line(&rpc::ok(id, Value::Bool(true)))).await;
            }
            continue;
        }
        let h = handler.clone();
        let out2 = out.clone();
        tokio::spawn(async move {
            let result = h.handle(req.method, req.params).await;
            if let Some(id) = req.id {
                let resp = match result {
                    Ok(v) => rpc::ok(id, v),
                    Err((code, msg)) => rpc::err(id, code, msg),
                };
                let _ = out2.send(line(&resp)).await;
            }
        });
    };
    // The client is gone: stop its event feed, then let pending replies drain.
    if let Some(s) = subscriber.take() {
        s.abort();
    }
    drop(out);
    let _ = writer.await;
    result
}

#[cfg(test)]
mod tests {
    use super::*;
    use sdm_proto::DownloadInfo;
    use serde_json::json;

    struct Echo(broadcast::Sender<Event>);

    impl Handler for Echo {
        async fn handle(&self, method: String, params: Value) -> HandlerResult {
            match method.as_str() {
                "echo" => Ok(params),
                "emit" => {
                    let _ = self.0.send(Event::Removed { id: params["id"].as_i64().unwrap() });
                    Ok(Value::Null)
                }
                "slow" => {
                    tokio::time::sleep(std::time::Duration::from_millis(200)).await;
                    Ok(json!("slow"))
                }
                _ => Err((rpc::METHOD_NOT_FOUND, format!("no method {method}"))),
            }
        }
        fn events(&self) -> broadcast::Receiver<Event> {
            self.0.subscribe()
        }
    }

    fn unique_name() -> String {
        format!(r"\\.\pipe\sdm-test-{}-{}", std::process::id(), rand_suffix())
    }

    /// Time plus a counter: tests run in parallel threads and two could read the same
    /// clock tick, and a second pipe with the same name can't be created.
    fn rand_suffix() -> u64 {
        use std::sync::atomic::{AtomicU64, Ordering};
        use std::time::{SystemTime, UNIX_EPOCH};
        static N: AtomicU64 = AtomicU64::new(0);
        (SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_nanos() as u64).wrapping_add(N.fetch_add(1, Ordering::Relaxed) << 48)
    }

    #[tokio::test]
    async fn calls_events_and_errors() {
        let name = unique_name();
        let listener = Listener::bind(&name).unwrap();
        // A second server on the same name must fail (single-instance detection).
        assert!(Listener::bind(&name).is_err());
        let (tx, _) = broadcast::channel(16);
        tokio::spawn(serve(listener, Arc::new(Echo(tx))));

        let c = Client::connect_to(&name).await.unwrap();
        // Concurrent calls resolve independently (slow one doesn't block the fast one).
        let c2 = c.clone();
        let slow = tokio::spawn(async move { c2.call::<String>("slow", Value::Null).await });
        let v: Value = c.call("echo", json!({"a": 1})).await.unwrap();
        assert_eq!(v, json!({"a": 1}));
        assert_eq!(slow.await.unwrap().unwrap(), "slow");

        let err = c.call::<Value>("nope", Value::Null).await.unwrap_err();
        assert!(matches!(err, IpcError::Rpc { code: rpc::METHOD_NOT_FOUND, .. }));

        let mut ev = c.subscribe().await.unwrap();
        let _: Value = c.call("emit", json!({"id": 42})).await.unwrap();
        let e = tokio::time::timeout(std::time::Duration::from_secs(2), ev.recv()).await.unwrap().unwrap();
        assert_eq!(e, Event::Removed { id: 42 });

        // A second client works independently.
        let c3 = Client::connect_to(&name).await.unwrap();
        let v: Value = c3.call("echo", json!([1, 2])).await.unwrap();
        assert_eq!(v, json!([1, 2]));
        let _ = std::marker::PhantomData::<DownloadInfo>;
    }

    /// Once the service side is gone, calls fail at once instead of waiting forever.
    #[tokio::test]
    async fn calls_fail_fast_after_the_connection_closes() {
        let name = unique_name();
        let mut listener = Listener::bind(&name).unwrap();
        tokio::spawn(async move {
            let s = listener.accept().await.unwrap_or_else(|e| panic!("accept: {e} ({:?})", e.raw_os_error()));
            tokio::time::sleep(std::time::Duration::from_millis(200)).await;
            drop(s);
            std::future::pending::<()>().await;
        });
        let c = Client::connect_to(&name).await.unwrap();
        let t = std::time::Duration::from_secs(5);
        // In flight when the connection drops.
        let r = tokio::time::timeout(t, c.call::<Value>("echo", Value::Null)).await.expect("call hung");
        assert!(matches!(r, Err(IpcError::Disconnected)), "{r:?}");
        // And every call after that.
        for _ in 0..3 {
            let r = tokio::time::timeout(t, c.call::<Value>("echo", Value::Null)).await.expect("call hung");
            assert!(matches!(r, Err(IpcError::Disconnected)), "{r:?}");
        }
        assert!(!c.is_connected());
        assert!(c.pending.lock().unwrap().is_none(), "nothing left waiting");
    }

    /// A subscriber that stops reading is disconnected instead of queueing events without
    /// end; one that reads gets through a normal burst.
    #[tokio::test]
    async fn a_client_that_stops_reading_is_dropped() {
        use tokio::io::AsyncReadExt;
        let name = unique_name();
        let listener = Listener::bind(&name).unwrap();
        let (tx, _) = broadcast::channel(8192);
        tokio::spawn(serve(listener, Arc::new(Echo(tx.clone()))));

        let good = Client::connect_to(&name).await.unwrap();
        let mut good_ev = good.subscribe().await.unwrap();
        for i in 0..500 {
            let _ = tx.send(Event::Removed { id: i });
        }
        let first = tokio::time::timeout(std::time::Duration::from_secs(5), good_ev.recv()).await.unwrap();
        assert!(first.is_ok() || matches!(first, Err(broadcast::error::RecvError::Lagged(_))));
        let v: Value = good.call("echo", json!("still here")).await.unwrap();
        assert_eq!(v, json!("still here"));
        drop((good, good_ev));

        let mut stuck = transport::connect(&name).await.unwrap();
        stuck.write_all(serde_json::to_string(&Request::new(1, "subscribe", Value::Null)).unwrap().as_bytes()).await.unwrap();
        stuck.write_all(b"
").await.unwrap();
        tokio::time::sleep(std::time::Duration::from_millis(200)).await;
        for round in 0..60 {
            for i in 0..500 {
                let _ = tx.send(Event::Removed { id: round * 500 + i });
            }
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }
        // The server hung up: reading reaches the end instead of waiting for more.
        let mut sink = vec![0u8; 1 << 16];
        let eof = tokio::time::timeout(std::time::Duration::from_secs(10), async {
            loop {
                match stuck.read(&mut sink).await {
                    Ok(0) | Err(_) => break,
                    Ok(_) => {}
                }
            }
        })
        .await;
        assert!(eof.is_ok(), "the stuck client was never disconnected");

        // The service carries on.
        let c = Client::connect_to(&name).await.unwrap();
        let v: Value = c.call("echo", json!(1)).await.unwrap();
        assert_eq!(v, json!(1));
    }

    #[tokio::test]
    async fn not_running() {
        let r = Client::connect_to(&unique_name()).await;
        assert!(matches!(r, Err(IpcError::NotRunning)));
    }
}
