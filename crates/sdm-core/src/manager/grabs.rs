//! Link Grabber: lists of links the user picks from before anything is added. The
//! service keeps each open list, checks every link online (size, file or web page,
//! browser check, offline) and adds the chosen ones as one batch.

use super::{Manager, ManagerError, Result};
use sdm_proto::grab::{Grab, GrabAdd, GrabInfo, GrabLink, origin_of};
use sdm_proto::{AddRequest, BatchResult, Event, PostAction};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;
use tokio::sync::{Semaphore, mpsc};
use tokio_util::sync::CancellationToken;

/// Checks running at once, in total and per host (file hosts often allow few).
const CHECKS_AT_ONCE: usize = 16;
const CHECKS_PER_HOST: usize = 4;
/// Links per grab (the extension caps at the same number).
pub const MAX_LINKS: usize = 5000;
/// A web page is smaller than this; anything bigger is a file whatever its type says.
const PAGE_MAX: u64 = 4 << 20;

static NEXT_ID: AtomicU64 = AtomicU64::new(1);

pub(super) struct Open {
    grab: Grab,
    cancel: CancellationToken,
    /// Files outside (min, max) bytes are unchecked once their size is known.
    limits: SizeLimits,
    /// Shared by every batch of checks of this grab (a crawl adds links in batches).
    slots: Arc<Slots>,
}

pub(super) type SizeLimits = (Option<u64>, Option<u64>);

/// How many checks may run: in all, and per host.
struct Slots {
    all: Arc<Semaphore>,
    hosts: parking_lot::Mutex<HashMap<String, Arc<Semaphore>>>,
}

impl Slots {
    fn new() -> Self {
        Slots { all: Arc::new(Semaphore::new(CHECKS_AT_ONCE)), hosts: Default::default() }
    }

    fn host(&self, host: &str) -> Arc<Semaphore> {
        self.hosts.lock().entry(host.to_string()).or_insert_with(|| Arc::new(Semaphore::new(CHECKS_PER_HOST))).clone()
    }
}

/// What every check of one grab sends along.
#[derive(Clone)]
struct CheckContext {
    page: Option<String>,
    cookies: BTreeMap<String, String>,
    user_agent: Option<String>,
    limits: SizeLimits,
    slots: Arc<Slots>,
    cancel: CancellationToken,
}

#[derive(Default)]
pub(super) struct Grabs {
    open: HashMap<u64, Open>,
}

impl Manager {
    /// Show links in the Link Grabber and start checking them. Returns the grab's id.
    pub fn open_grab(self: &Arc<Self>, g: Grab) -> Result<u64> {
        self.open_grab_limited(g, (None, None))
    }

    /// [`Manager::open_grab`] with size limits. A grab whose source is still collecting
    /// (`busy`) may start empty; [`Manager::grab_more`] appends to it.
    pub(super) fn open_grab_limited(self: &Arc<Self>, mut g: Grab, limits: SizeLimits) -> Result<u64> {
        let mut seen = HashSet::new();
        g.links = take_new(std::mem::take(&mut g.links), &mut seen, MAX_LINKS);
        if g.links.is_empty() && g.busy.is_none() {
            return Err(ManagerError::Other("no links to add".into()));
        }
        g.id = NEXT_ID.fetch_add(1, Ordering::Relaxed);
        let cancel = CancellationToken::new();
        let slots = Arc::new(Slots::new());
        self.grabs.lock().open.insert(g.id, Open { grab: g.clone(), cancel: cancel.clone(), limits, slots });
        self.emit(Event::Grab { grab: g.clone() });
        self.start_checks(g.id, 0, g.links);
        Ok(g.id)
    }

    /// Append links to a grab whose source is still collecting, and say what it is doing
    /// (`busy` None = done). Returns false once the user closed the grab.
    pub(super) fn grab_more(self: &Arc<Self>, id: u64, links: Vec<GrabLink>, busy: Option<String>) -> bool {
        let (start, added) = {
            let mut grabs = self.grabs.lock();
            let Some(o) = grabs.open.get_mut(&id) else { return false };
            let mut seen: HashSet<String> = o.grab.links.iter().map(|l| l.url.clone()).collect();
            let room = MAX_LINKS.saturating_sub(o.grab.links.len());
            let added = take_new(links, &mut seen, room);
            let start = o.grab.links.len();
            o.grab.links.extend(added.iter().cloned());
            o.grab.busy = busy.clone();
            (start, added)
        };
        self.emit(Event::GrabMore { id, links: added.clone(), busy });
        self.start_checks(id, start, added);
        true
    }

