//! Site Grabber (roadmap 5.13): read a site's pages breadth-first from a start page,
//! collect the files they link to (folder listings are just pages, so they work too) and
//! offer them in one Link Grabber list that fills while the crawl runs.
//!
//! Polite by default: the sites' `robots.txt` is obeyed, at most two pages per host are
//! read at once with a pause between requests, and the crawl stops when the list is
//! closed (or added).

mod html;
mod robots;

use super::{Manager, ManagerError, Result};
use html::Kind;
use robots::Robots;
use sdm_engine::reqwest;
use sdm_proto::grab::{CRAWL_MAX_DEPTH, CRAWL_MAX_PAGES, CrawlOptions, Grab, GrabLink};
use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::sync::Semaphore;
use tokio::task::JoinSet;
use tokio_util::sync::CancellationToken;
use url::Url;

/// Pages read at once from one host, and the pause between two requests to it.
const PER_HOST: usize = 2;
const PAUSE: Duration = Duration::from_millis(200);
/// Longest `Crawl-delay` honoured.
const MAX_DELAY: Duration = Duration::from_secs(10);
/// Pages read at once in all.
const AT_ONCE: usize = 6;
/// Pages bigger than this are cut off.
const PAGE_MAX: usize = 4 << 20;
/// How often found files are passed to the open list.
const FLUSH_EVERY: Duration = Duration::from_millis(400);

/// Extensions of web pages: followed, never offered.
const PAGE_EXTS: &[&str] = &["htm", "html", "xhtml", "shtml", "php", "php3", "asp", "aspx", "jsp", "jspx", "cgi", "pl", "cfm"];

impl Manager {
    /// Crawl a site from `start` and list the files found in the Link Grabber (the list
    /// opens at once and fills while pages are read). Returns the grab's id; closing it
    /// stops the crawl.
    pub fn crawl(self: &Arc<Self>, start: &str, opts: CrawlOptions) -> Result<u64> {
        let mut url = Url::parse(start.trim()).map_err(|e| ManagerError::InvalidUrl(e.to_string()))?;
        if !matches!(url.scheme(), "http" | "https") || url.host_str().is_none() {
            return Err(ManagerError::InvalidUrl("a site grab starts from an http(s) page".into()));
        }
        url.set_fragment(None);
        super::sources::network_check(self)?;
        let mut opts = opts;
        opts.depth = opts.depth.min(CRAWL_MAX_DEPTH);
        opts.max_pages = if opts.max_pages == 0 { 200 } else { opts.max_pages.min(CRAWL_MAX_PAGES) };
        let host = url.host_str().unwrap_or_default().to_string();
        let grab = Grab {
            page: Some(url.to_string()),
            title: Some(format!("Files on {host}")),
            source: "ui".into(),
            busy: Some(format!("Reading {url}…")),
            ..Default::default()
        };
        let id = self.open_grab_limited(grab, (opts.min_size, opts.max_size))?;
        let cancel = self.grab_cancel(id).unwrap_or_default();
        let c = Arc::new(Crawl::new(self.clone(), id, url, opts, cancel));
        tokio::spawn(async move { c.run().await });
        Ok(id)
    }
}

/// One host's request gate: a few at once, spaced out.
struct Gate {
    slots: Semaphore,
    next: parking_lot::Mutex<Instant>,
    pause: Duration,
}

struct Crawl {
    m: Arc<Manager>,
    id: u64,
    start: Url,
    /// The start host without `www.`.
    site: String,
    opts: CrawlOptions,
    cancel: CancellationToken,
    robots: tokio::sync::Mutex<HashMap<String, Arc<Robots>>>,
    gates: parking_lot::Mutex<HashMap<String, Arc<Gate>>>,
}

/// What reading a link gave.
enum Fetched {
    Page { url: Url, page: html::Page },
    /// Not a web page: a file.
    File,
    /// Not read (robots.txt, an error, another site's page we don't follow).
    Skip,
}

struct Item {
    url: Url,
    depth: u32,
    /// A page on another site, read one hop away: its pages aren't followed.
    offsite: bool,
}

fn bare_host(u: &Url) -> String {
    let h = u.host_str().unwrap_or("").to_ascii_lowercase();
    h.strip_prefix("www.").map(str::to_string).unwrap_or(h)
}

