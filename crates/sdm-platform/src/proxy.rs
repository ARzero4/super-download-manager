//! Proxy lookup per URL, the way Windows does it: the user's PAC script or automatic
//! detection (WPAD), else the manual proxy and its bypass list; or a given PAC script.
//! Uses WinHTTP (reqwest's system-proxy support only reads the manual proxy).
//!
//! Lookups are cached per (scheme, host) for five minutes and never hold a download for
//! more than a few seconds. A slow or failed PAC lookup falls back to the last answer
//! that worked for that host, else "direct" (logged); failures are only cached briefly,
//! so traffic doesn't bypass the user's proxy for long. Parallel lookups for the same
//! host share one WinHTTP call.

#![cfg_attr(not(windows), allow(dead_code))]

pub use sdm_proto::proxy::ProxyDecision;

/// How long a lookup is reused.
pub const CACHE_TTL: std::time::Duration = std::time::Duration::from_secs(300);
/// Longest a caller waits for WinHTTP (PAC download, auto-detection, script).
pub const LOOKUP_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(5);
/// How long the fallback after a failed lookup is reused before trying again.
pub const FAILURE_TTL: std::time::Duration = std::time::Duration::from_secs(5);

/// The proxy for `url`. `pac`: `None` = follow the Windows settings; `Some(script_url)` =
/// that PAC script (`Some("")` = automatic detection only). Never blocks longer than
/// [`LOOKUP_TIMEOUT`]. Off Windows: always direct.
#[cfg(not(windows))]
pub fn resolve(_url: &str, _pac: Option<&str>) -> ProxyDecision {
    ProxyDecision::Direct
}

#[cfg(windows)]
pub fn resolve(url: &str, pac: Option<&str>) -> ProxyDecision {
    let Some(target) = Target::parse(url) else { return ProxyDecision::Direct };
    let key = (pac.map(str::to_string), target.scheme.clone(), target.authority.clone());
    if let Some(d) = cache::get(&key) {
        return d;
    }
    // One WinHTTP lookup per key at a time; later callers wait for the same answer.
    let (pending, first) = cache::pending(&key);
    if first {
        let pac_owned = pac.map(str::to_string);
        let (k2, p2) = (key.clone(), pending.clone());
        let spawned = std::thread::Builder::new().name("sdm-proxy-lookup".into()).spawn(move || {
            let (d, ok) = lookup(&target, pac_owned.as_deref());
            // Stored even if the caller gave up waiting: the next download gets it.
            let d = cache::finish(&k2, d, ok);
            p2.set(d);
        });
        if spawned.is_err() {
            cache::abandon(&key);
            return cache::fallback(&key);
        }
    }
    match pending.wait(LOOKUP_TIMEOUT) {
        Some(d) => d,
        None => {
            tracing::warn!(host = %key.2, "proxy lookup timed out; using the last known answer or a direct connection for now");
            cache::fallback(&key)
        }
    }
}

/// One lookup, uncached (runs on a worker thread). `false` with the answer: the PAC
/// script failed and the answer is only a fallback.
#[cfg(windows)]
fn lookup(t: &Target, pac: Option<&str>) -> (ProxyDecision, bool) {
    let url = t.lookup_url();
    if let Some(pac) = pac {
        let script = Some(pac).filter(|p| !p.trim().is_empty());
        return match win::proxy_for_url(&url, &t.scheme, script, script.is_none()) {
            Ok(d) => (d, true),
            Err(e) => {
                tracing::warn!(host = %t.authority, pac = %pac, error = %e, "PAC lookup failed");
                (ProxyDecision::Direct, false)
            }
        };
    }
    let ie = win::ie_config();
    let detect = ie.auto_detect && !cache::wpad_failed_recently();
    let mut ok = true;
    if ie.pac_url.is_some() || detect {
        match win::proxy_for_url(&url, &t.scheme, ie.pac_url.as_deref(), detect) {
            Ok(d) => return (d, true),
            Err(e) if ie.pac_url.is_none() && e.code() == win::AUTODETECTION_FAILED => {
                // The usual case at home ("Automatically detect settings" is on by default).
                tracing::debug!("no WPAD proxy found");
                cache::wpad_failed();
            }
            Err(e) => {
                tracing::warn!(host = %t.authority, pac = ?ie.pac_url, error = %e, "Windows PAC lookup failed; using the manual proxy or none");
                ok = false;
            }
        }
    }
    (manual(&ie, t), ok)
}

