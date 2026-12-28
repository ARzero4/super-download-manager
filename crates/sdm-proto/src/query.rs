//! Search query language shared by the UI search box, the service (`history.search`) and the CLI.
//!
//! Plain words must all appear in the file name or link (case-insensitive); `-word` excludes.
//! `"two words"` is one phrase. Filters:
//!
//! | Filter | Meaning |
//! |---|---|
//! | `site:github.com` | link host is that site or a sub-domain |
//! | `ext:iso` / `ext:iso,img` | file extension |
//! | `type:video` / `in:Documents` | category (video, music/audio, images, documents, programs, archives/compressed, general) |
//! | `size:>1GB`, `size:<10MB`, `size:100MB..2GB` | size range (B, KB, MB, GB, TB; 1024-based) |
//! | `status:failed` / `is:done` | completed/done, failed, paused, queued, active/downloading, unfinished |
//! | `after:2026-11-01`, `before:2026-12-01`, `after:7d` | added on/after, before; `7d`, `12h`, `2w` = that long ago |
//!
//! An unknown `key:value` is treated as a plain word, so links like `https://…` still work.

use crate::{DownloadInfo, Status};

#[derive(Debug, Clone, Default, PartialEq)]
pub struct Query {
    /// Lower-case words / phrases that must all match the name or link.
    pub words: Vec<String>,
    pub not_words: Vec<String>,
    pub sites: Vec<String>,
    /// Lower-case extensions without the dot.
    pub exts: Vec<String>,
    /// Category names as stored ("Video", "Documents", …).
    pub categories: Vec<String>,
    pub statuses: Vec<StatusFilter>,
    pub min_size: Option<u64>,
    pub max_size: Option<u64>,
    /// Unix milliseconds, inclusive.
    pub after: Option<i64>,
    /// Unix milliseconds, exclusive.
    pub before: Option<i64>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StatusFilter {
    Completed,
    Failed,
    Paused,
    Queued,
    Active,
    Unfinished,
}

impl StatusFilter {
    pub fn matches(self, s: Status) -> bool {
        match self {
            Self::Completed => s == Status::Completed,
            Self::Failed => s == Status::Failed,
            Self::Paused => s == Status::Paused,
            Self::Queued => s == Status::Queued,
            Self::Active => s.is_active(),
            Self::Unfinished => s != Status::Completed,
        }
    }
}

const DAY_MS: i64 = 86_400_000;

impl Query {
    /// Parse `text`; `now_ms` resolves relative dates such as `after:7d`.
    pub fn parse(text: &str, now_ms: i64) -> Self {
        let mut q = Query::default();
        for tok in tokens(text) {
            let (neg, body) = match tok.strip_prefix('-') {
                Some(b) if !b.is_empty() && !tok.quoted => (true, b.to_string()),
                _ => (false, tok.text.clone()),
            };
            if !tok.quoted && !neg && q.filter(&body, now_ms) {
                continue;
            }
            let w = body.to_lowercase();
            if w.is_empty() {
                continue;
            }
            if neg { q.not_words.push(w) } else { q.words.push(w) }
        }
        q
    }

    /// Handle `key:value`; false when it isn't a known filter.
    fn filter(&mut self, tok: &str, now: i64) -> bool {
        let Some((key, val)) = tok.split_once(':') else { return false };
        let val = val.trim();
        if val.is_empty() || val.starts_with("//") {
            return false;
        }
        let list = || val.split(',').map(|v| v.trim().to_lowercase()).filter(|v| !v.is_empty());
        match key.to_ascii_lowercase().as_str() {
            "site" | "host" => self.sites.extend(list().map(|s| s.trim_start_matches("www.").to_string())),
            "ext" => self.exts.extend(list().map(|s| s.trim_start_matches('.').to_string())),
            "type" | "in" | "cat" | "category" => {
                let cats: Vec<String> = list().filter_map(|c| category_for(&c)).map(str::to_string).collect();
                if cats.is_empty() {
                    return false;
                }
                self.categories.extend(cats);
            }
            "is" | "status" => {
                let s: Vec<StatusFilter> = list().filter_map(|s| status_for(&s)).collect();
                if s.is_empty() {
                    return false;
                }
                self.statuses.extend(s);
            }
            "size" => {
                let Some((lo, hi)) = size_range(val) else { return false };
                if lo.is_some() {
                    self.min_size = lo;
                }
                if hi.is_some() {
                    self.max_size = hi;
                }
            }
            "after" | "since" | "added" => {
                let Some(t) = date(val, now) else { return false };
                self.after = Some(t);
            }
            "before" => {
                let Some(t) = date(val, now) else { return false };
                self.before = Some(t);
            }
            _ => return false,
        }
        true
    }