    /// The cancel token of an open grab (fires when the user closes it).
    pub(super) fn grab_cancel(&self, id: u64) -> Option<CancellationToken> {
        self.grabs.lock().open.get(&id).map(|o| o.cancel.clone())
    }

    /// Check `links` (the grab's links from index `start` on).
    fn start_checks(self: &Arc<Self>, id: u64, start: usize, links: Vec<GrabLink>) {
        if links.is_empty() {
            return;
        }
        let ctx = {
            let grabs = self.grabs.lock();
            let Some(o) = grabs.open.get(&id) else { return };
            CheckContext {
                page: o.grab.page.clone(),
                cookies: o.grab.cookies.clone(),
                user_agent: o.grab.user_agent.clone(),
                limits: o.limits,
                slots: o.slots.clone(),
                cancel: o.cancel.clone(),
            }
        };
        let me = self.clone();
        tokio::spawn(async move { me.check_links(id, start, links, ctx).await });
    }

    /// Grabs still open (for a UI that just connected).
    pub fn pending_grabs(&self) -> Vec<Grab> {
        let mut v: Vec<Grab> = self.grabs.lock().open.values().map(|o| o.grab.clone()).collect();
        v.sort_by_key(|g| g.id);
        v
    }

    /// The dialog was closed: stop checking its links.
    pub fn close_grab(&self, id: u64) {
        if let Some(o) = self.grabs.lock().open.remove(&id) {
            o.cancel.cancel();
        }
    }

    /// Add the chosen links of a grab as one batch and close it.
    pub fn add_from_grab(&self, a: GrabAdd) -> Result<BatchResult> {
        let g = self.grabs.lock().open.get(&a.id).map(|o| o.grab.clone()).ok_or_else(|| ManagerError::Other("this link list is no longer open".into()))?;
        let settings = self.settings();
        let post = if a.extract { vec![PostAction::Extract { delete_archive: settings.delete_archive_after_extract }] } else { Vec::new() };
        let source = if g.source.is_empty() { "ui".to_string() } else { g.source.clone() };
        let reqs: Vec<AddRequest> = a
            .indices
            .iter()
            .filter_map(|&i| g.links.get(i))
            .map(|l| {
                // A video page: yt-dlp names the file (the title is shown until it starts).
                let media = l.kind == "media";
                let folder = a.folder.clone().filter(|f| !f.trim().is_empty());
                let dest_dir = match l.folder.as_deref().map(safe_subfolder).filter(|s| !s.is_empty()) {
                    Some(sub) => Some(super::resolve_folder(folder.as_deref().unwrap_or(&settings.download_dir), &sub)),
                    None => folder,
                };
                AddRequest {
                    url: l.url.clone(),
                    file_name: if media { None } else { l.name.clone() },
                    title: if media { l.name.clone() } else { None },
                    kind: media.then(|| "media".to_string()),
                    checksum: l.checksum.clone(),
                    referer: g.page.clone(),
                    cookies: origin_of(&l.url).and_then(|o| g.cookies.get(&o).cloned()),
                    user_agent: g.user_agent.clone(),
                    dest_dir,
                    queue: a.queue.clone(),
                    start: a.start,
                    source: Some(source.clone()),
                    // The dialog is the confirmation; links already listed are skipped.
                    confirm: Some(false),
                    on_duplicate: Some("skip".into()),
                    post: post.clone(),
                    ..Default::default()
                }
            })
            .collect();
        if reqs.is_empty() {
            return Err(ManagerError::Other("no links chosen".into()));
        }
        let r = self.add_batch(reqs);
        self.close_grab(a.id);
        Ok(r)
    }

