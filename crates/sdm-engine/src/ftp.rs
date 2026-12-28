//! FTP / FTPS downloads: segmented `REST` + `RETR`, passive mode, crash-safe resume.
//!
//! Only the transport differs from HTTP. The segment table and its work stealing
//! (`segment.rs`), the `.sdmpart` + `.sdmstate` files (`state.rs`), speed limiters,
//! [`Progress`] and the per-server connection permits are the same, so a paused FTP
//! download resumes byte-exact from the same files.
//!
//! - Every connection is its own control session (login, `TYPE I`, passive data). A
//!   segment is `REST <offset>` + `RETR`; the worker stops reading at the segment's end and
//!   aborts the transfer (`ABOR`), keeping the session for its next segment (or opening a
//!   new one when the server doesn't take the abort cleanly).
//! - The probe (`SIZE`, `MDTM`, a `REST` test) decides whether the file can be split and
//!   resumed. Without `REST` a download uses one connection and starts over after a pause.
//!   On resume, a different `SIZE` or `MDTM` means the file changed.
//! - Passive mode only: `EPSV` over IPv6, `PASV` over IPv4. Data connections always go to the
//!   control connection's address (the address in the `PASV` reply is ignored, as curl and
//!   FileZilla do: behind NAT it is often a private one, and following it allows FTP bounce).
//! - `ftp://user:pass@host/path` logs in with those credentials, otherwise anonymously.
//!   The path is relative to the login folder (RFC 1738); `ftp://host//abs/path` is absolute.
//! - `ftps://` asks for TLS with `AUTH TLS` (explicit FTPS) and protects the data connections
//!   too (`PROT P`); `ftps://host:990/` means implicit FTPS. Certificates are checked against
//!   the Windows certificate store, as for HTTPS.
//! - "421 too many connections" (or a 530 on an extra connection while others are logged in
//!   with the same account) lowers the connection count the way HTTP 429 does, and is
//!   reported in [`Progress::server_limit`].

use crate::download::{DownloadOptions, DownloadRequest, Job, Outcome, Phase, Progress};
use crate::error::{Error, Result};
use crate::probe::ProbeInfo;
use crate::segment::{Assignment, Segment, Table};
use crate::state::{PART_SUFFIX, STATE_VERSION, SavedState};
use crate::{fileio, filename};
use parking_lot::Mutex;
use percent_encoding::percent_decode_str;
use std::fs::File;
use std::future::Future;
use std::net::{IpAddr, SocketAddr};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};
use suppaftp::tokio::{AsyncRustlsConnector, AsyncRustlsFtpStream, AsyncRustlsStream, TransferStream};
use suppaftp::types::FileType;
use suppaftp::{FtpError, FtpResult, Mode, Status};
use tokio::io::AsyncReadExt;
use tokio::sync::watch;
use tokio::task::JoinSet;
use tokio_util::sync::CancellationToken;

type Ftp = AsyncRustlsFtpStream;
type Xfer = TransferStream<AsyncRustlsStream>;

/// Connections per FTP server unless the user or a site profile says otherwise: FTP servers
/// commonly allow only a few sessions per address.
pub const DEFAULT_PER_SERVER: usize = 4;

const CONNECT_TIMEOUT: Duration = Duration::from_secs(20);
const COMMAND_TIMEOUT: Duration = Duration::from_secs(30);
const ABORT_TIMEOUT: Duration = Duration::from_secs(5);
/// A data connection that sends nothing for this long is given up (and retried).
const DATA_TIMEOUT: Duration = Duration::from_secs(60);
const READ_BUF: usize = 64 * 1024;
/// Not an FTP reply code: the TLS handshake failed (permanent, like a bad certificate).
const TLS_FAILED: u16 = 534;

/// FTP-specific settings; everything else comes from [`DownloadOptions`].
#[derive(Debug, Clone, Default)]
pub struct FtpOptions {
    /// TLS settings for `ftps://`. `None`: the system's certificate store (shared session
    /// cache, so data connections resume the control connection's TLS session).
    pub tls: Option<Arc<rustls::ClientConfig>>,
    /// Bind every socket (control and data) to this local address, like
    /// [`crate::ClientConfig::local_address`] for HTTP (VPN adapter binding).
    pub local_address: Option<IpAddr>,
}

