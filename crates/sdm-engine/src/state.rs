//! Crash-safe resume state.
//!
//! Durability rule: snapshot segment progress -> fsync the data file -> atomically replace
//! the state file. A crash at any point leaves a state file that never claims bytes that
//! are not on disk.

use crate::error::{Error, Result};
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};

pub const STATE_VERSION: u32 = 1;
pub const PART_SUFFIX: &str = ".sdmpart";
pub const STATE_SUFFIX: &str = ".sdmstate";

/// Request headers that carry credentials; never written to the state file.
const SECRET_HEADERS: [&str; 3] = ["cookie", "authorization", "proxy-authorization"];

fn is_secret_header(name: &str) -> bool {
    SECRET_HEADERS.iter().any(|h| h.eq_ignore_ascii_case(name.trim()))
}

fn has_credentials(link: &str) -> bool {
    url::Url::parse(link).is_ok_and(|u| !u.username().is_empty() || u.password().is_some())
}

/// A link without its `user:password@` part (unchanged if it has none or doesn't parse).
fn strip_credentials(link: &str) -> String {
    match url::Url::parse(link) {
        Ok(mut u) if !u.username().is_empty() || u.password().is_some() => {
            let _ = u.set_password(None);
            let _ = u.set_username("");
            u.to_string()
        }
        _ => link.to_string(),
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SavedState {
    pub version: u32,
    pub url: String,
    pub final_url: String,
    pub headers: Vec<(String, String)>,
    pub file_path: PathBuf,
    pub part_path: PathBuf,
    pub total: Option<u64>,
    pub etag: Option<String>,
    pub last_modified: Option<String>,
    pub content_type: Option<String>,
    pub splittable: bool,
    /// User-supplied expected checksum (`sha256:…`).
    #[serde(default)]
    pub checksum: Option<String>,
    /// Server digest header (RFC 9530 `Repr-Digest` or legacy `Digest`).
    #[serde(default)]
    pub digest: Option<String>,
    /// `(start, written, end)` for every segment.
    pub segments: Vec<(u64, u64, u64)>,
}

impl SavedState {
    pub fn state_path(&self) -> PathBuf {
        crate::filename::with_suffix(&self.file_path, STATE_SUFFIX)
    }

    pub fn downloaded(&self) -> u64 {
        self.segments.iter().map(|(s, w, _)| w - s).sum()
    }

    /// Write the state file. Secrets (cookies, sign-in headers, a user name and password in
    /// the link) are left out: the file sits next to the download, readable by anyone who
    /// can read the folder. The caller keeps them and gives them back on resume
    /// ([`SavedState::restore_secrets`]).
    pub fn save(&self) -> Result<()> {
        let json = serde_json::to_vec_pretty(&self.without_secrets()).map_err(|e| Error::State(e.to_string()))?;
        crate::fileio::atomic_write(&self.state_path(), &json)?;
        Ok(())
    }

    /// This state as it is written to disk: without secret headers or link credentials.
    pub fn without_secrets(&self) -> SavedState {
        let mut s = self.clone();
        s.headers.retain(|(k, _)| !is_secret_header(k));
        s.url = strip_credentials(&s.url);
        s.final_url = strip_credentials(&s.final_url);
        s
    }

    /// Whether this state holds anything [`SavedState::save`] leaves out (a state file
    /// written by an older SDM does).
    pub fn has_secrets(&self) -> bool {
        self.headers.iter().any(|(k, _)| is_secret_header(k)) || has_credentials(&self.url) || has_credentials(&self.final_url)
    }

    /// Put back the secrets [`SavedState::save`] left out, from the download's own record:
    /// its secret headers (they replace any the state still has) and the user name and
    /// password of its link (only on links to the same server, and only where the state's
    /// link has none). Old state files that still carry them keep theirs when the record
    /// has none.
    pub fn restore_secrets(&mut self, url: &str, headers: &[(String, String)]) {
        let given: Vec<&(String, String)> = headers.iter().filter(|(k, _)| is_secret_header(k)).collect();
        if !given.is_empty() {
            self.headers.retain(|(k, _)| !given.iter().any(|(g, _)| g.eq_ignore_ascii_case(k)));
            self.headers.extend(given.into_iter().cloned());
        }
        let Ok(src) = url::Url::parse(url.trim()) else { return };
        if src.username().is_empty() {
            return;
        }
        let put = |target: &mut String| {
            let Ok(mut t) = url::Url::parse(target) else { return };
            let same = t.scheme() == src.scheme() && t.host_str() == src.host_str() && t.port_or_known_default() == src.port_or_known_default();
            if same && t.username().is_empty() && t.set_username(src.username()).is_ok() && t.set_password(src.password()).is_ok() {
                *target = t.to_string();
            }
        };
        put(&mut self.url);
        put(&mut self.final_url);
    }

    pub fn load(path: &Path) -> Result<Self> {
        let bytes = std::fs::read(path)?;
        let s: SavedState =
            serde_json::from_slice(&bytes).map_err(|e| Error::State(e.to_string()))?;
        if s.version != STATE_VERSION {
            return Err(Error::State(format!("unsupported state version {}", s.version)));
        }
        s.validate()?;
        Ok(s)
    }

    fn validate(&self) -> Result<()> {
        let mut segs = self.segments.clone();
        segs.sort();
        for &(s, w, e) in &segs {
            if !(s <= w && w <= e) {
                return Err(Error::State("segment bounds are inconsistent".into()));
            }
        }
        if let Some(total) = self.total {
            let mut pos = 0;
            for &(s, _, e) in &segs {
                if s != pos {
                    return Err(Error::State("segments do not cover the file".into()));
                }
                pos = e;
            }
            if pos != total {
                return Err(Error::State("segments do not cover the file".into()));
            }
        }
        Ok(())
    }

    pub fn remove(&self) {
        let _ = std::fs::remove_file(self.state_path());
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn state(dir: &Path) -> SavedState {
        SavedState {
            version: STATE_VERSION,
            url: "ftp://me:p%40ss@files.example/a.bin".into(),
            final_url: "ftp://me:p%40ss@files.example/a.bin".into(),
            headers: vec![
                ("Cookie".into(), "sid=1".into()),
                ("authorization".into(), "Bearer x".into()),
                ("Proxy-Authorization".into(), "Basic y".into()),
                ("Referer".into(), "https://files.example/".into()),
            ],
            file_path: dir.join("a.bin"),
            part_path: dir.join("a.bin.sdmpart"),
            total: Some(10),
            etag: None,
            last_modified: None,
            content_type: None,
            splittable: true,
            checksum: None,
            digest: None,
            segments: vec![(0, 4, 10)],
        }
    }

    #[test]
    fn secrets_stay_out_of_the_file_and_come_back_from_the_record() {
        let dir = tempfile::tempdir().unwrap();
        let s = state(dir.path());
        assert!(s.has_secrets());
        s.save().unwrap();
        let text = std::fs::read_to_string(s.state_path()).unwrap();
        for secret in ["sid=1", "Bearer", "Basic y", "p%40ss", "me:", "ookie", "uthorization"] {
            assert!(!text.contains(secret), "{secret} written: {text}");
        }
        let mut back = SavedState::load(&s.state_path()).unwrap();
        assert!(!back.has_secrets());
        assert_eq!(back.url, "ftp://files.example/a.bin");
        assert_eq!(back.headers, vec![("Referer".to_string(), "https://files.example/".to_string())]);
        back.restore_secrets(&s.url, &s.headers);
        assert_eq!(back.url, s.url);
        assert_eq!(back.final_url, s.final_url);
        assert_eq!(back.headers.len(), 4);
        assert!(back.headers.contains(&("Cookie".into(), "sid=1".into())));

        // Credentials go only to the same server.
        let mut other = SavedState { url: "ftp://elsewhere.example/a.bin".into(), ..back.clone() };
        other.restore_secrets("ftp://me:pw@files.example/a.bin", &[]);
        assert_eq!(other.url, "ftp://elsewhere.example/a.bin");

        // An old state file with its secrets keeps them when the record has none, and the
        // record's replace the state's when it has them.
        let mut old = state(dir.path());
        old.restore_secrets("ftp://files.example/a.bin", &[]);
        assert_eq!(old.headers.len(), 4);
        old.restore_secrets("ftp://files.example/a.bin", &[("COOKIE".into(), "sid=2".into())]);
        assert!(old.headers.contains(&("COOKIE".into(), "sid=2".into())));
        assert!(!old.headers.iter().any(|(_, v)| v == "sid=1"));
    }
}