    pub fn is_empty(&self) -> bool {
        *self == Query::default()
    }

    /// Words long enough for a trigram index (3+ characters).
    pub fn indexable_words(&self) -> impl Iterator<Item = &str> {
        self.words.iter().map(String::as_str).filter(|w| w.chars().count() >= 3)
    }

    pub fn matches(&self, d: &DownloadInfo) -> bool {
        let name = d.file_name.as_deref().unwrap_or("").to_lowercase();
        let url = d.url.to_lowercase();
        let has = |w: &String| name.contains(w.as_str()) || url.contains(w.as_str());
        if !self.words.iter().all(has) || self.not_words.iter().any(has) {
            return false;
        }
        if !self.sites.is_empty() {
            let h = host_of(&url);
            let h = h.strip_prefix("www.").unwrap_or(&h);
            if !self.sites.iter().any(|s| h == s || h.ends_with(&format!(".{s}"))) {
                return false;
            }
        }
        if !self.exts.is_empty() {
            let ext = name.rsplit_once('.').map(|(_, e)| e).unwrap_or("");
            if !self.exts.iter().any(|e| e == ext) {
                return false;
            }
        }
        if !self.categories.is_empty() && !self.categories.iter().any(|c| c.eq_ignore_ascii_case(&d.category)) {
            return false;
        }
        if !self.statuses.is_empty() && !self.statuses.iter().any(|s| s.matches(d.status)) {
            return false;
        }
        if self.min_size.is_some() || self.max_size.is_some() {
            let Some(size) = d.total else { return false };
            if self.min_size.is_some_and(|m| size < m) || self.max_size.is_some_and(|m| size > m) {
                return false;
            }
        }
        if self.after.is_some_and(|t| d.created_at < t) || self.before.is_some_and(|t| d.created_at >= t) {
            return false;
        }
        true
    }
}

struct Token {
    text: String,
    quoted: bool,
}

impl Token {
    fn strip_prefix(&self, p: char) -> Option<&str> {
        self.text.strip_prefix(p)
    }
}

fn tokens(text: &str) -> Vec<Token> {
    let mut out = Vec::new();
    let mut cur = String::new();
    let mut in_quote = false;
    for c in text.chars() {
        match c {
            '"' => {
                if in_quote || !cur.is_empty() {
                    out.push(Token { text: std::mem::take(&mut cur), quoted: in_quote });
                }
                in_quote = !in_quote;
            }
            c if c.is_whitespace() && !in_quote => {
                if !cur.is_empty() {
                    out.push(Token { text: std::mem::take(&mut cur), quoted: false });
                }
            }
            c => cur.push(c),
        }
    }
    if !cur.is_empty() {
        out.push(Token { text: cur, quoted: in_quote });
    }
    out
}

fn category_for(s: &str) -> Option<&'static str> {
    Some(match s {
        "video" | "videos" | "movie" | "movies" => "Video",
        "music" | "audio" | "song" | "songs" => "Music",
        "image" | "images" | "picture" | "pictures" | "photo" | "photos" => "Images",
        "document" | "documents" | "doc" | "docs" => "Documents",
        "program" | "programs" | "app" | "apps" | "software" => "Programs",
        "archive" | "archives" | "compressed" | "zip" => "Compressed",
        "general" | "other" => "General",
        _ => return None,
    })
}

fn status_for(s: &str) -> Option<StatusFilter> {
    Some(match s {
        "done" | "completed" | "complete" | "finished" => StatusFilter::Completed,
        "failed" | "error" | "errors" => StatusFilter::Failed,
        "paused" | "stopped" => StatusFilter::Paused,
        "queued" | "waiting" => StatusFilter::Queued,
        "active" | "downloading" | "running" => StatusFilter::Active,
        "unfinished" | "incomplete" => StatusFilter::Unfinished,
        _ => return None,
    })
}