/// `ftp://` or `ftps://`.
pub fn is_ftp_url(url: &str) -> bool {
    url::Url::parse(url.trim()).is_ok_and(|u| matches!(u.scheme(), "ftp" | "ftps"))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Security {
    Plain,
    Explicit,
    Implicit,
}

#[derive(Debug, Clone)]
struct Target {
    host: String,
    port: u16,
    user: String,
    pass: String,
    path: String,
    security: Security,
}

fn parse_target(url: &str) -> Result<Target> {
    let bad = |m: String| Error::Ftp { code: 501, msg: m };
    let u = url::Url::parse(url.trim()).map_err(|e| bad(format!("not a valid FTP link: {e}")))?;
    let security = match u.scheme() {
        "ftp" => Security::Plain,
        "ftps" if u.port() == Some(990) => Security::Implicit,
        "ftps" => Security::Explicit,
        s => return Err(bad(format!("not an FTP link ({s}://)"))),
    };
    let host = u
        .host_str()
        .map(|h| h.trim_start_matches('[').trim_end_matches(']').to_string())
        .filter(|h| !h.is_empty())
        .ok_or_else(|| bad("the FTP link has no server name".into()))?;
    let port = u.port().unwrap_or(if security == Security::Implicit { 990 } else { 21 });
    let decode = |s: &str| percent_decode_str(s).decode_utf8_lossy().into_owned();
    let (user, pass) = if u.username().is_empty() {
        ("anonymous".to_string(), "sdm@".to_string())
    } else {
        (decode(u.username()), decode(u.password().unwrap_or("")))
    };
    // `;type=i` / `;type=a` (RFC 1738) is dropped: SDM always transfers in binary.
    let raw = u.path();
    let raw = raw.split(";type=").next().unwrap_or(raw);
    let path = decode(raw.strip_prefix('/').unwrap_or(raw));
    if [&user, &pass, &path].iter().any(|s| s.contains(['\r', '\n'])) {
        return Err(bad("the FTP link contains a line break".into()));
    }
    if path.is_empty() || path.ends_with('/') {
        return Err(Error::Ftp { code: 550, msg: "this FTP link points to a folder, not a file".into() });
    }
    Ok(Target { host, port, user, pass, path, security })
}

// ---------------------------------------------------------------------------------------
// Errors

/// The reply code (from the reply text: suppaftp maps codes it doesn't know to 0).
fn reply_code(r: &suppaftp::types::Response) -> u16 {
    r.body.get(..3).and_then(|c| std::str::from_utf8(c).ok()).and_then(|c| c.parse().ok()).unwrap_or(0)
}

/// The first line of a reply without its code.
fn reply_text(r: &suppaftp::types::Response) -> String {
    let s = String::from_utf8_lossy(&r.body);
    let line = s.lines().next().unwrap_or("").trim();
    line.get(4..).unwrap_or(line).trim().to_string()
}

fn ftp_error(e: FtpError) -> Error {
    match e {
        FtpError::ConnectionError(io) => Error::Ftp { code: 0, msg: format!("FTP connection failed: {io}") },
        FtpError::SecureError(s) => {
            Error::Ftp { code: TLS_FAILED, msg: format!("FTPS: the secure connection failed ({s})") }
        }
        FtpError::UnexpectedResponse(r) => {
            let (code, text) = (reply_code(&r), reply_text(&r));
            let msg = match code {
                421 => format!("the FTP server refused another connection ({code} {text})"),
                530 => format!("FTP login failed: the server did not accept the user name or password ({code} {text})"),
                550 => format!("not found on the FTP server, or no permission to read it ({code} {text})"),
                0 => return Error::Protocol(format!("unexpected FTP reply: {text}")),
                _ => format!("the FTP server refused: {code} {text}"),
            };
            Error::Ftp { code, msg }
        }
        FtpError::BadResponse => Error::Protocol("the FTP server sent an unreadable reply".into()),
        FtpError::InvalidAddress(e) => Error::Protocol(format!("the FTP server sent a bad passive address ({e})")),
        FtpError::DataConnectionAlreadyOpen => Error::Protocol("an FTP data connection is already open".into()),
    }
}

/// Name the file in "not found" errors.
fn on_path(e: Error, path: &str) -> Error {
    match e {
        Error::Ftp { code: 550, msg } => Error::Ftp { code: 550, msg: format!("{path}: {msg}") },
        e => e,
    }
}

/// A command with a deadline; a server that stops answering is a lost connection.
async fn timed<T>(f: impl Future<Output = FtpResult<T>>) -> FtpResult<T> {
    match tokio::time::timeout(COMMAND_TIMEOUT, f).await {
        Ok(r) => r,
        Err(_) => Err(FtpError::ConnectionError(std::io::Error::new(
            std::io::ErrorKind::TimedOut,
            "the server stopped answering",
        ))),
    }
}

// ---------------------------------------------------------------------------------------
// Sessions

fn default_tls() -> Result<Arc<rustls::ClientConfig>> {
    static CFG: OnceLock<std::result::Result<Arc<rustls::ClientConfig>, String>> = OnceLock::new();
    CFG.get_or_init(|| {
        use rustls_platform_verifier::BuilderVerifierExt;
        let provider = Arc::new(rustls::crypto::aws_lc_rs::default_provider());
        rustls::ClientConfig::builder_with_provider(provider)
            .with_safe_default_protocol_versions()
            .and_then(|b| b.with_platform_verifier())
            .map(|b| Arc::new(b.with_no_client_auth()))
            .map_err(|e| e.to_string())
    })
    .clone()
    .map_err(|e| Error::Ftp { code: TLS_FAILED, msg: format!("FTPS is unavailable: {e}") })
}

fn connector(o: &FtpOptions) -> Result<AsyncRustlsConnector> {
    let cfg = match &o.tls {
        Some(c) => c.clone(),
        None => default_tls()?,
    };
    Ok(AsyncRustlsConnector::from(tokio_rustls::TlsConnector::from(cfg)))
}

async fn tcp(addr: SocketAddr, local: Option<IpAddr>) -> std::io::Result<tokio::net::TcpStream> {
    let sock = if addr.is_ipv4() { tokio::net::TcpSocket::new_v4()? } else { tokio::net::TcpSocket::new_v6()? };
    if let Some(ip) = local {
        if ip.is_ipv4() != addr.is_ipv4() {
            return Err(std::io::Error::new(
                std::io::ErrorKind::AddrNotAvailable,
                "the chosen network adapter has no address of this kind",
            ));
        }
        sock.bind(SocketAddr::new(ip, 0))?;
    }
    let s = tokio::time::timeout(CONNECT_TIMEOUT, sock.connect(addr))
        .await
        .map_err(|_| std::io::Error::new(std::io::ErrorKind::TimedOut, "connection timed out"))??;
    let _ = s.set_nodelay(true);
    Ok(s)
}

/// Open a logged-in session in binary mode.
async fn connect(t: &Target, o: &FtpOptions) -> Result<Ftp> {
    let addrs: Vec<SocketAddr> = tokio::net::lookup_host((t.host.as_str(), t.port))
        .await
        .map_err(|e| Error::Ftp { code: 0, msg: format!("could not find FTP server {}: {e}", t.host) })?
        .collect();
    let mut last = None;
    let mut stream = None;
    for a in addrs {
        match tcp(a, o.local_address).await {
            Ok(s) => {
                stream = Some(s);
                break;
            }
            Err(e) => last = Some(e),
        }
    }
    let Some(stream) = stream else {
        let why = last.map(|e| e.to_string()).unwrap_or_else(|| "no address".into());
        return Err(Error::Ftp { code: 0, msg: format!("could not connect to FTP server {}: {why}", t.host) });
    };
    let v6 = stream.peer_addr().is_ok_and(|a| a.is_ipv6());
    let mut ftp = match t.security {
        Security::Implicit => {
            timed(Ftp::connect_secure_implicit_with_stream(stream, connector(o)?, &t.host)).await.map_err(ftp_error)?
        }
        _ => timed(Ftp::connect_with_stream(stream)).await.map_err(ftp_error)?,
    };
    let local = o.local_address;
    ftp = ftp.passive_stream_builder(move |addr| {
        Box::pin(async move { tcp(addr, local).await.map_err(FtpError::ConnectionError) })
    });
    if t.security == Security::Explicit {
        ftp = timed(ftp.into_secure(connector(o)?, &t.host)).await.map_err(|e| match e {
            FtpError::UnexpectedResponse(r) => Error::Ftp {
                code: TLS_FAILED,
                msg: format!(
                    "this FTP server does not offer FTPS ({} {}); use ftp:// to download without encryption",
                    reply_code(&r),
                    reply_text(&r)
                ),
            },
            e => ftp_error(e),
        })?;
    }
    ftp.set_passive_nat_workaround(true);
    ftp.set_mode(if v6 { Mode::ExtendedPassive } else { Mode::Passive });
    timed(ftp.login(&t.user, &t.pass)).await.map_err(ftp_error)?;
    timed(ftp.transfer_type(FileType::Binary)).await.map_err(ftp_error)?;
    Ok(ftp)
}

/// `SIZE`, or `None` when the server doesn't say (no `SIZE` command, or it refuses it).
async fn size_of(ftp: &mut Ftp, path: &str) -> Result<Option<u64>> {
    match timed(ftp.size(path)).await {
        Ok(n) => Ok(Some(n as u64)),
        Err(FtpError::UnexpectedResponse(_) | FtpError::BadResponse) => Ok(None),
        Err(e) => Err(ftp_error(e)),
    }
}

/// `MDTM` as the server wrote it (only compared for equality).
async fn mdtm_of(ftp: &mut Ftp, path: &str) -> Result<Option<String>> {
    match timed(ftp.custom_command(format!("MDTM {path}"), &[Status::File])).await {
        Ok(r) => Ok(Some(reply_text(&r)).filter(|s| !s.is_empty())),
        Err(FtpError::UnexpectedResponse(_) | FtpError::BadResponse) => Ok(None),
        Err(e) => Err(ftp_error(e)),
    }
}

enum Rest {
    Works,
    No,
    /// `REST` works but the session still has an offset pending: don't use it for `RETR`.
    WorksDirty,
}

/// Whether the server takes `REST <offset>` (the offset is reset afterwards).
async fn rest_test(ftp: &mut Ftp) -> Result<Rest> {
    match timed(ftp.custom_command("REST 1", &[Status::RequestFilePending])).await {
        Ok(_) => {}
        Err(FtpError::UnexpectedResponse(_) | FtpError::BadResponse) => return Ok(Rest::No),
        Err(e) => return Err(ftp_error(e)),
    }
    match timed(ftp.custom_command("REST 0", &[Status::RequestFilePending])).await {
        Ok(_) => Ok(Rest::Works),
        Err(FtpError::UnexpectedResponse(_) | FtpError::BadResponse) => Ok(Rest::WorksDirty),
        Err(e) => Err(ftp_error(e)),
    }
}

/// Learn name, size and resumability without downloading anything.
pub async fn probe(url: &str, fo: &FtpOptions) -> Result<ProbeInfo> {
    let t = parse_target(url)?;
    let mut ftp = connect(&t, fo).await?;
    let total = size_of(&mut ftp, &t.path).await?;
    let resumable = total.is_some_and(|n| n > 0) && !matches!(rest_test(&mut ftp).await?, Rest::No);
    let _ = tokio::time::timeout(Duration::from_secs(2), ftp.quit()).await;
    let u = url::Url::parse(url.trim()).map_err(|e| Error::Protocol(e.to_string()))?;
    Ok(ProbeInfo {
        final_url: url.to_string(),
        file_name: filename::resolve(None, None, &u, None),
        total,
        resumable,
        content_type: None,
    })
}

// ---------------------------------------------------------------------------------------
// The download

struct Ctx {
    target: Target,
    fopts: FtpOptions,
    total: Option<u64>,
    /// `REST` works and the size is known: several connections, resume where it stopped.
    splittable: bool,
    file: Arc<File>,
    table: Mutex<Table>,
    opts: DownloadOptions,
    stop: CancellationToken,
    fatal: Mutex<Option<Error>>,
    alive: AtomicUsize,
    /// Lowered when the server refuses extra connections.
    conn_cap: AtomicUsize,
    /// Connections the server accepted when it refused more (0 = it never did).
    server_limit: AtomicUsize,
}

impl Ctx {
    fn set_fatal(&self, e: Error) {
        let mut f = self.fatal.lock();
        if f.is_none() {
            tracing::warn!(error = %e, "FTP download failed");
            *f = Some(e);
        }
        self.stop.cancel();
    }
}

/// The session (and the transfer it already started) that the first worker continues.
type First = Option<(Ftp, Option<Xfer>)>;
type Prepared = (Arc<Ctx>, SavedState, First);

/// Run an `ftp://` / `ftps://` download to completion, pause (via `cancel`) or failure.
/// Same contract as [`crate::run`]: progress on `progress`, resume state saved on pause.
pub async fn run(
    job: Job,
    opts: DownloadOptions,
    fopts: FtpOptions,
    progress: watch::Sender<Progress>,
    cancel: CancellationToken,
) -> Result<Outcome> {
    let url = match &job {
        Job::New(r) => r.url.clone(),
        Job::Resume(s) => s.url.clone(),
    };
    let mut p = Progress::new(&url);
    progress.send_replace(p.clone());
    let given = match &job {
        Job::New(r) => r.checksum.as_deref(),
        Job::Resume(s) => s.checksum.as_deref(),
    };
    if let Err(e) = crate::checksum::parse_given(given) {
        p.phase = Phase::Failed;
        p.error = Some(e.to_string());
        progress.send_replace(p);
        return Err(e);
    }

    let mut first_permit = None;
    if let Some(sem) = &opts.host_permits {
        tokio::select! {
            r = sem.clone().acquire_owned() => first_permit = r.ok(),
            _ = cancel.cancelled() => {
                p.phase = Phase::Paused;
                progress.send_replace(p);
                return Err(Error::Cancelled);
            }
        }
    }
    let started = tokio::select! {
        r = prepare(job, &opts, &fopts, &cancel) => r,
        _ = cancel.cancelled() => Err(Error::Cancelled),
    };
    let (ctx, mut saved, first) = match started {
        Ok(v) => v,
        Err(e) => {
            p.phase = if matches!(e, Error::Cancelled) { Phase::Paused } else { Phase::Failed };
            p.error = (!matches!(e, Error::Cancelled)).then(|| e.to_string());
            progress.send_replace(p);
            return Err(e);
        }
    };
    p.file_name = saved.file_path.file_name().map(|n| n.to_string_lossy().into_owned());
    p.file_path = Some(saved.file_path.clone());
    p.state_path = Some(saved.state_path());
    p.total = ctx.total;
    p.resumable = ctx.splittable;
    p.downloaded = ctx.table.lock().total_written();
    p.phase = Phase::Downloading;
    progress.send_replace(p.clone());

    coordinate(&ctx, &mut saved, first, first_permit, &progress, &mut p).await;

    let fatal = ctx.fatal.lock().take();
    if let Some(e) = fatal {
        save_state(&ctx, &mut saved).await.ok();
        p.phase = Phase::Failed;
        p.error = Some(e.to_string());
        progress.send_replace(p);
        return Err(e);
    }
    if !ctx.table.lock().is_complete() {
        save_state(&ctx, &mut saved).await?;
        if cancel.is_cancelled() {
            p.phase = Phase::Paused;
            p.speed = 0.0;
            p.connections = 0;
            progress.send_replace(p);
            return Ok(Outcome::Paused { state: saved });
        }
        let e = Error::Protocol("all FTP connections failed".into());
        p.phase = Phase::Failed;
        p.error = Some(e.to_string());
        progress.send_replace(p);
        return Err(e);
    }
    finalize(&ctx, saved, &progress, p).await
}

/// Verify (if a checksum was given) and move the finished part file into place.
/// Mirrors the end of [`crate::run`].
async fn finalize(
    ctx: &Arc<Ctx>,
    saved: SavedState,
    progress: &watch::Sender<Progress>,
    mut p: Progress,
) -> Result<Outcome> {
    if let Some(exp) = crate::checksum::parse_given(saved.checksum.as_deref())? {
        p.phase = Phase::Verifying;
        progress.send_replace(p.clone());
        let file = ctx.file.clone();
        let part = saved.part_path.clone();
        let r = tokio::task::spawn_blocking(move || {
            file.sync_all().map_err(|e| e.to_string())?;
            crate::checksum::verify(&part, &exp)
        })
        .await
        .map_err(|e| Error::Io(std::io::Error::other(e)))?;
        if let Err(msg) = r {
            let _ = std::fs::remove_file(&saved.part_path);
            saved.remove();
            let e = Error::ChecksumMismatch(msg);
            p.phase = Phase::Failed;
            p.error = Some(e.to_string());
            p.state_path = None;
            progress.send_replace(p);
            return Err(e);
        }
    }
    p.phase = Phase::Finalizing;
    progress.send_replace(p.clone());
    let size = ctx.table.lock().total_written();
    let file = ctx.file.clone();
    let part = saved.part_path.clone();
    let mut dest = saved.file_path.clone();
    let final_path = tokio::task::spawn_blocking(move || -> std::io::Result<PathBuf> {
        file.sync_all()?;
        if file.metadata()?.len() != size {
            file.set_len(size)?;
        }
        drop(file);
        if dest.exists() {
            let dir = dest.parent().map(PathBuf::from).unwrap_or_default();
            let name = dest.file_name().unwrap_or_default().to_string_lossy().into_owned();
            dest = filename::unique_path(&dir, &name, PART_SUFFIX);
        }
        std::fs::rename(&part, &dest)?;
        Ok(dest)
    })
    .await
    .map_err(|e| Error::Io(std::io::Error::other(e)))??;
    saved.remove();

    p.phase = Phase::Completed;
    p.downloaded = size;
    p.total = Some(size);
    p.speed = 0.0;
    p.eta_secs = Some(0.0);
    p.connections = 0;
    p.file_name = final_path.file_name().map(|n| n.to_string_lossy().into_owned());
    p.file_path = Some(final_path.clone());
    p.state_path = None;
    p.segments = ctx.table.lock().views();
    progress.send_replace(p);
    Ok(Outcome::Completed { path: final_path, size })
}

fn check_space(opts: &DownloadOptions, path: &Path, remaining: u64) -> Result<()> {
    let need = remaining.saturating_add(opts.disk_margin);
    match (opts.free_space)(path) {
        Some(free) if free < need => Err(Error::DiskFull { need, free }),
        _ => Ok(()),
    }
}

fn new_ctx(
    target: Target,
    fopts: &FtpOptions,
    opts: &DownloadOptions,
    cancel: &CancellationToken,
    total: Option<u64>,
    file: File,
    table: Table,
) -> Arc<Ctx> {
    let splittable = table.splittable;
    Arc::new(Ctx {
        target,
        fopts: fopts.clone(),
        total,
        splittable,
        file: Arc::new(file),
        table: Mutex::new(table),
        opts: opts.clone(),
        stop: cancel.child_token(),
        fatal: Mutex::new(None),
        alive: AtomicUsize::new(0),
        conn_cap: AtomicUsize::new(if splittable { opts.max_connections.max(1) } else { 1 }),
        server_limit: AtomicUsize::new(0),
    })
}

async fn prepare(job: Job, opts: &DownloadOptions, fopts: &FtpOptions, cancel: &CancellationToken) -> Result<Prepared> {
    match job {
        Job::New(req) => prepare_new(req, opts, fopts, cancel).await,
        Job::Resume(saved) => prepare_resume(saved, opts, fopts, cancel).await,
    }
}

async fn prepare_new(
    req: DownloadRequest,
    opts: &DownloadOptions,
    fopts: &FtpOptions,
    cancel: &CancellationToken,
) -> Result<Prepared> {
    let t = parse_target(&req.url)?;
    let url = url::Url::parse(req.url.trim()).map_err(|e| Error::Protocol(e.to_string()))?;
    let mut ftp = connect(&t, fopts).await?;
    let total = size_of(&mut ftp, &t.path).await?;
    let mdtm = mdtm_of(&mut ftp, &t.path).await?;
    let rest = match total {
        Some(n) if n > 0 => rest_test(&mut ftp).await?,
        _ => Rest::No,
    };
    if matches!(rest, Rest::WorksDirty) {
        ftp = connect(&t, fopts).await?;
    }
    let splittable = total.is_some() && !matches!(rest, Rest::No);
    // Start the first transfer now: it proves the file is there and readable before
    // anything is created on disk, and the first worker continues it.
    let mut xfer = Some(timed(ftp.retr_as_stream(&t.path)).await.map_err(|e| on_path(ftp_error(e), &t.path))?);
    // Without SIZE, some servers answer RETR of a missing file with 150 and an empty
    // transfer: the first bytes, or the server's verdict on an empty one, settle it first.
    let mut total = total;
    let mut head = Vec::new();
    if total.is_none()
        && let Some(x) = xfer.as_mut()
    {
        head.resize(READ_BUF, 0);
        let n = timed(async { x.read(&mut head).await.map_err(FtpError::ConnectionError) })
            .await
            .map_err(ftp_error)?;
        head.truncate(n);
        if n == 0 {
            if let Some(x) = xfer.take() {
                timed(x.finish()).await.map_err(|e| on_path(ftp_error(e), &t.path))?;
            }
            total = Some(0);
        }
    }

    let name = filename::resolve(req.file_name.as_deref(), None, &url, None);
    if let Some(n) = total {
        check_space(opts, &req.dest_dir, n)?;
    }
    let dest_dir = req.dest_dir.clone();
    let (file_path, part_path, file) = tokio::task::spawn_blocking(move || {
        std::fs::create_dir_all(&dest_dir)?;
        loop {
            let fp = filename::unique_path(&dest_dir, &name, PART_SUFFIX);
            let pp = filename::with_suffix(&fp, PART_SUFFIX);
            match fileio::open_part_file(&pp, total, true) {
                Ok(f) => return Ok((fp, pp, f)),
                Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
                Err(e) => return Err(e),
            }
        }
    })
    .await
    .map_err(|e| Error::Io(std::io::Error::other(e)))??;

    if !head.is_empty() {
        fileio::write_all_at(&file, &head, 0)?;
    }
    let mut table = Table::new(
        vec![Segment::new(0, total.unwrap_or(u64::MAX), head.len() as u64)],
        splittable,
        opts.min_split_size,
    );
    let first = if total == Some(0) {
        table.segs.clear();
        if let Some(x) = xfer {
            let _ = timed(x.finish()).await;
        }
        None
    } else {
        Some((ftp, xfer))
    };
    let saved = SavedState {
        version: STATE_VERSION,
        url: req.url.clone(),
        final_url: req.url.clone(),
        headers: Vec::new(),
        file_path,
        part_path,
        total,
        etag: None,
        last_modified: mdtm,
        content_type: None,
        splittable,
        checksum: req.checksum.clone(),
        digest: None,
        segments: table.persistable(),
    };
    let ctx = new_ctx(t, fopts, opts, cancel, total, file, table);
    Ok((ctx, saved, first))
}

async fn prepare_resume(
    saved: SavedState,
    opts: &DownloadOptions,
    fopts: &FtpOptions,
    cancel: &CancellationToken,
) -> Result<Prepared> {
    let t = parse_target(&saved.url)?;
    if let Some(n) = saved.total {
        let left = if saved.splittable { n.saturating_sub(saved.downloaded()) } else { n };
        check_space(opts, &saved.part_path, left)?;
    }
    let mut ftp = connect(&t, fopts).await?;
    let size = size_of(&mut ftp, &t.path).await?;
    if let (Some(a), Some(b)) = (saved.total, size)
        && a != b
    {
        return Err(Error::FileChanged);
    }
    let mdtm = mdtm_of(&mut ftp, &t.path).await?;
    if let (Some(a), Some(b)) = (&saved.last_modified, &mdtm)
        && a != b
    {
        return Err(Error::FileChanged);
    }
    let part = saved.part_path.clone();
    let total = saved.total;
    let file = tokio::task::spawn_blocking(move || {
        let f = fileio::open_part_file(&part, None, false)?;
        if let Some(t) = total
            && f.metadata()?.len() != t
        {
            f.set_len(t)?;
        }
        Ok::<_, std::io::Error>(f)
    })
    .await
    .map_err(|e| Error::Io(std::io::Error::other(e)))?
    .map_err(|e| Error::State(format!("partial file unavailable: {e}")))?;
    // Without REST there is no way to continue mid-file: start over.
    let splittable = saved.splittable;
    let segs = saved
        .segments
        .iter()
        .map(|&(s, w, e)| Segment::new(s, e, if splittable { w } else { s }))
        .collect();
    let table = Table::new(segs, splittable, opts.min_split_size);
    let ctx = new_ctx(t, fopts, opts, cancel, total, file, table);
    Ok((ctx, saved, Some((ftp, None))))
}

async fn coordinate(
    ctx: &Arc<Ctx>,
    saved: &mut SavedState,
    first: First,
    mut first_permit: Option<tokio::sync::OwnedSemaphorePermit>,
    progress: &watch::Sender<Progress>,
    p: &mut Progress,
) {
    type Permit = Option<tokio::sync::OwnedSemaphorePermit>;
    let mut workers = JoinSet::new();
    let mut next_id: u32 = 0;
    let spawn = |workers: &mut JoinSet<()>, id: u32, conn: Option<Ftp>, first: Option<(Assignment, Xfer)>, permit: Permit| {
        let c = ctx.clone();
        c.alive.fetch_add(1, Ordering::SeqCst);
        workers.spawn(async move {
            let _permit = permit; // released when this connection's worker exits
            worker(c.clone(), id, conn, first).await;
            c.alive.fetch_sub(1, Ordering::SeqCst);
        });
    };
    let take_permit = |first_permit: &mut Permit| -> Option<Permit> {
        match &ctx.opts.host_permits {
            None => Some(None),
            Some(sem) => first_permit.take().or_else(|| sem.clone().try_acquire_owned().ok()).map(Some),
        }
    };

    if let Some((conn, xfer)) = first {
        let asg = xfer.map(|x| (ctx.table.lock().claim(0, next_id, &ctx.stop), x));
        let permit = take_permit(&mut first_permit).flatten();
        spawn(&mut workers, next_id, Some(conn), asg, permit);
        next_id += 1;
    }

    let start_downloaded = ctx.table.lock().total_received();
    let mut speed = 0.0f64;
    let mut last_tick = Instant::now();
    let mut last_save = Instant::now();
    let mut interval = tokio::time::interval(Duration::from_millis(250));
    interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);

    loop {
        tokio::select! {
            Some(_) = workers.join_next(), if !workers.is_empty() => {}
            _ = interval.tick() => {}
        }
        let now = Instant::now();
        let stopping = ctx.stop.is_cancelled();

        // FTP sessions are expensive and servers count them: open up to the cap, no ramp.
        if !stopping {
            let want = ctx.conn_cap.load(Ordering::Relaxed).max(1);
            let alive = ctx.alive.load(Ordering::SeqCst);
            if alive < want && ctx.table.lock().has_work_for_new_worker() {
                for _ in 0..(want - alive).min(2) {
                    let Some(permit) = take_permit(&mut first_permit) else { break };
                    spawn(&mut workers, next_id, None, None, permit);
                    next_id += 1;
                }
            }
        }

        if workers.is_empty() {
            let done = ctx.table.lock().is_complete();
            if done || stopping || ctx.fatal.lock().is_some() || !ctx.table.lock().has_work_for_new_worker() {
                break;
            }
            continue;
        }

        let dt = now.duration_since(last_tick).as_secs_f64();
        if dt >= 0.2 {
            last_tick = now;
            let (delta, active, views, received) = {
                let mut t = ctx.table.lock();
                let delta = t.tick(dt, now);
                t.evict_slow(now, ctx.opts.stall_timeout.as_secs_f64());
                (delta, t.active_count(), t.views(), t.total_received())
            };
            let inst = delta as f64 / dt;
            speed = if speed == 0.0 { inst } else { speed * 0.75 + inst * 0.25 };
            p.downloaded = received;
            p.speed = speed;
            p.connections = active;
            p.segments = views;
            p.server_limit = Some(ctx.server_limit.load(Ordering::Relaxed)).filter(|&n| n > 0);
            p.eta_secs = ctx.total.filter(|_| speed > 1.0).map(|t| t.saturating_sub(received) as f64 / speed);
            progress.send_replace(p.clone());

            if now.duration_since(last_save) >= ctx.opts.save_interval && received > start_downloaded {
                last_save = now;
                if let Err(e) = save_state(ctx, saved).await {
                    tracing::warn!(error = %e, "failed to save FTP resume state");
                }
            }
        }
    }
}