/// Windows' proxy settings for the current user (Internet Options / Settings > Proxy).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct IeConfig {
    /// "Automatically detect settings" (WPAD).
    pub auto_detect: bool,
    /// "Use setup script" address.
    pub pac_url: Option<String>,
    /// Manual proxy: `host:port` or `http=h:p;https=h:p;socks=h:p`.
    pub proxy: Option<String>,
    /// Manual proxy exceptions, `;`-separated, `*` wildcards, `<local>`.
    pub bypass: Option<String>,
}

/// Read the current user's Windows proxy settings (empty elsewhere).
pub fn windows_settings() -> IeConfig {
    #[cfg(windows)]
    {
        win::ie_config()
    }
    #[cfg(not(windows))]
    {
        IeConfig::default()
    }
}

/// The manual part of Windows' settings for `t`.
fn manual(ie: &IeConfig, t: &Target) -> ProxyDecision {
    match ie.proxy.as_deref() {
        Some(list) if !bypassed(ie.bypass.as_deref().unwrap_or(""), &t.host) => parse_proxy_list(list, &t.scheme),
        _ => ProxyDecision::Direct,
    }
}

/// The host of a request URL and what the cache keys on.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Target {
    scheme: String,
    /// `host[:port]`, lower case, without user info.
    authority: String,
    host: String,
}

impl Target {
    fn parse(url: &str) -> Option<Target> {
        let (scheme, rest) = url.trim().split_once("://")?;
        let scheme = scheme.to_ascii_lowercase();
        if scheme != "http" && scheme != "https" {
            return None;
        }
        let end = rest.find(['/', '?', '#']).unwrap_or(rest.len());
        let auth = &rest[..end];
        let auth = auth.rsplit_once('@').map_or(auth, |(_, h)| h).to_ascii_lowercase();
        let host = if auth.starts_with('[') {
            auth[..=auth.find(']')?].to_string()
        } else {
            auth.split(':').next().unwrap_or_default().to_string()
        };
        if host.is_empty() {
            return None;
        }
        Some(Target { scheme, authority: auth, host })
    }

    /// What the PAC script sees (no path: the result is shared by the whole host).
    fn lookup_url(&self) -> String {
        format!("{}://{}/", self.scheme, self.authority)
    }
}