/// The last path segment, percent-decoded ("" for a folder).
fn file_name(u: &Url) -> String {
    let last = u.path_segments().and_then(|mut s| s.next_back()).unwrap_or("");
    percent_encoding::percent_decode_str(last).decode_utf8_lossy().into_owned()
}

/// Some(true) = a file by its extension, Some(false) = a page or folder, None = can't tell.
fn looks_like_file(u: &Url) -> Option<bool> {
    let name = file_name(u);
    if name.is_empty() {
        return Some(false);
    }
    let (stem, ext) = name.rsplit_once('.')?;
    let ext = ext.to_ascii_lowercase();
    if stem.is_empty() || ext.is_empty() || ext.len() > 8 || !ext.chars().all(|c| c.is_ascii_alphanumeric()) {
        return None;
    }
    Some(!PAGE_EXTS.contains(&ext.as_str()))
}

/// Wildcard match (`*`, `?`), ignoring case.
fn wild(pat: &str, s: &str) -> bool {
    let (p, s): (Vec<char>, Vec<char>) = (pat.to_lowercase().chars().collect(), s.to_lowercase().chars().collect());
    let (mut pi, mut si) = (0, 0);
    let mut star: Option<(usize, usize)> = None;
    while si < s.len() {
        if pi < p.len() && (p[pi] == '?' || p[pi] == s[si]) {
            pi += 1;
            si += 1;
        } else if pi < p.len() && p[pi] == '*' {
            star = Some((pi, si));
            pi += 1;
        } else if let Some((sp, ss)) = star {
            pi = sp + 1;
            si = ss + 1;
            star = Some((sp, ss + 1));
        } else {
            return false;
        }
    }
    p[pi..].iter().all(|&c| c == '*')
}

/// Does a user's mask match this link? With a `/` it is matched against the whole link,
/// otherwise against the file name; a bare word is a file type (`zip`, `.zip`).
fn mask_matches(mask: &str, u: &Url) -> bool {
    let mask = mask.trim();
    if mask.contains('/') {
        return wild(mask, u.as_str());
    }
    let name = file_name(u);
    if mask.contains(['*', '?']) {
        return wild(mask, &name);
    }
    let ext = mask.trim_start_matches('.');
    if mask.starts_with('.') || !mask.contains('.') {
        return name.to_ascii_lowercase().ends_with(&format!(".{}", ext.to_ascii_lowercase()));
    }
    name.eq_ignore_ascii_case(mask)
}

impl Crawl {
    fn new(m: Arc<Manager>, id: u64, start: Url, opts: CrawlOptions, cancel: CancellationToken) -> Self {
        let site = bare_host(&start);
        Crawl { m, id, start, site, opts, cancel, robots: Default::default(), gates: Default::default() }
    }

    fn in_site(&self, u: &Url) -> bool {
        let h = bare_host(u);
        h == self.site || (self.opts.subdomains && h.ends_with(&format!(".{}", self.site)))
    }

    fn excluded(&self, u: &Url) -> bool {
        self.opts.exclude.iter().any(|m| mask_matches(m, u))
    }

    /// Is a found file offered (masks; the site unless other sites are allowed)?
    fn wanted_file(&self, u: &Url) -> bool {
        (self.in_site(u) || !self.opts.same_site)
            && !self.excluded(u)
            && (self.opts.include.is_empty() || self.opts.include.iter().any(|m| mask_matches(m, u)))
    }

    async fn robots_for(&self, u: &Url) -> Arc<Robots> {
        let origin = u.origin().ascii_serialization();
        let mut cache = self.robots.lock().await;
        if let Some(r) = cache.get(&origin) {
            return r.clone();
        }
        let r = Arc::new(self.read_robots(&origin).await);
        cache.insert(origin, r.clone());
        r
    }

    async fn read_robots(&self, origin: &str) -> Robots {
        let url = format!("{origin}/robots.txt");
        let client = self.m.client_for_url(&url);
        let get = async {
            let r = client.get(&url).send().await?;
            let status = r.status();
            if status.is_server_error() {
                return Ok::<_, reqwest::Error>(Robots::deny_all());
            }
            if !status.is_success() {
                return Ok(Robots::allow_all());
            }
            let body = r.bytes().await?;
            Ok(Robots::parse(&String::from_utf8_lossy(&body[..body.len().min(512 << 10)])))
        };
        match tokio::time::timeout(Duration::from_secs(15), get).await {
            Ok(Ok(r)) => r,
            _ => Robots::allow_all(),
        }
    }

