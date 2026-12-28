//! HTTP sign-in (RFC 7617 Basic, RFC 7616 Digest): answer a server's 401 challenge with
//! the user's credentials on every request of a download, segments included.
//!
//! Credentials are never written to a download's state file; the caller passes them in
//! for every run. Windows sign-in (NTLM / Negotiate) is reported as unsupported.

use crate::error::{Error, Result};
use md5::Digest as _;
use parking_lot::Mutex;
use reqwest::header::{HeaderMap, WWW_AUTHENTICATE};
use std::sync::atomic::{AtomicU32, Ordering};

#[derive(Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct Credentials {
    pub user: String,
    pub password: String,
}

impl std::fmt::Debug for Credentials {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Credentials").field("user", &self.user).field("password", &"(hidden)").finish()
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Algo {
    Md5,
    Md5Sess,
    Sha256,
    Sha256Sess,
}

#[derive(Debug, Clone, PartialEq)]
enum Challenge {
    Basic,
    Digest { realm: String, nonce: String, opaque: Option<String>, qop_auth: bool, algo: Algo, userhash: bool },
}

/// Sign-in state shared by all connections of one download.
#[derive(Debug, Default)]
pub struct Auth {
    creds: Option<Credentials>,
    challenge: Mutex<Option<Challenge>>,
    /// The site that asked; credentials are never sent anywhere else (e.g. to a CDN the
    /// download was redirected to).
    origin: Mutex<Option<String>>,
    nc: AtomicU32,
}

/// `scheme://host:port` of a URL (the unit credentials and cookies are scoped to).
pub(crate) fn origin(u: &url::Url) -> String {
    format!("{}://{}:{}", u.scheme(), u.host_str().unwrap_or(""), u.port_or_known_default().unwrap_or(0))
}

impl Auth {
    pub fn new(creds: Option<Credentials>) -> Self {
        Self { creds, ..Default::default() }
    }

    /// `Authorization` value for a request, once the server has asked for it.
    pub fn header(&self, method: &str, url: &url::Url) -> Option<String> {
        let creds = self.creds.as_ref()?;
        if self.origin.lock().as_deref() != Some(origin(url).as_str()) {
            return None;
        }
        let ch = self.challenge.lock().clone()?;
        Some(match ch {
            Challenge::Basic => {
                use base64::Engine as _;
                format!("Basic {}", base64::engine::general_purpose::STANDARD.encode(format!("{}:{}", creds.user, creds.password)))
            }
            Challenge::Digest { realm, nonce, opaque, qop_auth, algo, userhash } => {
                let uri = match url.query() {
                    Some(q) => format!("{}?{q}", url.path()),
                    None => url.path().to_string(),
                };
                let nc = self.nc.fetch_add(1, Ordering::Relaxed) + 1;
                let cnonce = cnonce();
                digest_header(creds, method, &uri, &realm, &nonce, opaque.as_deref(), qop_auth, algo, userhash, nc, &cnonce)
            }
        })
    }

    /// Learn from a 401. `Ok` = send the request again with credentials; otherwise the
    /// error says what the user must do (sign in, fix the password, or use another tool).
    pub fn on_401(&self, url: &url::Url, h: &HeaderMap) -> Result<()> {
        let offers: Vec<String> = h.get_all(WWW_AUTHENTICATE).iter().filter_map(|v| v.to_str().ok()).map(str::to_string).collect();
        let parsed: Vec<(String, Option<Challenge>, Option<String>, bool)> = offers.iter().map(|o| parse(o)).collect();
        let realm = parsed.iter().find_map(|p| p.2.clone());
        let usable = parsed
            .iter()
            .filter_map(|p| p.1.clone().map(|c| (c, p.3)))
            .max_by_key(|(c, _)| matches!(c, Challenge::Digest { .. }) as u8);
        let Some((ch, stale)) = usable else {
            let scheme = parsed.first().map(|p| p.0.clone()).unwrap_or_default();
            return Err(if scheme.is_empty() || scheme.eq_ignore_ascii_case("basic") || scheme.eq_ignore_ascii_case("digest") {
                Error::AuthRequired { realm, wrong: false }
            } else {
                Error::AuthUnsupported(scheme)
            });
        };
        if self.creds.is_none() {
            return Err(Error::AuthRequired { realm, wrong: false });
        }
        let mut cur = self.challenge.lock();
        // Asked again for the same thing: the credentials were refused (a stale nonce
        // just needs the new one).
        if cur.is_some() && !stale {
            return Err(Error::AuthRequired { realm, wrong: true });
        }
        *cur = Some(ch);
        *self.origin.lock() = Some(origin(url));
        self.nc.store(0, Ordering::Relaxed);
        Ok(())
    }