/// Snapshot -> fsync data -> atomically replace the state file.
async fn save_state(ctx: &Arc<Ctx>, saved: &mut SavedState) -> Result<()> {
    saved.segments = ctx.table.lock().persistable();
    let snapshot = saved.clone();
    let file = ctx.file.clone();
    tokio::task::spawn_blocking(move || -> Result<()> {
        file.sync_data()?;
        snapshot.save()
    })
    .await
    .map_err(|e| Error::Io(std::io::Error::other(e)))?
}

/// The server turned away this connection because of how many are open: 421, or a 530
/// for an account that other connections of this download are logged in with.
fn is_connection_limit(e: &Error) -> bool {
    matches!(e, Error::Ftp { code: 421 | 530, .. })
}

async fn worker(ctx: Arc<Ctx>, id: u32, mut conn: Option<Ftp>, mut first: Option<(Assignment, Xfer)>) {
    let mut failures = 0u32;
    loop {
        if ctx.stop.is_cancelled() {
            return; // dropping the session is enough when pausing
        }
        let (asg, xfer) = match first.take() {
            Some((a, x)) => (a, Some(x)),
            None => match ctx.table.lock().assign(id, &ctx.stop) {
                Some(a) => (a, None),
                None => break,
            },
        };
        let idx = asg.index;
        let r = transfer(&ctx, &asg, &mut conn, xfer).await;
        if let Err(e) = &r {
            tracing::debug!(worker = id, seg = idx, error = %e, "FTP segment ended with an error");
        }
        let advanced = {
            let mut t = ctx.table.lock();
            let advanced = t.segs[idx].written > asg.from;
            t.release(idx, id);
            advanced
        };
        if advanced {
            // Errors only count (and back off) while they come one after another.
            failures = 0;
        }
        match r {
            Ok(()) => failures = 0,
            Err(Error::Cancelled) => {
                if ctx.stop.is_cancelled() {
                    return;
                }
                // Evicted as slow/stalled: continue on a fresh session.
            }
            Err(e) if is_connection_limit(&e) && ctx.alive.load(Ordering::SeqCst) > 1 => {
                let alive = ctx.alive.load(Ordering::SeqCst);
                let cap = ctx.conn_cap.load(Ordering::Relaxed).min(alive - 1).max(1);
                ctx.conn_cap.store(cap, Ordering::Relaxed);
                ctx.server_limit.store(cap, Ordering::Relaxed);
                tracing::debug!(cap, "FTP server limits connections");
                return;
            }
            Err(e) if e.is_transient() && failures < ctx.opts.max_retries => {
                failures += 1;
                let backoff = Duration::from_millis(250 * 2u64.pow((failures - 1).min(7)));
                tracing::debug!(worker = id, error = %e, ?backoff, "FTP retrying");
                tokio::select! {
                    _ = tokio::time::sleep(backoff) => {}
                    _ = ctx.stop.cancelled() => return,
                }
            }
            Err(e) => {
                let alive = ctx.alive.load(Ordering::SeqCst);
                if e.is_transient() && alive > 1 {
                    let cap = ctx.conn_cap.load(Ordering::Relaxed);
                    ctx.conn_cap.store(cap.saturating_sub(1).max(1), Ordering::Relaxed);
                    return;
                }
                ctx.set_fatal(e);
                return;
            }
        }
    }
    if let Some(mut c) = conn {
        let _ = tokio::time::timeout(Duration::from_secs(2), c.quit()).await;
    }
}