/// Parse a PAC result (`PROXY a:1; SOCKS b:2; DIRECT`) or a WinHTTP / Windows proxy list
/// (`a:1;b:2`, `http=a:1;https=b:2;socks=c:3`) into proxy URLs reqwest accepts, in order,
/// for a request with `scheme`. Entries after `DIRECT` are dropped (SDM doesn't fail over);
/// junk entries are skipped. SOCKS / SOCKS4 mean SOCKS v4, as in browsers.
pub fn parse_proxy_list(list: &str, scheme: &str) -> ProxyDecision {
    let mut out = Vec::new();
    // Windows "socks=" entries apply when there is no proxy for the scheme.
    let mut socks = Vec::new();
    for item in list.split([';', ',', '\n']).map(str::trim).filter(|s| !s.is_empty()) {
        if item.eq_ignore_ascii_case("DIRECT") {
            break;
        }
        let (kw, addr) = match item.split_once(char::is_whitespace) {
            Some((k, a)) => (k.to_ascii_uppercase(), a.trim()),
            None => (String::new(), item),
        };
        let url = match kw.as_str() {
            "PROXY" | "HTTP" => proxy_url("http", addr),
            "HTTPS" => proxy_url("https", addr),
            "SOCKS" | "SOCKS4" => proxy_url("socks4", addr),
            "SOCKS5" => proxy_url("socks5h", addr),
            "" => match addr.split_once('=') {
                Some((k, a)) if k.trim().eq_ignore_ascii_case(scheme) => proxy_url("http", a.trim()),
                Some((k, a)) if k.trim().eq_ignore_ascii_case("socks") => {
                    socks.extend(proxy_url("socks4", a.trim()));
                    continue;
                }
                Some(_) => continue, // another scheme's proxy
                None if ["PROXY", "HTTP", "HTTPS", "SOCKS", "SOCKS4", "SOCKS5"].iter().any(|k| addr.eq_ignore_ascii_case(k)) => None,
                None => proxy_url("http", addr),
            },
            _ => None,
        };
        match url {
            Some(u) => out.push(u),
            None => tracing::debug!(entry = item, "ignoring a proxy entry"),
        }
    }
    out.extend(socks);
    if out.is_empty() { ProxyDecision::Direct } else { ProxyDecision::Proxies(out) }
}

/// `addr` (`host[:port]` or a proxy URL) as a proxy URL with `scheme`.
fn proxy_url(scheme: &str, addr: &str) -> Option<String> {
    if let Some((s, rest)) = addr.split_once("://") {
        let s = s.to_ascii_lowercase();
        if !matches!(s.as_str(), "http" | "https" | "socks4" | "socks4a" | "socks5" | "socks5h") {
            return None;
        }
        return host_port(rest.trim_end_matches('/')).map(|hp| format!("{s}://{hp}"));
    }
    host_port(addr).map(|hp| format!("{scheme}://{hp}"))
}

/// Check `host[:port]` (IPv6 in brackets).
fn host_port(a: &str) -> Option<String> {
    let (host, port) = if let Some(r) = a.strip_prefix('[') {
        let (h, rest) = r.split_once(']')?;
        if h.is_empty() || !h.chars().all(|c| c.is_ascii_hexdigit() || c == ':' || c == '.') {
            return None;
        }
        (format!("[{h}]"), if rest.is_empty() { None } else { Some(rest.strip_prefix(':')?) })
    } else {
        let (h, p) = a.rsplit_once(':').map_or((a, None), |(h, p)| (h, Some(p)));
        if h.is_empty() || !h.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '.' | '_')) {
            return None;
        }
        (h.to_string(), p)
    };
    match port {
        None => Some(host),
        Some(p) => match p.parse::<u16>() {
            Ok(n) if n > 0 => Some(format!("{host}:{n}")),
            _ => None,
        },
    }
}

/// Whether `host` is in Windows' proxy exceptions (`*.corp.com; 10.*; <local>`). Loopback
/// always is.
fn bypassed(list: &str, host: &str) -> bool {
    let host = host.to_ascii_lowercase();
    // 127.0.0.0/8 as an address only: "127.example.com" is a normal host name.
    if host == "localhost" || host.parse::<std::net::Ipv4Addr>().is_ok_and(|ip| ip.is_loopback()) || host == "[::1]" {
        return true;
    }
    list.split([';', ',', ' ', '\t', '\n']).map(str::trim).filter(|p| !p.is_empty()).any(|p| {
        if p.eq_ignore_ascii_case("<local>") {
            return !host.contains('.') && !host.starts_with('[');
        }
        let p = p.split_once("://").map_or(p, |(_, r)| r).to_ascii_lowercase();
        // Drop a ":port" (not part of an IPv6 address).
        let p = match p.rsplit_once(':') {
            Some((h, port)) if !h.is_empty() && !h.contains(':') && port.chars().all(|c| c.is_ascii_digit()) => h.to_string(),
            _ => p,
        };
        glob(&p, &host)
    })
}

