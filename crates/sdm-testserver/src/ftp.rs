//! FTP servers for the FTP engine tests (feature `ftp`).
//!
//! - [`Unftp`]: a real, independent FTP/FTPS server (`libunftp` over a folder), optionally
//!   with a user name and password and explicit FTPS on a self-signed certificate.
//! - [`Quirky`]: a small FTP server of our own that misbehaves on demand: no `REST`, no
//!   `SIZE`, "421 too many connections" past a limit. It serves in-memory files and counts
//!   what it was asked for.

use parking_lot::Mutex;
use std::collections::HashMap;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::{TcpListener, TcpStream};
use tokio::task::JoinHandle;

// ---------------------------------------------------------------------------------------
// libunftp

#[derive(Debug, Clone, Default)]
pub struct UnftpOptions {
    /// Required user name and password; `None` lets anyone in (anonymous).
    pub login: Option<(String, String)>,
    /// Offer explicit FTPS (`AUTH TLS`) with a self-signed certificate for `localhost` /
    /// `127.0.0.1` (see [`Unftp::cert_der`]).
    pub tls: bool,
}

/// A libunftp server serving `root` on 127.0.0.1. Stops when dropped.
pub struct Unftp {
    pub addr: SocketAddr,
    /// The server certificate (DER) when TLS is on: trust it in the client.
    pub cert_der: Option<Vec<u8>>,
    /// Control connections accepted so far.
    pub connections: Arc<AtomicUsize>,
    task: JoinHandle<()>,
    _certs: Option<TempDir>,
}

impl Drop for Unftp {
    fn drop(&mut self) {
        self.task.abort();
    }
}

#[derive(Debug)]
struct FixedLogin(String, String);

#[async_trait::async_trait]
impl unftp_core::auth::Authenticator for FixedLogin {
    async fn authenticate(
        &self,
        username: &str,
        creds: &unftp_core::auth::Credentials,
    ) -> Result<unftp_core::auth::Principal, unftp_core::auth::AuthenticationError> {
        if username != self.0 {
            return Err(unftp_core::auth::AuthenticationError::BadUser);
        }
        if creds.password.as_deref() != Some(self.1.as_str()) {
            return Err(unftp_core::auth::AuthenticationError::BadPassword);
        }
        Ok(unftp_core::auth::Principal { username: username.to_string() })
    }
}

/// A folder removed on drop (for the certificate files libunftp loads).
struct TempDir(PathBuf);

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

impl Unftp {
    pub async fn start(root: &Path, opts: UnftpOptions) -> Unftp {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let (certs, cert_der) = if opts.tls {
            let ck = rcgen::generate_simple_self_signed(vec!["localhost".to_string(), "127.0.0.1".to_string()]).unwrap();
            let dir = std::env::temp_dir().join(format!("sdm-ftp-certs-{}-{}", std::process::id(), addr.port()));
            std::fs::create_dir_all(&dir).unwrap();
            std::fs::write(dir.join("cert.pem"), ck.cert.pem()).unwrap();
            std::fs::write(dir.join("key.pem"), ck.signing_key.serialize_pem()).unwrap();
            (Some(TempDir(dir)), Some(ck.cert.der().to_vec()))
        } else {
            (None, None)
        };
        let root = root.to_path_buf();
        let cert_dir = certs.as_ref().map(|d| d.0.clone());
        let connections = Arc::new(AtomicUsize::new(0));
        let count = connections.clone();
        let task = tokio::spawn(async move {
            loop {
                let Ok((stream, _)) = listener.accept().await else { return };
                count.fetch_add(1, Ordering::SeqCst);
                // One server value per control connection (`service` consumes it).
                let r = root.clone();
                let storage = Box::new(move || unftp_sbe_fs::Filesystem::new(r.clone()).unwrap());
                let mut b = match &opts.login {
                    Some((u, p)) => libunftp::ServerBuilder::with_authenticator(storage, Arc::new(FixedLogin(u.clone(), p.clone()))),
                    None => libunftp::ServerBuilder::new(storage),
                };
                b = b.greeting("SDM zoo (libunftp)").passive_ports(50000..=60000);
                if let Some(d) = &cert_dir {
                    b = b.ftps(d.join("cert.pem"), d.join("key.pem"));
                }
                let server = b.build().unwrap();
                tokio::spawn(async move {
                    let _ = server.service(stream).await;
                });
            }
        });
        Unftp { addr, cert_der, connections, task, _certs: certs }
    }