/// `REST` + `RETR` on this worker's session (opening one if needed). A reused session that
/// turns out to be out of step gets one retry on a fresh one.
async fn open(ctx: &Ctx, conn: &mut Option<Ftp>, off: u64) -> Result<Xfer> {
    let path = ctx.target.path.as_str();
    let mut retried = false;
    loop {
        let reused = conn.is_some();
        let ftp = match conn {
            Some(c) => c,
            None => conn.insert(connect(&ctx.target, &ctx.fopts).await?),
        };
        let r = timed(async {
            if off > 0 {
                ftp.resume_transfer(off as usize).await?;
            }
            ftp.retr_as_stream(path).await
        })
        .await;
        match r {
            Ok(x) => return Ok(x),
            Err(e) => {
                *conn = None;
                let e = on_path(ftp_error(e), path);
                if !reused || retried || matches!(e, Error::Ftp { code: 550 | 530, .. }) {
                    return Err(e);
                }
                retried = true;
            }
        }
    }
}

/// Stream one assignment into the file, then close its data connection.
async fn transfer(ctx: &Arc<Ctx>, asg: &Assignment, conn: &mut Option<Ftp>, xfer: Option<Xfer>) -> Result<()> {
    let mut off = asg.from;
    if xfer.is_none() && !ctx.splittable && off != 0 {
        // No REST: a new transfer starts from the beginning.
        let mut t = ctx.table.lock();
        let s = &mut t.segs[asg.index];
        s.written = s.start;
        s.received = s.start;
        off = s.start;
    }
    let mut xfer = match xfer {
        Some(x) => x,
        None => {
            let r = tokio::select! {
                biased;
                _ = asg.evict.cancelled() => Err(Error::Cancelled),
                r = open(ctx, conn, off) => r,
            };
            match r {
                Ok(x) => x,
                Err(e) => {
                    *conn = None;
                    return Err(e);
                }
            }
        }
    };

    let mut buf = vec![0u8; READ_BUF];
    let mut pending: Vec<u8> = Vec::with_capacity(ctx.opts.flush_size);
    // Ok(true): the server ended the file; Ok(false): this segment is complete.
    let res: Result<bool> = async {
        loop {
            let want = {
                let t = ctx.table.lock();
                let s = &t.segs[asg.index];
                s.end.saturating_sub(s.received)
            };
            if want == 0 {
                return Ok(false);
            }
            let cap = want.min(READ_BUF as u64) as usize;
            let n = tokio::select! {
                biased;
                _ = asg.evict.cancelled() => return Err(Error::Cancelled),
                // Without REST a stalled transfer isn't evicted (it would start over), so
                // a data connection that goes silent must end on its own.
                r = tokio::time::timeout(DATA_TIMEOUT, xfer.read(&mut buf[..cap])) => match r {
                    Ok(r) => r.map_err(|e| Error::Ftp { code: 0, msg: format!("the FTP data connection failed: {e}") })?,
                    Err(_) => return Err(Error::Ftp { code: 0, msg: "the FTP data connection stalled".into() }),
                },
            };
            if n == 0 {
                let mut t = ctx.table.lock();
                let s = &mut t.segs[asg.index];
                if s.end == u64::MAX {
                    s.end = s.received; // unknown size: the end of the data is the end of the file
                    return Ok(true);
                }
                if s.received >= s.end {
                    return Ok(true);
                }
                return Err(Error::Ftp {
                    code: 0,
                    msg: "the FTP data connection closed before the end of the file".into(),
                });
            }
            crate::segment::throttle(&ctx.table, asg.index, &ctx.opts.limiters, n).await;
            let (take, done) = {
                let mut t = ctx.table.lock();
                let s = &mut t.segs[asg.index];
                let take = (s.end - s.received).min(n as u64) as usize;
                s.received += take as u64;
                (take, s.received >= s.end)
            };
            pending.extend_from_slice(&buf[..take]);
            if pending.len() >= ctx.opts.flush_size || done {
                flush(ctx, asg.index, &mut pending, &mut off).await?;
            }
            if done {
                return Ok(false);
            }
        }
    }
    .await;

    // Whatever was received is valid data; keep it even when stopping.
    let res = match (res, flush(ctx, asg.index, &mut pending, &mut off).await) {
        (Ok(_), Err(e)) => Err(e),
        (r, _) => r,
    };
    let at_file_end = |eof: bool| eof || ctx.total.is_some_and(|t| ctx.table.lock().segs[asg.index].end >= t);
    match &res {
        // The server is done sending: read its "226 transfer complete".
        Ok(eof) if at_file_end(*eof) => {
            if let Err(e) = timed(xfer.finish()).await {
                *conn = None;
                // Without a size, only the server's reply tells a whole file from a cut one.
                if ctx.total.is_none() {
                    ctx.table.lock().segs[asg.index].end = u64::MAX;
                    return Err(on_path(ftp_error(e), &ctx.target.path));
                }
            }
        }
        // Stopped at a segment boundary: abort the rest, keep the session if it stays in step.
        Ok(_) => {
            let kept = match conn.as_mut() {
                Some(c) => tokio::time::timeout(ABORT_TIMEOUT, c.abort(xfer)).await.is_ok_and(|r| r.is_ok()),
                None => false,
            };
            if !kept {
                *conn = None;
            }
        }
        Err(_) => {
            drop(xfer);
            *conn = None;
        }
    }
    res.map(|_| ())
}