    /// May this link be read (robots.txt)?
    async fn allowed(&self, u: &Url) -> bool {
        if !self.opts.robots {
            return true;
        }
        let path = match u.query() {
            Some(q) => format!("{}?{q}", u.path()),
            None => u.path().to_string(),
        };
        self.robots_for(u).await.allowed(&path)
    }

    fn gate(&self, u: &Url, delay: Option<f64>) -> Arc<Gate> {
        let pause = delay.map_or(PAUSE, |d| Duration::from_secs_f64(d).clamp(PAUSE, MAX_DELAY));
        self.gates
            .lock()
            .entry(u.host_str().unwrap_or("").to_ascii_lowercase())
            .or_insert_with(|| Arc::new(Gate { slots: Semaphore::new(PER_HOST), next: parking_lot::Mutex::new(Instant::now()), pause }))
            .clone()
    }

    /// Read one link: a page's links, or "a file".
    async fn fetch(self: Arc<Self>, url: Url) -> Fetched {
        // The kill switch holds: read nothing (the client would refuse anyway).
        if self.m.network_held() {
            return Fetched::Skip;
        }
        let robots = if self.opts.robots { Some(self.robots_for(&url).await) } else { None };
        if !self.allowed(&url).await {
            return Fetched::Skip;
        }
        let gate = self.gate(&url, robots.and_then(|r| r.delay));
        let Ok(_slot) = gate.slots.acquire().await else { return Fetched::Skip };
        let wait = {
            let mut next = gate.next.lock();
            let now = Instant::now();
            let at = (*next).max(now);
            *next = at + gate.pause;
            at - now
        };
        tokio::time::sleep(wait).await;
        let client = self.m.client_for_url(url.as_str());
        let mut req = client.get(url.clone());
        if let Some(p) = self.m.profile_for(url.as_str()) {
            for (k, v) in &p.headers {
                req = req.header(k.as_str(), v.as_str());
            }
            if let Some(ua) = p.user_agent.as_deref().filter(|u| !u.trim().is_empty()) {
                req = req.header(reqwest::header::USER_AGENT, ua);
            }
        }
        let read = async {
            let mut r = req.send().await.ok()?;
            if !r.status().is_success() {
                return Some(Fetched::Skip);
            }
            let html = r
                .headers()
                .get(reqwest::header::CONTENT_TYPE)
                .and_then(|v| v.to_str().ok())
                .and_then(|c| c.split(';').next())
                .is_some_and(|c| matches!(c.trim().to_ascii_lowercase().as_str(), "text/html" | "application/xhtml+xml"));
            if !html {
                return Some(Fetched::File);
            }
            let final_url = r.url().clone();
            let mut body = Vec::new();
            while let Ok(Some(chunk)) = r.chunk().await {
                body.extend_from_slice(&chunk);
                if body.len() >= PAGE_MAX {
                    body.truncate(PAGE_MAX);
                    break;
                }
            }
            let page = html::extract(&String::from_utf8_lossy(&body), &final_url);
            Some(Fetched::Page { url: final_url, page })
        };
        match tokio::time::timeout(Duration::from_secs(30), read).await {
            Ok(Some(f)) => f,
            _ => Fetched::Skip,
        }
    }