    /// `ftp://[user:pass@]127.0.0.1:port/path` (or `ftps://`).
    pub fn url(&self, path: &str, login: Option<(&str, &str)>, tls: bool) -> String {
        let scheme = if tls { "ftps" } else { "ftp" };
        let auth = login.map(|(u, p)| format!("{u}:{p}@")).unwrap_or_default();
        format!("{scheme}://{auth}127.0.0.1:{}/{}", self.addr.port(), path.trim_start_matches('/'))
    }
}

// ---------------------------------------------------------------------------------------
// Our own misbehaving server

#[derive(Debug, Clone, Default)]
pub struct QuirkyOptions {
    /// Answer `REST` with 502 (old or minimal servers).
    pub no_rest: bool,
    /// Answer `SIZE` with 502.
    pub no_size: bool,
    /// Greet connections beyond this many open ones with "421 Too many connections".
    pub max_conns: Option<usize>,
    /// Required password for any user name; `None` = anyone.
    pub password: Option<String>,
}

#[derive(Debug, Default)]
pub struct QuirkyStats {
    /// Control connections currently open / the most at once / turned away with 421.
    pub open: AtomicUsize,
    pub peak: AtomicUsize,
    pub refused: AtomicUsize,
    /// `RETR` commands, the offsets they started at, and data bytes sent in all.
    pub retrs: AtomicUsize,
    pub offsets: Mutex<Vec<u64>>,
    pub bytes_sent: AtomicU64,
}

pub struct Quirky {
    pub addr: SocketAddr,
    pub stats: Arc<QuirkyStats>,
    task: JoinHandle<()>,
}

impl Drop for Quirky {
    fn drop(&mut self) {
        self.task.abort();
    }
}

impl Quirky {
    pub async fn start(files: HashMap<String, Vec<u8>>, opts: QuirkyOptions) -> Quirky {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let stats = Arc::new(QuirkyStats::default());
        let files = Arc::new(files);
        let st = stats.clone();
        let task = tokio::spawn(async move {
            loop {
                let Ok((stream, _)) = listener.accept().await else { return };
                let (files, opts, st) = (files.clone(), opts.clone(), st.clone());
                tokio::spawn(async move {
                    let n = st.open.fetch_add(1, Ordering::SeqCst) + 1;
                    let _ = session(stream, n, &files, &opts, &st).await;
                    st.open.fetch_sub(1, Ordering::SeqCst);
                });
            }
        });
        Quirky { addr, stats, task }
    }

    pub fn url(&self, path: &str) -> String {
        format!("ftp://127.0.0.1:{}/{}", self.addr.port(), path.trim_start_matches('/'))
    }
}

type Writer = Arc<tokio::sync::Mutex<tokio::net::tcp::OwnedWriteHalf>>;

async fn reply(w: &Writer, line: &str) -> std::io::Result<()> {
    w.lock().await.write_all(format!("{line}\r\n").as_bytes()).await
}