/// `*` matches any run of characters.
fn glob(pat: &str, s: &str) -> bool {
    let (p, s) = (pat.as_bytes(), s.as_bytes());
    let (mut i, mut j, mut star, mut mark) = (0, 0, None, 0);
    while j < s.len() {
        if i < p.len() && p[i] != b'*' && p[i] == s[j] {
            i += 1;
            j += 1;
        } else if i < p.len() && p[i] == b'*' {
            star = Some(i);
            mark = j;
            i += 1;
        } else if let Some(st) = star {
            i = st + 1;
            mark += 1;
            j = mark;
        } else {
            return false;
        }
    }
    p[i..].iter().all(|&c| c == b'*')
}

#[cfg(windows)]
mod cache {
    use super::ProxyDecision;
    use std::collections::HashMap;
    use std::sync::{Arc, Condvar, Mutex, OnceLock};
    use std::time::{Duration, Instant};

    /// (PAC script or None = Windows settings, scheme, host[:port]).
    pub type Key = (Option<String>, String, String);
    type Map = HashMap<Key, (Instant, ProxyDecision)>;

    fn map() -> &'static Mutex<Map> {
        static M: OnceLock<Mutex<Map>> = OnceLock::new();
        M.get_or_init(Default::default)
    }

    pub fn get(k: &Key) -> Option<ProxyDecision> {
        let m = map().lock().unwrap_or_else(|e| e.into_inner());
        m.get(k).filter(|(until, _)| Instant::now() < *until).map(|(_, d)| d.clone())
    }

    /// Store `d` for `ttl`.
    pub fn put(k: Key, d: ProxyDecision, ttl: Duration) {
        let mut m = map().lock().unwrap_or_else(|e| e.into_inner());
        let now = Instant::now();
        if m.len() > 4096 {
            m.retain(|_, (until, _)| now < *until);
        }
        m.insert(k, (now + ttl, d));
    }

    /// How long a last good answer stays usable as the fallback.
    const GOOD_FOR: Duration = Duration::from_secs(24 * 3600);

    /// The last answer from a lookup that worked, per key.
    fn good() -> &'static Mutex<HashMap<Key, (Instant, ProxyDecision)>> {
        static G: OnceLock<Mutex<HashMap<Key, (Instant, ProxyDecision)>>> = OnceLock::new();
        G.get_or_init(Default::default)
    }

    /// What to use when no lookup answer is available: the last good one, else direct.
    pub fn fallback(k: &Key) -> ProxyDecision {
        let g = good().lock().unwrap_or_else(|e| e.into_inner());
        g.get(k).filter(|(at, _)| at.elapsed() < GOOD_FOR).map_or(ProxyDecision::Direct, |(_, d)| d.clone())
    }

    /// Record a lookup's answer (`ok` = false: the PAC script failed) and return the one
    /// to use. A good answer is cached for the full time and remembered as the fallback;
    /// after a failure the fallback is used and cached only briefly.
    pub fn finish(k: &Key, d: ProxyDecision, ok: bool) -> ProxyDecision {
        if ok {
            let mut g = good().lock().unwrap_or_else(|e| e.into_inner());
            if g.len() > 4096 {
                g.retain(|_, (at, _)| at.elapsed() < GOOD_FOR);
            }
            g.insert(k.clone(), (Instant::now(), d.clone()));
            drop(g);
            put(k.clone(), d.clone(), super::CACHE_TTL);
            return d;
        }
        let has_good = good().lock().unwrap_or_else(|e| e.into_inner()).get(k).is_some_and(|(at, _)| at.elapsed() < GOOD_FOR);
        let d = if has_good { fallback(k) } else { d };
        put(k.clone(), d.clone(), super::FAILURE_TTL);
        d
    }

    /// A lookup in progress; callers wait on it.
    #[derive(Default)]
    pub struct Pending {
        started: OnceLock<Instant>,
        result: Mutex<Option<ProxyDecision>>,
        done: Condvar,
    }

    impl Pending {
        pub fn set(&self, d: ProxyDecision) {
            *self.result.lock().unwrap_or_else(|e| e.into_inner()) = Some(d);
            self.done.notify_all();
        }

        /// The answer, waiting at most until `timeout` after the lookup started (a
        /// caller arriving late to a stuck lookup doesn't wait the whole time again).
        pub fn wait(&self, timeout: Duration) -> Option<ProxyDecision> {
            let deadline = *self.started.get_or_init(Instant::now) + timeout;
            let mut r = self.result.lock().unwrap_or_else(|e| e.into_inner());
            loop {
                if let Some(d) = r.as_ref() {
                    return Some(d.clone());
                }
                let left = deadline.checked_duration_since(Instant::now()).filter(|d| !d.is_zero())?;
                r = self.done.wait_timeout(r, left).unwrap_or_else(|e| e.into_inner()).0;
            }
        }
    }

    fn inflight() -> &'static Mutex<HashMap<Key, Arc<Pending>>> {
        static P: OnceLock<Mutex<HashMap<Key, Arc<Pending>>>> = OnceLock::new();
        P.get_or_init(Default::default)
    }

    /// The lookup in progress for `k`, or a new one (`true`: the caller must run it, and
    /// it is removed from the in-flight list when it is answered).
    pub fn pending(k: &Key) -> (Arc<PendingGuard>, bool) {
        let mut m = inflight().lock().unwrap_or_else(|e| e.into_inner());
        // A lookup that never answered (WinHTTP stuck) is retried after a minute.
        if let Some(p) = m.get(k).filter(|p| p.started.get().is_some_and(|t| t.elapsed() < Duration::from_secs(60))) {
            return (Arc::new(PendingGuard { key: None, p: p.clone() }), false);
        }
        let p = Arc::new(Pending::default());
        let _ = p.started.set(Instant::now());
        m.insert(k.clone(), p.clone());
        (Arc::new(PendingGuard { key: Some(k.clone()), p }), true)
    }

    /// The lookup could not be started.
    pub fn abandon(k: &Key) {
        inflight().lock().unwrap_or_else(|e| e.into_inner()).remove(k);
    }

    /// A handle on a [`Pending`]; the one that runs the lookup clears the in-flight entry.
    pub struct PendingGuard {
        key: Option<Key>,
        p: Arc<Pending>,
    }

    impl PendingGuard {
        pub fn set(&self, d: ProxyDecision) {
            if let Some(k) = &self.key {
                let mut m = inflight().lock().unwrap_or_else(|e| e.into_inner());
                // Only our own entry (a stuck one may have been replaced meanwhile).
                if m.get(k).is_some_and(|p| Arc::ptr_eq(p, &self.p)) {
                    m.remove(k);
                }
            }
            self.p.set(d);
        }

        pub fn wait(&self, timeout: Duration) -> Option<ProxyDecision> {
            self.p.wait(timeout)
        }
    }

    static WPAD_FAILED: Mutex<Option<Instant>> = Mutex::new(None);

    /// Automatic detection found nothing: don't search again for a while.
    pub fn wpad_failed() {
        *WPAD_FAILED.lock().unwrap_or_else(|e| e.into_inner()) = Some(Instant::now());
    }

    pub fn wpad_failed_recently() -> bool {
        WPAD_FAILED.lock().unwrap_or_else(|e| e.into_inner()).is_some_and(|t| t.elapsed() < super::CACHE_TTL)
    }
}