    pub fn has_credentials(&self) -> bool {
        self.creds.is_some()
    }
}

fn cnonce() -> String {
    use std::time::{SystemTime, UNIX_EPOCH};
    let t = SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_nanos()).unwrap_or(0);
    let mut h = sha2::Sha256::new();
    h.update(t.to_le_bytes());
    h.update(std::process::id().to_le_bytes());
    hex::encode(&h.finalize()[..12])
}

fn hash(algo: Algo, s: &str) -> String {
    match algo {
        Algo::Md5 | Algo::Md5Sess => hex::encode(md5::Md5::digest(s.as_bytes())),
        Algo::Sha256 | Algo::Sha256Sess => hex::encode(sha2::Sha256::digest(s.as_bytes())),
    }
}

#[allow(clippy::too_many_arguments)]
fn digest_header(
    c: &Credentials,
    method: &str,
    uri: &str,
    realm: &str,
    nonce: &str,
    opaque: Option<&str>,
    qop_auth: bool,
    algo: Algo,
    userhash: bool,
    nc: u32,
    cnonce: &str,
) -> String {
    let mut ha1 = hash(algo, &format!("{}:{realm}:{}", c.user, c.password));
    if matches!(algo, Algo::Md5Sess | Algo::Sha256Sess) {
        ha1 = hash(algo, &format!("{ha1}:{nonce}:{cnonce}"));
    }
    let ha2 = hash(algo, &format!("{method}:{uri}"));
    let nc = format!("{nc:08x}");
    let response = if qop_auth { hash(algo, &format!("{ha1}:{nonce}:{nc}:{cnonce}:auth:{ha2}")) } else { hash(algo, &format!("{ha1}:{nonce}:{ha2}")) };
    let algo_name = match algo {
        Algo::Md5 => "MD5",
        Algo::Md5Sess => "MD5-sess",
        Algo::Sha256 => "SHA-256",
        Algo::Sha256Sess => "SHA-256-sess",
    };
    let user = if userhash { hash(algo, &format!("{}:{realm}", c.user)) } else { c.user.replace('\\', "\\\\").replace('"', "\\\"") };
    let mut h = format!("Digest username=\"{user}\", realm=\"{realm}\", nonce=\"{nonce}\", uri=\"{uri}\", algorithm={algo_name}, response=\"{response}\"");
    if qop_auth {
        h += &format!(", qop=auth, nc={nc}, cnonce=\"{cnonce}\"");
    }
    if let Some(o) = opaque {
        h += &format!(", opaque=\"{o}\"");
    }
    if userhash {
        h += ", userhash=true";
    }
    h
}

/// One `WWW-Authenticate` value: (scheme, usable challenge, realm, stale).
fn parse(v: &str) -> (String, Option<Challenge>, Option<String>, bool) {
    let v = v.trim();
    let (scheme, rest) = v.split_once(char::is_whitespace).unwrap_or((v, ""));
    let params = params(rest);
    let get = |k: &str| params.iter().find(|(a, _)| a.eq_ignore_ascii_case(k)).map(|(_, b)| b.clone());
    let realm = get("realm");
    let stale = get("stale").is_some_and(|s| s.eq_ignore_ascii_case("true"));
    let ch = if scheme.eq_ignore_ascii_case("basic") {
        Some(Challenge::Basic)
    } else if scheme.eq_ignore_ascii_case("digest") {
        let algo = match get("algorithm").map(|a| a.to_ascii_uppercase()).as_deref() {
            None | Some("MD5") => Some(Algo::Md5),
            Some("MD5-SESS") => Some(Algo::Md5Sess),
            Some("SHA-256") => Some(Algo::Sha256),
            Some("SHA-256-SESS") => Some(Algo::Sha256Sess),
            _ => None,
        };
        let qop = get("qop");
        let qop_auth = qop.as_deref().is_some_and(|q| q.split(',').any(|x| x.trim().eq_ignore_ascii_case("auth")));
        // Only "auth-int" offered: not supported (it needs the body's hash).
        let usable_qop = qop.is_none() || qop_auth;
        match (algo, get("nonce"), usable_qop) {
            (Some(algo), Some(nonce), true) => Some(Challenge::Digest {
                realm: realm.clone().unwrap_or_default(),
                nonce,
                opaque: get("opaque"),
                qop_auth,
                algo,
                userhash: get("userhash").is_some_and(|u| u.eq_ignore_ascii_case("true")),
            }),
            _ => None,
        }
    } else {
        None
    };
    (scheme.to_string(), ch, realm, stale)
}

