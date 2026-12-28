//! File integrity: parse expected checksums (user-supplied or server digests) and verify.
//!
//! Accepted forms:
//! - `sha256:<hex>`, `sha-256:<hex>`, `sha512:<hex>`, `sha1:<hex>`, `md5:<hex>`
//! - a bare hex string (algorithm inferred from its length)
//! - RFC 9530 `Repr-Digest` / `Content-Digest` dictionary: `sha-256=:<base64>:, sha-512=:...:`
//! - legacy RFC 3230 `Digest: SHA-256=<base64>`

use base64::Engine as _;
use std::io::Read;
use std::path::Path;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Algo {
    Md5,
    Sha1,
    Sha256,
    Sha512,
}

impl Algo {
    fn from_name(s: &str) -> Option<Algo> {
        match s.trim().to_ascii_lowercase().replace('_', "-").as_str() {
            "md5" => Some(Algo::Md5),
            "sha1" | "sha-1" => Some(Algo::Sha1),
            "sha256" | "sha-256" => Some(Algo::Sha256),
            "sha512" | "sha-512" => Some(Algo::Sha512),
            _ => None,
        }
    }

    fn from_hex_len(n: usize) -> Option<Algo> {
        match n {
            32 => Some(Algo::Md5),
            40 => Some(Algo::Sha1),
            64 => Some(Algo::Sha256),
            128 => Some(Algo::Sha512),
            _ => None,
        }
    }