    async fn run(self: Arc<Self>) {
        let mut visited: HashSet<String> = HashSet::from([self.start.to_string()]);
        let mut offered: HashSet<String> = HashSet::new();
        let mut pending: Vec<GrabLink> = Vec::new();
        let mut level = vec![Item { url: self.start.clone(), depth: 0, offsite: false }];
        let mut read = 0usize;
        let mut found = 0usize;
        let mut last_flush = Instant::now();
        // Below a folder listing, stay inside its folder (its parent link goes up).
        let mut inside: Option<String> = None;
        let status = |read: usize, found: usize| format!("Reading pages: {read} read, {found} file(s) found…");
        'levels: while !level.is_empty() {
            let mut next: Vec<Item> = Vec::new();
            let mut queue = level.into_iter();
            let mut running: JoinSet<(Item, Fetched)> = JoinSet::new();
            loop {
                while running.len() < AT_ONCE && read < self.opts.max_pages {
                    let Some(item) = queue.next() else { break };
                    read += 1;
                    let me = self.clone();
                    running.spawn(async move {
                        let f = me.fetch(item.url.clone()).await;
                        (item, f)
                    });
                }
                let joined = tokio::select! {
                    j = running.join_next() => j,
                    _ = self.cancel.cancelled() => return,
                };
                let Some(Ok((item, fetched))) = joined else {
                    if running.is_empty() {
                        break;
                    }
                    continue;
                };
                let mut files: Vec<(Url, String)> = Vec::new();
                match fetched {
                    Fetched::Skip => {}
                    Fetched::File => files.push((item.url.clone(), String::new())),
                    Fetched::Page { url: page_url, page } => {
                        let listing = page.is_listing();
                        if item.depth == 0 && listing {
                            let path = page_url.path();
                            inside = Some(path[..path.rfind('/').map_or(0, |i| i + 1)].to_string());
                        }
                        // A redirect to another site: don't trust its links unless we may go there.
                        let page_in_site = self.in_site(&page_url);
                        let follow = item.depth < self.opts.depth && !item.offsite && page_in_site && !(self.opts.robots && page.nofollow);
                        for l in page.links {
                            let u = l.url;
                            let file = match l.kind {
                                Kind::Media => looks_like_file(&u) != Some(false),
                                Kind::Frame => false,
                                Kind::Link => looks_like_file(&u) == Some(true),
                            };
                            if file {
                                files.push((u, l.text));
                                continue;
                            }
                            if !follow || self.excluded(&u) {
                                continue;
                            }
                            // Sorting links of a listing (`?C=N;O=D`) and links above it.
                            if listing && u.path() == page_url.path() {
                                continue;
                            }
                            if let Some(dir) = &inside
                                && !u.path().starts_with(dir.as_str())
                                && self.in_site(&u)
                            {
                                continue;
                            }
                            let offsite = !self.in_site(&u);
                            if offsite && self.opts.same_site {
                                continue;
                            }
                            if visited.insert(u.to_string()) {
                                next.push(Item { url: u, depth: item.depth + 1, offsite });
                            }
                        }
                    }
                }
                for (u, text) in files {
                    if offered.contains(u.as_str()) || !self.wanted_file(&u) || !self.allowed(&u).await {
                        continue;
                    }
                    offered.insert(u.to_string());
                    found += 1;
                    pending.push(GrabLink { url: u.to_string(), text, kind: "link".into(), ..Default::default() });
                }
                if found >= super::MAX_LINKS {
                    break 'levels;
                }
                if last_flush.elapsed() >= FLUSH_EVERY {
                    last_flush = Instant::now();
                    if !self.m.grab_more(self.id, std::mem::take(&mut pending), Some(status(read, found))) {
                        return;
                    }
                }
            }
            if read >= self.opts.max_pages {
                break;
            }
            level = next;
        }
        if self.cancel.is_cancelled() {
            return;
        }
        tracing::info!(pages = read, files = found, start = %self.start, "site grab finished");
        self.m.grab_more(self.id, pending, None);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn u(s: &str) -> Url {
        Url::parse(s).unwrap()
    }

    #[test]
    fn files_pages_and_unknowns() {
        assert_eq!(looks_like_file(&u("http://h/a/b.zip?x=1")), Some(true));
        assert_eq!(looks_like_file(&u("http://h/a/B.TAR.GZ")), Some(true));
        assert_eq!(looks_like_file(&u("http://h/a/index.HTML")), Some(false));
        assert_eq!(looks_like_file(&u("http://h/a/")), Some(false));
        assert_eq!(looks_like_file(&u("http://h/download?id=1")), None);
        assert_eq!(looks_like_file(&u("http://h/.hidden")), None);
        assert_eq!(file_name(&u("http://h/My%20File.zip")), "My File.zip");
    }

    #[test]
    fn masks() {
        let x = u("https://h/pub/files/Setup-1.2.EXE?dl=1");
        assert!(mask_matches("*.exe", &x));
        assert!(mask_matches("exe", &x));
        assert!(mask_matches(".EXE", &x));
        assert!(mask_matches("setup-?.?.exe", &x));
        assert!(mask_matches("*/files/*", &x));
        assert!(mask_matches("Setup-1.2.exe", &x));
        assert!(!mask_matches("*.zip", &x));
        assert!(!mask_matches("*/docs/*", &x));
        assert!(!mask_matches("setup", &x));
        assert!(wild("a*b*c", "aXXbYYc") && !wild("a*b*c", "aXXbYY") && wild("*", "") && !wild("?", ""));
    }
}