/// `>1GB`, `>=1GB`, `<10MB`, `100MB..2GB`, or a bare `700MB` (= at least).
fn size_range(v: &str) -> Option<(Option<u64>, Option<u64>)> {
    if let Some((a, b)) = v.split_once("..") {
        let lo = if a.is_empty() { None } else { Some(size(a)?) };
        let hi = if b.is_empty() { None } else { Some(size(b)?) };
        return Some((lo, hi));
    }
    if let Some(r) = v.strip_prefix(">=").or_else(|| v.strip_prefix('>')) {
        return Some((Some(size(r)?), None));
    }
    if let Some(r) = v.strip_prefix("<=").or_else(|| v.strip_prefix('<')) {
        return Some((None, Some(size(r)?)));
    }
    Some((Some(size(v)?), None))
}

pub fn size(v: &str) -> Option<u64> {
    let v = v.trim().to_ascii_lowercase().replace(',', ".");
    let split = v.find(|c: char| !(c.is_ascii_digit() || c == '.')).unwrap_or(v.len());
    let (num, unit) = v.split_at(split);
    let n: f64 = num.parse().ok().filter(|n: &f64| n.is_finite() && *n >= 0.0)?;
    let mul = match unit.trim() {
        "" | "b" => 1u64,
        "k" | "kb" | "kib" => 1 << 10,
        "m" | "mb" | "mib" => 1 << 20,
        "g" | "gb" | "gib" => 1 << 30,
        "t" | "tb" | "tib" => 1 << 40,
        _ => return None,
    };
    Some((n * mul as f64).round() as u64)
}

/// `YYYY-MM-DD` (UTC midnight), `today`, `yesterday`, or `N` + `h`/`d`/`w`/`m`(months ≈ 30 d)/`y` ago.
fn date(v: &str, now: i64) -> Option<i64> {
    let v = v.to_ascii_lowercase();
    match v.as_str() {
        "today" => return Some(now - now.rem_euclid(DAY_MS)),
        "yesterday" => return Some(now - now.rem_euclid(DAY_MS) - DAY_MS),
        _ => {}
    }
    if let Some(last) = v.chars().last().filter(|c| c.is_ascii_alphabetic()) {
        let n: i64 = v[..v.len() - 1].parse().ok()?;
        let unit = match last {
            'h' => 3_600_000,
            'd' => DAY_MS,
            'w' => 7 * DAY_MS,
            'm' => 30 * DAY_MS,
            'y' => 365 * DAY_MS,
            _ => return None,
        };
        return Some(now - n.checked_mul(unit)?);
    }
    let mut it = v.split('-');
    let y: i64 = it.next()?.parse().ok()?;
    let m: i64 = it.next().map_or(Some(1), |s| s.parse().ok())?;
    let d: i64 = it.next().map_or(Some(1), |s| s.parse().ok())?;
    if it.next().is_some() || !(1..=12).contains(&m) || !(1..=31).contains(&d) {
        return None;
    }
    Some(days_from_civil(y, m, d) * DAY_MS)
}