    pub fn name(self) -> &'static str {
        match self {
            Algo::Md5 => "MD5",
            Algo::Sha1 => "SHA-1",
            Algo::Sha256 => "SHA-256",
            Algo::Sha512 => "SHA-512",
        }
    }

    /// Strength ranking used to pick the best of several server digests.
    fn rank(self) -> u8 {
        match self {
            Algo::Md5 => 0,
            Algo::Sha1 => 1,
            Algo::Sha256 => 2,
            Algo::Sha512 => 3,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Expected {
    pub algo: Algo,
    pub bytes: Vec<u8>,
}

impl Expected {
    pub fn hex(&self) -> String {
        hex::encode(&self.bytes)
    }
}

/// Parse a user-supplied checksum (`sha256:…` or bare hex).
pub fn parse_user(spec: &str) -> Option<Expected> {
    let spec = spec.trim();
    if spec.is_empty() {
        return None;
    }
    let (algo, value) = match spec.split_once([':', '=']) {
        Some((a, v)) if Algo::from_name(a).is_some() => (Algo::from_name(a), v.trim()),
        _ => (None, spec),
    };
    let value = value.trim_matches(|c: char| c == ':' || c.is_whitespace());
    if let Ok(bytes) = hex::decode(value) {
        let algo = algo.or_else(|| Algo::from_hex_len(value.len()))?;
        return Some(Expected { algo, bytes });
    }
    let bytes = base64::engine::general_purpose::STANDARD.decode(value).ok()?;
    Some(Expected { algo: algo?, bytes })
}

/// The expected checksum the user gave, if any. A value that can't be parsed is an error:
/// verification must never be skipped silently.
pub fn parse_given(spec: Option<&str>) -> Result<Option<Expected>, crate::Error> {
    match spec.map(str::trim).filter(|s| !s.is_empty()) {
        None => Ok(None),
        Some(s) => parse_user(s).map(Some).ok_or_else(|| {
            crate::Error::ChecksumMismatch(format!("the expected checksum {s:?} can't be read (use e.g. sha256:<hex>)"))
        }),
    }
}

/// Parse a `Repr-Digest`/`Content-Digest` (RFC 9530) or legacy `Digest` header and return the
/// strongest supported digest.
pub fn parse_header(v: &str) -> Option<Expected> {
    let mut best: Option<Expected> = None;
    for item in v.split(',') {
        let Some((name, value)) = item.split_once('=') else { continue };
        let Some(algo) = Algo::from_name(name) else { continue };
        let value = value.trim().trim_matches(':');
        let Ok(bytes) = base64::engine::general_purpose::STANDARD.decode(value) else { continue };
        if best.as_ref().is_none_or(|b| algo.rank() > b.algo.rank()) {
            best = Some(Expected { algo, bytes });
        }
    }
    best
}

/// Hash a file (blocking).
pub fn hash_file(path: &Path, algo: Algo) -> std::io::Result<Vec<u8>> {
    use sha2::Digest;
    fn run<D: sha2::Digest>(mut d: D, path: &Path) -> std::io::Result<Vec<u8>> {
        let mut f = std::fs::File::open(path)?;
        let mut buf = vec![0u8; 1024 * 1024];
        loop {
            let n = f.read(&mut buf)?;
            if n == 0 {
                break;
            }
            d.update(&buf[..n]);
        }
        Ok(d.finalize().to_vec())
    }
    match algo {
        Algo::Md5 => run(md5::Md5::new(), path),
        Algo::Sha1 => run(sha1::Sha1::new(), path),
        Algo::Sha256 => run(sha2::Sha256::new(), path),
        Algo::Sha512 => run(sha2::Sha512::new(), path),
    }
}

/// Verify `path` against `expected`; returns a human-readable mismatch error.
pub fn verify(path: &Path, expected: &Expected) -> Result<(), String> {
    let got = hash_file(path, expected.algo).map_err(|e| format!("cannot read file to verify: {e}"))?;
    if got == expected.bytes {
        Ok(())
    } else {
        Err(format!(
            "{} mismatch: expected {}, got {}",
            expected.algo.name(),
            expected.hex(),
            hex::encode(got)
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn user_specs() {
        let e = parse_user("sha256:E3B0C44298FC1C149AFBF4C8996FB92427AE41E4649B934CA495991B7852B855").unwrap();
        assert_eq!(e.algo, Algo::Sha256);
        assert_eq!(parse_user("d41d8cd98f00b204e9800998ecf8427e").unwrap().algo, Algo::Md5);
        assert_eq!(parse_user("da39a3ee5e6b4b0d3255bfef95601890afd80709").unwrap().algo, Algo::Sha1);
        assert!(parse_user("nonsense").is_none());
        assert!(parse_user("").is_none());
    }

    #[test]
    fn a_given_but_unreadable_checksum_is_an_error() {
        assert!(parse_given(None).unwrap().is_none());
        assert!(parse_given(Some("  ")).unwrap().is_none());
        assert!(parse_given(Some("d41d8cd98f00b204e9800998ecf8427e")).unwrap().is_some());
        assert!(matches!(parse_given(Some("sha256:nothex")), Err(crate::Error::ChecksumMismatch(_))));
    }

    #[test]
    fn header_picks_strongest() {
        let h = "sha-256=:47DEQpj8HBSa+/TImW+5JCeuQeRkm5NMpJWZG3hSuFU=:, md5=:1B2M2Y8AsgTpgAmY7PhCfg==:";
        let e = parse_header(h).unwrap();
        assert_eq!(e.algo, Algo::Sha256);
        assert_eq!(e.hex(), "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855");
        // Legacy RFC 3230
        assert_eq!(parse_header("SHA-256=47DEQpj8HBSa+/TImW+5JCeuQeRkm5NMpJWZG3hSuFU=").unwrap().algo, Algo::Sha256);
        assert!(parse_header("unixsum=30637").is_none());
    }

    #[test]
    fn verify_file() {
        let d = tempfile::tempdir().unwrap();
        let p = d.path().join("x");
        std::fs::write(&p, b"").unwrap();
        let ok = parse_user("e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855").unwrap();
        assert!(verify(&p, &ok).is_ok());
        let bad = parse_user("sha256:0000000000000000000000000000000000000000000000000000000000000000").unwrap();
        assert!(verify(&p, &bad).unwrap_err().contains("mismatch"));
    }
}