async fn session(
    stream: TcpStream,
    open_now: usize,
    files: &HashMap<String, Vec<u8>>,
    opts: &QuirkyOptions,
    st: &Arc<QuirkyStats>,
) -> std::io::Result<()> {
    let (r, w) = stream.into_split();
    let w: Writer = Arc::new(tokio::sync::Mutex::new(w));
    if opts.max_conns.is_some_and(|m| open_now > m) {
        st.refused.fetch_add(1, Ordering::SeqCst);
        return reply(&w, "421 Too many connections from this IP").await;
    }
    st.peak.fetch_max(open_now, Ordering::SeqCst);
    reply(&w, "220 SDM quirky zoo").await?;
    let mut lines = BufReader::new(r).lines();
    let mut logged_in = false;
    let mut rest: u64 = 0;
    let mut passive: Option<TcpListener> = None;
    let mut transfer: Option<JoinHandle<()>> = None;
    while let Some(line) = lines.next_line().await? {
        let (cmd, arg) = match line.split_once(' ') {
            Some((c, a)) => (c.to_ascii_uppercase(), a.to_string()),
            None => (line.trim().to_ascii_uppercase(), String::new()),
        };
        match cmd.as_str() {
            "USER" => reply(&w, "331 Password required").await?,
            "PASS" => {
                if opts.password.as_ref().is_some_and(|p| *p != arg) {
                    reply(&w, "530 Login incorrect.").await?;
                } else {
                    logged_in = true;
                    reply(&w, "230 Logged in").await?;
                }
            }
            "QUIT" => {
                reply(&w, "221 Bye").await?;
                return Ok(());
            }
            "NOOP" => reply(&w, "200 OK").await?,
            _ if !logged_in => reply(&w, "530 Please log in").await?,
            "TYPE" => reply(&w, "200 Type set").await?,
            "SIZE" if opts.no_size => reply(&w, "502 Command not implemented").await?,
            "SIZE" => match files.get(arg.trim_start_matches('/')) {
                Some(f) => reply(&w, &format!("213 {}", f.len())).await?,
                None => reply(&w, "550 No such file").await?,
            },
            "REST" if opts.no_rest => reply(&w, "502 Command not implemented").await?,
            "REST" => match arg.trim().parse::<u64>() {
                Ok(n) => {
                    rest = n;
                    reply(&w, &format!("350 Restarting at {n}")).await?;
                }
                Err(_) => reply(&w, "501 Bad offset").await?,
            },
            "PASV" | "EPSV" => {
                let l = TcpListener::bind("127.0.0.1:0").await?;
                let p = l.local_addr()?.port();
                passive = Some(l);
                if cmd == "PASV" {
                    reply(&w, &format!("227 Entering Passive Mode (127,0,0,1,{},{})", p >> 8, p & 0xff)).await?;
                } else {
                    reply(&w, &format!("229 Entering Extended Passive Mode (|||{p}|)")).await?;
                }
            }
            "RETR" => {
                let Some(data) = files.get(arg.trim_start_matches('/')).cloned() else {
                    rest = 0;
                    reply(&w, "550 No such file").await?;
                    continue;
                };
                let Some(l) = passive.take() else {
                    reply(&w, "425 Use PASV first").await?;
                    continue;
                };
                let from = std::mem::take(&mut rest).min(data.len() as u64);
                st.retrs.fetch_add(1, Ordering::SeqCst);
                st.offsets.lock().push(from);
                reply(&w, "150 Opening BINARY mode data connection").await?;
                let (w2, st2) = (w.clone(), st.clone());
                transfer = Some(tokio::spawn(async move {
                    let Ok((mut d, _)) = l.accept().await else { return };
                    let mut ok = true;
                    for chunk in data[from as usize..].chunks(16 * 1024) {
                        if d.write_all(chunk).await.is_err() {
                            ok = false;
                            break;
                        }
                        st2.bytes_sent.fetch_add(chunk.len() as u64, Ordering::SeqCst);
                    }
                    let _ = d.shutdown().await;
                    let line = if ok { "226 Transfer complete" } else { "426 Connection closed; transfer aborted" };
                    let _ = reply(&w2, line).await;
                }));
            }
            "ABOR" => match transfer.take() {
                Some(t) if !t.is_finished() => {
                    t.abort();
                    let _ = t.await;
                    reply(&w, "426 Transfer aborted").await?;
                    reply(&w, "226 Abort successful").await?;
                }
                _ => reply(&w, "226 No transfer to abort").await?,
            },
            _ => reply(&w, "502 Command not implemented").await?,
        }
    }
    Ok(())
}