    async fn check_links(self: Arc<Self>, id: u64, start: usize, links: Vec<GrabLink>, ctx: CheckContext) {
        let (tx, mut rx) = mpsc::unbounded_channel::<GrabInfo>();
        for (n, link) in links.into_iter().enumerate() {
            let index = start + n;
            // Known from the source (a video page, a model hub's list): no request needed.
            if link.kind == "media" || link.size.is_some() {
                let info = GrabInfo { index, state: "file".into(), size: link.size, ..Default::default() };
                let _ = tx.send(apply_limits(info, ctx.limits));
                continue;
            }
            let host = origin_of(&link.url).unwrap_or_default();
            let per_host = ctx.slots.host(&host);
            let mut headers = Vec::new();
            if let Some(p) = &ctx.page {
                headers.push(("Referer".to_string(), p.clone()));
            }
            if let Some(c) = ctx.cookies.get(&host) {
                headers.push(("Cookie".to_string(), c.clone()));
            }
            if let Some(ua) = &ctx.user_agent {
                headers.push(("User-Agent".to_string(), ua.clone()));
            }
            let (url, me, all, tx, cancel, limits) = (link.url, self.clone(), ctx.slots.all.clone(), tx.clone(), ctx.cancel.clone(), ctx.limits);
            tokio::spawn(async move {
                let check = async {
                    let _a = all.acquire().await.ok()?;
                    let _h = per_host.acquire().await.ok()?;
                    if me.network_held() {
                        return Some(GrabInfo { index, state: "error".into(), note: Some(super::NET_HELD.into()), ..Default::default() });
                    }
                    let client = me.client_for_url(&url);
                    let r = tokio::time::timeout(Duration::from_secs(20), sdm_engine::probe(&client, &url, &headers)).await;
                    Some(apply_limits(classify(index, r), limits))
                };
                tokio::select! {
                    info = check => if let Some(info) = info { let _ = tx.send(info); },
                    _ = cancel.cancelled() => {}
                }
            });
        }
        drop(tx);
        // Batch results so a list of thousands doesn't flood the UI.
        let mut batch = Vec::new();
        let mut tick = tokio::time::interval(Duration::from_millis(300));
        loop {
            tokio::select! {
                info = rx.recv() => match info {
                    Some(i) => batch.push(i),
                    None => break,
                },
                _ = tick.tick() => {
                    if !batch.is_empty() {
                        self.emit(Event::GrabInfo { id, infos: std::mem::take(&mut batch) });
                    }
                }
                _ = ctx.cancel.cancelled() => return,
            }
        }
        if !batch.is_empty() {
            self.emit(Event::GrabInfo { id, infos: batch });
        }
    }
}

/// Links not seen before (and that SDM can download), at most `room` of them.
fn take_new(links: Vec<GrabLink>, seen: &mut HashSet<String>, room: usize) -> Vec<GrabLink> {
    links.into_iter().filter(|l| sdm_proto::is_download_url(&l.url) && seen.insert(l.url.clone())).take(room).collect()
}

/// A link's sub-folder made safe: relative, no `..`, each part a valid folder name.
fn safe_subfolder(s: &str) -> String {
    s.split(['/', '\\'])
        .map(str::trim)
        .filter(|p| !p.is_empty() && *p != "." && *p != "..")
        .map(sdm_engine::filename::sanitize)
        .filter(|p| !p.is_empty())
        .collect::<Vec<_>>()
        .join(std::path::MAIN_SEPARATOR_STR)
}

/// A file outside the size limits is reported as "skipped" (the dialog unchecks it).
fn apply_limits(mut info: GrabInfo, (min, max): SizeLimits) -> GrabInfo {
    if info.state != "file" {
        return info;
    }
    let Some(size) = info.size else { return info };
    let note = match (min, max) {
        (Some(m), _) if size < m => format!("smaller than {}", human(m)),
        (_, Some(m)) if size > m => format!("larger than {}", human(m)),
        _ => return info,
    };
    info.state = "skipped".into();
    info.note = Some(note);
    info
}

fn human(n: u64) -> String {
    const U: [&str; 5] = ["B", "KB", "MB", "GB", "TB"];
    let mut v = n as f64;
    let mut i = 0;
    while v >= 1024.0 && i < U.len() - 1 {
        v /= 1024.0;
        i += 1;
    }
    if i == 0 { format!("{n} B") } else { format!("{v:.1} {}", U[i]) }
}

/// Turn a probe result into what the dialog shows.
fn classify(index: usize, r: std::result::Result<sdm_engine::Result<sdm_engine::ProbeInfo>, tokio::time::error::Elapsed>) -> GrabInfo {
    let info = |state: &str, note: Option<String>| GrabInfo { index, state: state.into(), note, ..Default::default() };
    match r {
        Err(_) => info("error", Some("no answer within 20 s".into())),
        Ok(Ok(p)) => {
            let html = p
                .content_type
                .as_deref()
                .and_then(|c| c.split(';').next())
                .is_some_and(|c| c.trim().eq_ignore_ascii_case("text/html") || c.trim().eq_ignore_ascii_case("application/xhtml+xml"));
            if html && p.total.is_none_or(|t| t <= PAGE_MAX) {
                GrabInfo { index, state: "page".into(), size: None, name: None, note: Some("web page".into()) }
            } else {
                GrabInfo { index, state: "file".into(), size: p.total, name: Some(p.file_name).filter(|n| !n.is_empty()), note: None }
            }
        }
        Ok(Err(e)) => match e {
            sdm_engine::Error::BrowserCheck(_) => info("check", Some("browser check: needs a click in the browser".into())),
            sdm_engine::Error::LinkExpired(404 | 410) => info("offline", Some("not found".into())),
            e => info("error", Some(e.to_string())),
        },
    }
}