/// Days since 1970-01-01 (Howard Hinnant's algorithm).
fn days_from_civil(y: i64, m: i64, d: i64) -> i64 {
    let y = if m <= 2 { y - 1 } else { y };
    let era = y.div_euclid(400);
    let yoe = y - era * 400;
    let mp = (m + 9) % 12;
    let doy = (153 * mp + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

fn host_of(url: &str) -> String {
    let rest = url.split_once("://").map_or(url, |(_, r)| r);
    let authority = rest.split(['/', '?', '#']).next().unwrap_or("");
    let host = authority.rsplit_once('@').map_or(authority, |(_, h)| h);
    host.split(':').next().unwrap_or(host).to_ascii_lowercase()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn dl(name: &str, url: &str, size: Option<u64>, status: Status, cat: &str, created: i64) -> DownloadInfo {
        DownloadInfo {
            id: 1,
            url: url.into(),
            file_name: Some(name.into()),
            file_path: None,
            dest_dir: String::new(),
            status,
            total: size,
            downloaded: 0,
            speed: 0.0,
            eta_secs: None,
            connections: 0,
            resumable: true,
            error: None,
            category: cat.into(),
            created_at: created,
            completed_at: None,
            source: None,
            kind: "http".into(),
            queue: "main".into(),
            needs_link: false,
            page_url: None,
            needs_login: None,
            speed_limit: None,
        }
    }

    const NOW: i64 = 1_795_000_000_000; // 2026-11-18-ish

    #[test]
    fn parses_filters_and_words() {
        let q = Query::parse(r#"ubuntu "desktop amd64" -beta site:www.Ubuntu.com ext:.ISO,img size:>1GB is:done"#, NOW);
        assert_eq!(q.words, ["ubuntu", "desktop amd64"]);
        assert_eq!(q.not_words, ["beta"]);
        assert_eq!(q.sites, ["ubuntu.com"]);
        assert_eq!(q.exts, ["iso", "img"]);
        assert_eq!(q.min_size, Some(1 << 30));
        assert_eq!(q.statuses, [StatusFilter::Completed]);
        // Unknown keys and links stay words.
        let q = Query::parse("https://example.com/a foo:bar", NOW);
        assert_eq!(q.words, ["https://example.com/a", "foo:bar"]);
        assert!(Query::parse("   ", NOW).is_empty());
        // A bad filter value falls back to a word instead of being dropped.
        assert_eq!(Query::parse("size:huge type:nonsense", NOW).words, ["size:huge", "type:nonsense"]);
    }

    #[test]
    fn sizes_and_dates() {
        assert_eq!(size("1.5GB"), Some(1_610_612_736));
        assert_eq!(size("1,5 mb"), Some(1_572_864));
        assert_eq!(size("700"), Some(700));
        assert_eq!(size("5 parsecs"), None);
        assert_eq!(size_range("100MB..2GB"), Some((Some(100 << 20), Some(2 << 30))));
        assert_eq!(size_range("..2GB"), Some((None, Some(2 << 30))));
        assert_eq!(size_range("<=10k"), Some((None, Some(10 << 10))));
        assert_eq!(date("1970-01-02", NOW), Some(DAY_MS));
        assert_eq!(date("2026-11-01", NOW), Some(1_793_491_200_000));
        assert_eq!(date("2026-11", NOW), Some(1_793_491_200_000));
        assert_eq!(date("7d", NOW), Some(NOW - 7 * DAY_MS));
        assert_eq!(date("2026-13-01", NOW), None);
        assert_eq!(date("today", NOW).map(|t| t % DAY_MS), Some(0));
    }

    #[test]
    fn matching() {
        let iso = dl("ubuntu-26.04-desktop-amd64.iso", "https://releases.ubuntu.com/26.04/x.iso", Some(6 << 30), Status::Completed, "Compressed", NOW - 2 * DAY_MS);
        let pdf = dl("Annual Report.pdf", "https://cdn.example.org/r.pdf?x=1", Some(2 << 20), Status::Failed, "Documents", NOW - 40 * DAY_MS);
        let unknown = dl("stream.m3u8", "https://video.example.org/live", None, Status::Paused, "Video", NOW);
        let m = |q: &str, d: &DownloadInfo| Query::parse(q, NOW).matches(d);
        assert!(m("", &iso));
        assert!(m("UBUNTU amd64", &iso));
        assert!(!m("ubuntu -amd64", &iso));
        assert!(m("\"desktop-amd64\"", &iso));
        assert!(m("site:ubuntu.com", &iso) && !m("site:buntu.com", &iso));
        assert!(m("site:example.org", &pdf));
        assert!(m("ext:pdf,doc", &pdf) && !m("ext:pdf", &iso));
        assert!(m("type:docs", &pdf) && m("in:Documents", &pdf) && !m("type:video", &pdf));
        assert!(m("size:>1GB", &iso) && !m("size:>1GB", &pdf));
        assert!(m("size:1MB..10MB", &pdf));
        assert!(!m("size:>1", &unknown), "unknown sizes never match a size filter");
        assert!(m("is:failed", &pdf) && m("is:unfinished", &pdf) && !m("is:unfinished", &iso));
        assert!(m("is:failed,done", &iso));
        assert!(m("after:7d", &iso) && !m("after:7d", &pdf));
        assert!(m("before:30d", &pdf) && !m("before:30d", &iso));
        assert!(m("report is:failed site:example.org", &pdf));
    }
}