/// `a=b, c="d, e"` → [(a, b), (c, "d, e")].
fn params(s: &str) -> Vec<(String, String)> {
    let mut out = Vec::new();
    let mut chars = s.chars().peekable();
    loop {
        while chars.peek().is_some_and(|c| c.is_whitespace() || *c == ',') {
            chars.next();
        }
        let key: String = std::iter::from_fn(|| chars.next_if(|c| *c != '=' && *c != ',')).collect();
        if key.trim().is_empty() {
            break;
        }
        if chars.next_if_eq(&'=').is_none() {
            continue;
        }
        let mut val = String::new();
        if chars.next_if_eq(&'"').is_some() {
            while let Some(c) = chars.next() {
                match c {
                    '\\' => val.extend(chars.next()),
                    '"' => break,
                    c => val.push(c),
                }
            }
        } else {
            val = std::iter::from_fn(|| chars.next_if(|c| *c != ',')).collect::<String>().trim().to_string();
        }
        out.push((key.trim().to_string(), val));
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn creds() -> Credentials {
        Credentials { user: "Mufasa".into(), password: "Circle of Life".into() }
    }

    #[test]
    fn rfc7616_examples() {
        // RFC 7616 §3.9.1, MD5 and SHA-256.
        let realm = "http-auth@example.org";
        let nonce = "7ypf/xlj9XXwfDPEoM4URrv/xwf94BcCAzFZH4GiTo0v";
        let opaque = Some("FQhe/qaU925kfnzjCev0ciny7QMkPqMAFRtzCUYo5tdS");
        let cnonce = "f2/wE4q74E6zIJEtWaHKaf5wv/H5QzzpXusqGemxURZJ";
        let md5 = digest_header(&creds(), "GET", "/dir/index.html", realm, nonce, opaque, true, Algo::Md5, false, 1, cnonce);
        assert!(md5.contains("response=\"8ca523f5e9506fed4657c9700eebdbec\""), "{md5}");
        let sha = digest_header(&creds(), "GET", "/dir/index.html", realm, nonce, opaque, true, Algo::Sha256, false, 1, cnonce);
        assert!(sha.contains("response=\"753927fa0e85d155564e2e272a28d1802ca10daf4496794697cf8db5856cb6c1\""), "{sha}");
        assert!(sha.contains("nc=00000001") && sha.contains("algorithm=SHA-256"));
    }

    #[test]
    fn challenges_are_parsed_and_answered() {
        let mut h = HeaderMap::new();
        h.append(WWW_AUTHENTICATE, "Basic realm=\"files\"".parse().unwrap());
        h.append(WWW_AUTHENTICATE, "Digest realm=\"files, inc\", qop=\"auth,auth-int\", nonce=\"abc\", opaque=\"xyz\", algorithm=MD5".parse().unwrap());
        let a = Auth::new(Some(creds()));
        let u = url::Url::parse("https://h/a/b.zip?x=1").unwrap();
        a.on_401(&u, &h).unwrap();
        let first = a.header("GET", &u).unwrap();
        assert!(first.starts_with("Digest ") && first.contains("realm=\"files, inc\"") && first.contains("uri=\"/a/b.zip?x=1\""), "{first}");
        assert!(a.header("GET", &u).unwrap().contains("nc=00000002"), "every request counts up");
        // Asked again with the same challenge: the password was wrong.
        assert!(a.header("GET", &url::Url::parse("https://cdn.other/b.zip").unwrap()).is_none(), "never sent to another site");
        assert!(a.header("GET", &url::Url::parse("http://h/b.zip").unwrap()).is_none(), "nor over plain http to the same host");
        assert!(matches!(a.on_401(&u, &h), Err(Error::AuthRequired { wrong: true, .. })));
        // A stale nonce is renewed, not treated as a wrong password.
        let mut stale = HeaderMap::new();
        stale.append(WWW_AUTHENTICATE, "Digest realm=\"files\", nonce=\"new\", stale=true".parse().unwrap());
        a.on_401(&u, &stale).unwrap();
    }

    #[test]
    fn basic_needs_credentials_and_windows_signin_is_unsupported() {
        let mut h = HeaderMap::new();
        h.append(WWW_AUTHENTICATE, "Basic realm=\"x\"".parse().unwrap());
        let u = url::Url::parse("http://h/").unwrap();
        assert!(matches!(Auth::new(None).on_401(&u, &h), Err(Error::AuthRequired { wrong: false, realm: Some(r) }) if r == "x"));
        let a = Auth::new(Some(Credentials { user: "u".into(), password: "p".into() }));
        a.on_401(&u, &h).unwrap();
        assert_eq!(a.header("GET", &u).unwrap(), "Basic dTpw");
        let mut w = HeaderMap::new();
        w.append(WWW_AUTHENTICATE, "Negotiate".parse().unwrap());
        w.append(WWW_AUTHENTICATE, "NTLM".parse().unwrap());
        assert!(matches!(a.on_401(&u, &w), Err(Error::AuthUnsupported(s)) if s == "Negotiate"));
    }
}