#[cfg(windows)]
mod win {
    use super::{IeConfig, ProxyDecision, parse_proxy_list};
    use std::sync::OnceLock;
    use windows::Win32::Foundation::{GlobalFree, HGLOBAL};
    use windows::Win32::Networking::WinHttp::{
        ERROR_WINHTTP_AUTODETECTION_FAILED, WINHTTP_ACCESS_TYPE_NAMED_PROXY, WINHTTP_ACCESS_TYPE_NO_PROXY,
        WINHTTP_AUTO_DETECT_TYPE_DHCP, WINHTTP_AUTO_DETECT_TYPE_DNS_A, WINHTTP_AUTOPROXY_AUTO_DETECT,
        WINHTTP_AUTOPROXY_CONFIG_URL, WINHTTP_AUTOPROXY_OPTIONS, WINHTTP_CURRENT_USER_IE_PROXY_CONFIG,
        WINHTTP_PROXY_INFO, WinHttpGetIEProxyConfigForCurrentUser, WinHttpGetProxyForUrl, WinHttpOpen,
        WinHttpSetTimeouts,
    };
    use windows::core::{HRESULT, HSTRING, PCWSTR, PWSTR, w};

    pub const AUTODETECTION_FAILED: HRESULT = HRESULT::from_win32(ERROR_WINHTTP_AUTODETECTION_FAILED);