async fn flush(ctx: &Arc<Ctx>, idx: usize, buf: &mut Vec<u8>, off: &mut u64) -> Result<()> {
    if buf.is_empty() {
        return Ok(());
    }
    let data = std::mem::take(buf);
    let n = data.len() as u64;
    let file = ctx.file.clone();
    let at = *off;
    let (r, data) = tokio::task::spawn_blocking(move || (fileio::write_all_at(&file, &data, at), data))
        .await
        .map_err(|e| Error::Io(std::io::Error::other(e)))?;
    // Reuse the buffer (and its allocation) for the next flush.
    *buf = data;
    buf.clear();
    r?;
    *off += n;
    ctx.table.lock().segs[idx].written += n;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn links() {
        let t = parse_target("ftp://ftp.example.com/pub/a%20b.iso").unwrap();
        assert_eq!((t.host.as_str(), t.port, t.path.as_str()), ("ftp.example.com", 21, "pub/a b.iso"));
        assert_eq!((t.user.as_str(), t.security), ("anonymous", Security::Plain));

        let t = parse_target("ftps://me:p%40ss@[::1]:2121//abs/f.bin;type=i").unwrap();
        assert_eq!((t.host.as_str(), t.port, t.path.as_str()), ("::1", 2121, "/abs/f.bin"));
        assert_eq!((t.user.as_str(), t.pass.as_str(), t.security), ("me", "p@ss", Security::Explicit));

        let t = parse_target("ftps://host:990/f").unwrap();
        assert_eq!((t.port, t.security), (990, Security::Implicit));

        assert!(matches!(parse_target("ftp://host/pub/"), Err(Error::Ftp { code: 550, .. })));
        assert!(parse_target("ftp://host/a%0D%0ADELE%20b").is_err());
        assert!(parse_target("http://host/a").is_err());
        assert!(is_ftp_url("FTP://host/x") && is_ftp_url("ftps://h/x") && !is_ftp_url("https://h/x"));
    }

    #[test]
    fn replies() {
        let r = |s: &str| FtpError::UnexpectedResponse(suppaftp::types::Response {
            status: Status::Unknown,
            body: s.as_bytes().to_vec(),
        });
        let e = ftp_error(r("530 Login incorrect.\r\n"));
        assert!(matches!(&e, Error::Ftp { code: 530, msg } if msg.starts_with("FTP login failed") && msg.contains("Login incorrect")));
        assert!(!e.is_transient());
        let e = on_path(ftp_error(r("550 No such file\r\n")), "pub/x");
        assert!(e.to_string().starts_with("pub/x: not found"), "{e}");
        let e = ftp_error(r("421 Too many connections\r\n"));
        assert!(e.is_transient() && is_connection_limit(&e));
        assert!(ftp_error(r("534 nope\r\n")).to_string().contains("534 nope"));
    }
}
