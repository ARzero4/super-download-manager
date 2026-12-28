use thiserror::Error;

#[derive(Debug, Error)]
pub enum Error {
    #[error("network error: {}", root_cause(.0))]
    Network(#[from] reqwest::Error),

    #[error("server returned HTTP {0}")]
    HttpStatus(u16),

    #[error("link expired or access denied (HTTP {0}); refresh the link to continue")]
    LinkExpired(u16),

    /// The server answered with a bot check (Cloudflare `cf-mitigated: challenge`) that only
    /// a real browser can pass. SDM does not try to get around it.
    #[error("the site wants a browser check before it hands out the file (HTTP {0}); open the link in your browser and start the download there, SDM takes it over")]
    BrowserCheck(u16),

    /// The server sent a web page where a file (by its name) was expected: usually a
    /// download page with a button in front of the real file.
    #[error("this link opens a web page, not the file; open it in your browser and click Download, SDM takes it over")]
    WebPage,

    /// The server asks for a user name and password (HTTP 401).
    #[error("{}", if *.wrong { "the site didn't accept the user name or password; sign in again".to_string() } else { match .realm { Some(r) if !r.is_empty() => format!("this site asks you to sign in (\"{r}\")"), _ => "this site asks you to sign in".to_string() } })]
    AuthRequired { realm: Option<String>, wrong: bool },

    /// The server only offers a sign-in SDM can't do (e.g. Windows NTLM / Negotiate).
    #[error("the site wants {0} sign-in, which SDM can't do yet")]
    AuthUnsupported(String),

    #[error("the file on the server changed since the download started")]
    FileChanged,

    #[error("invalid server response: {0}")]
    Protocol(String),

    #[error("connection stalled")]
    Stalled,

    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),

    #[error("download state is invalid: {0}")]
    State(String),

    #[error("this stream is protected by DRM ({0}); Super Download Manager does not download DRM-protected content")]
    Drm(String),

    #[error("{0}")]
    Tool(String),

    #[error("integrity check failed: {0}")]
    ChecksumMismatch(String),

    #[error("not enough disk space: {} needed, {} free", human(*.need), human(*.free))]
    DiskFull { need: u64, free: u64 },

    #[error("cancelled")]
    Cancelled,

    /// An FTP server's refusal (`code` is its reply code) or, with `code` 0, a lost or
    /// failed FTP connection. `msg` is the whole message shown to the user.
    #[error("{msg}")]
    Ftp { code: u16, msg: String },
}

impl Error {
    /// Out of disk space, either detected up front or reported by the OS on write.
    pub fn is_disk_full(&self) -> bool {
        match self {
            Error::DiskFull { .. } => true,
            // ERROR_HANDLE_DISK_FULL (39) / ERROR_DISK_FULL (112) on Windows, ENOSPC (28) elsewhere.
            Error::Io(e) => {
                e.kind() == std::io::ErrorKind::StorageFull
                    || matches!(e.raw_os_error(), Some(39 | 112)) && cfg!(windows)
                    || e.raw_os_error() == Some(28) && cfg!(unix)
            }
            _ => false,
        }
    }

    /// Windows says the drive, network share or path isn't there or isn't ready (USB drive
    /// unplugged, NAS asleep, share gone). The caller checks the drive itself before
    /// treating it as "wait for the drive": a plain missing folder has the same code.
    pub fn is_drive_missing(&self) -> bool {
        match self {
            // PATH_NOT_FOUND 3, INVALID_DRIVE 15, NOT_READY 21, BAD_NETPATH 53,
            // DEV_NOT_EXIST 55, NETNAME_DELETED 64, BAD_NET_NAME 67, DEVICE_NOT_CONNECTED 1167.
            Error::Io(e) => cfg!(windows) && matches!(e.raw_os_error(), Some(3 | 15 | 21 | 53 | 55 | 64 | 67 | 1167)),
            _ => false,
        }
    }

    /// The link itself is the problem (expired, refused, a page or a browser check): a
    /// fresh link from the browser, for the same file, lets the download continue.
    pub fn needs_new_link(&self) -> bool {
        matches!(self, Error::LinkExpired(_) | Error::BrowserCheck(_) | Error::WebPage)
    }

    /// Whether retrying the same request could plausibly succeed.
    pub fn is_transient(&self) -> bool {
        match self {
            Error::Network(_) | Error::Stalled => true,
            Error::Protocol(_) => true, // e.g. connection closed early
            Error::HttpStatus(s) => *s == 408 || *s == 425 || *s == 429 || *s >= 500,
            // FTP 4xx replies are "transient negative completion" (421 = too many connections).
            Error::Ftp { code, .. } => *code == 0 || (400..500).contains(code),
            Error::Io(e) => matches!(
                e.kind(),
                std::io::ErrorKind::Interrupted | std::io::ErrorKind::TimedOut
            ),
            _ => false,
        }
    }
}

pub type Result<T, E = Error> = std::result::Result<T, E>;

/// reqwest's top-level message ("error sending request for url ...") hides the useful
/// part; report the innermost causes instead, e.g. "connection refused".
fn root_cause(e: &reqwest::Error) -> String {
    let mut msgs: Vec<String> = Vec::new();
    let mut cur: Option<&dyn std::error::Error> = std::error::Error::source(e);
    while let Some(c) = cur {
        let m = c.to_string();
        if !m.is_empty() && !msgs.iter().any(|x| x.contains(&m)) {
            msgs.push(m);
        }
        cur = c.source();
    }
    let detail = msgs.last().cloned();
    let kind = if e.is_timeout() {
        "timed out"
    } else if e.is_connect() {
        "could not connect"
    } else if e.is_redirect() {
        "too many redirects"
    } else if e.is_body() || e.is_decode() {
        "connection interrupted"
    } else {
        "request failed"
    };
    match detail {
        Some(d) => format!("{kind} ({d})"),
        None => kind.to_string(),
    }
}

fn human(n: u64) -> String {
    const UNITS: [&str; 5] = ["B", "KB", "MB", "GB", "TB"];
    let mut v = n as f64;
    let mut i = 0;
    while v >= 1024.0 && i < UNITS.len() - 1 {
        v /= 1024.0;
        i += 1;
    }
    if i == 0 { format!("{n} B") } else { format!("{v:.1} {}", UNITS[i]) }
}