    /// Take a string WinHTTP allocated (and free it).
    unsafe fn take(p: PWSTR) -> Option<String> {
        if p.is_null() {
            return None;
        }
        let s = unsafe { p.to_string() }.ok();
        let _ = unsafe { GlobalFree(Some(HGLOBAL(p.0 as _))) };
        s.map(|s| s.trim().to_string()).filter(|s| !s.is_empty())
    }

    pub fn ie_config() -> IeConfig {
        let mut c = WINHTTP_CURRENT_USER_IE_PROXY_CONFIG::default();
        if let Err(e) = unsafe { WinHttpGetIEProxyConfigForCurrentUser(&mut c) } {
            tracing::debug!(error = %e, "no Windows proxy settings");
            return IeConfig::default();
        }
        unsafe {
            IeConfig {
                auto_detect: c.fAutoDetect.as_bool(),
                pac_url: take(c.lpszAutoConfigUrl),
                proxy: take(c.lpszProxy),
                bypass: take(c.lpszProxyBypass),
            }
        }
    }

    /// The one WinHTTP session used for lookups (lives as long as the process).
    fn session() -> windows::core::Result<*mut core::ffi::c_void> {
        static S: OnceLock<usize> = OnceLock::new();
        let h = *S.get_or_init(|| unsafe {
            let h = WinHttpOpen(w!("Super Download Manager"), WINHTTP_ACCESS_TYPE_NO_PROXY, PCWSTR::null(), PCWSTR::null(), 0);
            if !h.is_null() {
                let ms = super::LOOKUP_TIMEOUT.as_millis() as i32;
                let _ = WinHttpSetTimeouts(h, ms, ms, ms, ms);
            }
            h as usize
        });
        if h == 0 { Err(windows::core::Error::from_thread()) } else { Ok(h as *mut core::ffi::c_void) }
    }

    /// Run the PAC script at `pac` and/or automatic detection for `url`.
    pub fn proxy_for_url(url: &str, scheme: &str, pac: Option<&str>, auto_detect: bool) -> windows::core::Result<ProxyDecision> {
        let pac = pac.map(HSTRING::from);
        let mut flags = 0;
        if auto_detect {
            flags |= WINHTTP_AUTOPROXY_AUTO_DETECT;
        }
        if pac.is_some() {
            flags |= WINHTTP_AUTOPROXY_CONFIG_URL;
        }
        if flags == 0 {
            return Ok(ProxyDecision::Direct);
        }
        let session = session()?;
        let mut opts = WINHTTP_AUTOPROXY_OPTIONS {
            dwFlags: flags,
            dwAutoDetectFlags: if auto_detect { WINHTTP_AUTO_DETECT_TYPE_DHCP | WINHTTP_AUTO_DETECT_TYPE_DNS_A } else { 0 },
            lpszAutoConfigUrl: pac.as_ref().map_or(PCWSTR::null(), |p| PCWSTR(p.as_ptr())),
            // Company PAC servers may ask for the Windows login.
            fAutoLogonIfChallenged: true.into(),
            ..Default::default()
        };
        let mut info = WINHTTP_PROXY_INFO::default();
        unsafe { WinHttpGetProxyForUrl(session, &HSTRING::from(url), &mut opts, &mut info)? };
        let list = unsafe { take(info.lpszProxy) };
        let _ = unsafe { take(info.lpszProxyBypass) };
        Ok(match list {
            Some(list) if info.dwAccessType == WINHTTP_ACCESS_TYPE_NAMED_PROXY => parse_proxy_list(&list, scheme),
            _ => ProxyDecision::Direct,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn proxies(v: &[&str]) -> ProxyDecision {
        ProxyDecision::Proxies(v.iter().map(|s| s.to_string()).collect())
    }

    #[test]
    fn pac_results() {
        assert_eq!(parse_proxy_list("PROXY a:1; SOCKS b:2; DIRECT", "http"), proxies(&["http://a:1", "socks4://b:2"]));
        assert_eq!(parse_proxy_list("  proxy   a.corp:8080 ;; HTTPS  b:443  ;", "https"), proxies(&["http://a.corp:8080", "https://b:443"]));
        assert_eq!(parse_proxy_list("SOCKS5 s:1080", "http"), proxies(&["socks5h://s:1080"]));
        assert_eq!(parse_proxy_list("PROXY [::1]:3128", "http"), proxies(&["http://[::1]:3128"]));
        assert_eq!(parse_proxy_list("DIRECT", "http"), ProxyDecision::Direct);
        assert_eq!(parse_proxy_list("direct; PROXY a:1", "http"), ProxyDecision::Direct, "DIRECT first wins");
        assert_eq!(parse_proxy_list("", "http"), ProxyDecision::Direct);
        assert_eq!(parse_proxy_list("   ", "http"), ProxyDecision::Direct);
    }

    #[test]
    fn junk_entries_are_skipped() {
        let junk = "garbage here; PROXY; PROXY :80; PROXY a:99999; PROXY a:0; PROXY a b:1; FTP x:1; PROXY a/b:1; PROXY c:2";
        assert_eq!(parse_proxy_list(junk, "http"), proxies(&["http://c:2"]));
        assert_eq!(parse_proxy_list("PROXY ; SOCKS", "http"), ProxyDecision::Direct);
        assert_eq!(parse_proxy_list("ftp://x:1; PROXY gopher://y:2", "http"), ProxyDecision::Direct);
    }

    #[test]
    fn windows_proxy_lists() {
        assert_eq!(parse_proxy_list("a:1;b:2", "http"), proxies(&["http://a:1", "http://b:2"]));
        assert_eq!(parse_proxy_list("proxy.corp", "https"), proxies(&["http://proxy.corp"]));
        assert_eq!(parse_proxy_list("http://a:1", "https"), proxies(&["http://a:1"]));
        let per_scheme = "socks=c:3;http=a:1;https=b:2;ftp=f:21";
        assert_eq!(parse_proxy_list(per_scheme, "https"), proxies(&["http://b:2", "socks4://c:3"]));
        assert_eq!(parse_proxy_list(per_scheme, "http"), proxies(&["http://a:1", "socks4://c:3"]));
        assert_eq!(parse_proxy_list("ftp=f:21", "http"), ProxyDecision::Direct);
    }

    #[test]
    fn targets() {
        let t = Target::parse("HTTPS://user:pw@Files.Example.com:8443/a?b#c").unwrap();
        assert_eq!((t.scheme.as_str(), t.authority.as_str(), t.host.as_str()), ("https", "files.example.com:8443", "files.example.com"));
        assert_eq!(t.lookup_url(), "https://files.example.com:8443/");
        assert_eq!(Target::parse("http://[::1]:80/x").unwrap().host, "[::1]");
        assert!(Target::parse("ftp://h/x").is_none());
        assert!(Target::parse("http:///x").is_none());
        assert!(Target::parse("not a url").is_none());
    }

    #[test]
    fn manual_proxy_and_exceptions() {
        let ie = IeConfig {
            proxy: Some("http=a:1;https=b:2".into()),
            bypass: Some("*.corp.example; 10.*;<local>; http://intra.example:8080".into()),
            ..Default::default()
        };
        let d = |u: &str| manual(&ie, &Target::parse(u).unwrap());
        assert_eq!(d("http://www.example.com/x"), proxies(&["http://a:1"]));
        assert_eq!(d("https://www.example.com/x"), proxies(&["http://b:2"]));
        for direct in ["http://files.corp.example/", "http://10.1.2.3/", "http://intranet/", "http://intra.example/", "http://localhost:9/", "http://127.0.0.1/", "http://127.9.8.7:81/"] {
            assert_eq!(d(direct), ProxyDecision::Direct, "{direct}");
        }
        // A host name that merely starts with "127." is not loopback.
        assert_eq!(d("http://127.example.com/"), proxies(&["http://a:1"]));
        assert_eq!(manual(&IeConfig::default(), &Target::parse("http://x.com/").unwrap()), ProxyDecision::Direct);
    }

    #[cfg(windows)]
    #[test]
    fn failed_lookups_keep_the_last_good_answer_briefly() {
        let key = (Some("http://pac.test/x.pac".to_string()), "http".to_string(), format!("cache-{}.test", std::process::id()));
        // Failure with nothing known: direct, cached only briefly.
        assert_eq!(cache::finish(&key, ProxyDecision::Direct, false), ProxyDecision::Direct);
        assert_eq!(cache::get(&key), Some(ProxyDecision::Direct));
        assert_eq!(cache::fallback(&key), ProxyDecision::Direct);
        // A good answer, then a failure: the proxy stays in use.
        assert_eq!(cache::finish(&key, proxies(&["http://p:1"]), true), proxies(&["http://p:1"]));
        assert_eq!(cache::finish(&key, ProxyDecision::Direct, false), proxies(&["http://p:1"]));
        assert_eq!(cache::fallback(&key), proxies(&["http://p:1"]));
    }

    #[cfg(windows)]
    #[test]
    fn parallel_lookups_share_one_answer() {
        let key = (None, "http".to_string(), format!("inflight-{}.test", std::process::id()));
        let (runner, first) = cache::pending(&key);
        let (waiter, second) = cache::pending(&key);
        assert!(first && !second);
        let t = std::thread::spawn(move || waiter.wait(std::time::Duration::from_secs(5)));
        std::thread::sleep(std::time::Duration::from_millis(50));
        runner.set(proxies(&["http://p:2"]));
        assert_eq!(t.join().unwrap(), Some(proxies(&["http://p:2"])));
        // Answered: the next lookup is a new one.
        assert!(cache::pending(&key).1);
        cache::abandon(&key);
        // Nobody answers: the wait ends at the deadline.
        let (stuck, _) = cache::pending(&key);
        assert_eq!(stuck.wait(std::time::Duration::from_millis(30)), None);
        cache::abandon(&key);
    }

    #[test]
    fn wildcards() {
        assert!(glob("*.corp.com", "a.b.corp.com"));
        assert!(!glob("*.corp.com", "corp.com"));
        assert!(glob("10.*", "10.0.0.1"));
        assert!(glob("*", "x"));
        assert!(glob("a*c*e", "abcde"));
        assert!(!glob("a*c*f", "abcde"));
        assert!(glob("exact.host", "exact.host"));
        assert!(!glob("exact.host", "exact.hostx"));
    }
}
