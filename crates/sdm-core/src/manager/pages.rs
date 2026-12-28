//! Download pages in the browser: rows that wait for a link (a file host's page, a
//! browser check, an expired signed link) are fixed by opening their page and clicking
//! Download; the captured file then fills the row (see `Manager::waiting_for`).
//!
//! "Open pages" walks a selection a few pages at a time: it opens the next page each time
//! one of the open ones gets its file. Nothing is clicked for the user.

use super::{Manager, ManagerError, Result};
use sdm_proto::{DownloadId, Event};
use std::collections::VecDeque;

/// Opens a link in the user's browser (set by the service).
pub type UrlOpener = fn(&str) -> std::io::Result<()>;

/// Most pages open at the same time.
pub const MAX_AT_ONCE: usize = 5;

#[derive(Debug, Default)]
pub(super) struct Pages {
    queue: VecDeque<DownloadId>,
    open: Vec<DownloadId>,
    at_once: usize,
}

impl Manager {
    pub fn set_url_opener(&self, f: UrlOpener) {
        *self.url_opener.write() = Some(f);
    }

    /// Open the page a row came from in the browser.
    pub fn open_page(&self, id: DownloadId) -> Result<()> {
        let url = self.page_for(id)?;
        let parsed = url::Url::parse(&url).map_err(|e| ManagerError::InvalidUrl(e.to_string()))?;
        if !matches!(parsed.scheme(), "http" | "https") {
            return Err(ManagerError::InvalidUrl(format!("unsupported scheme {}", parsed.scheme())));
        }
        let open = (*self.url_opener.read()).ok_or_else(|| ManagerError::Other("no browser to open pages in".into()))?;
        open(parsed.as_str()).map_err(|e| ManagerError::Other(format!("could not open the browser: {e}")))
    }

    /// Open the pages of the waiting rows among `ids`, at most `at_once` at a time.
    /// Returns how many rows were taken (rows that don't wait for a link are skipped).
    pub fn open_pages(&self, ids: &[DownloadId], at_once: usize) -> Result<usize> {
        let waiting = self.waiting_rows(ids);
        if waiting.is_empty() {
            return Err(ManagerError::Other("none of these downloads is waiting for its page".into()));
        }
        {
            let mut p = self.pages.lock();
            p.at_once = at_once.clamp(1, MAX_AT_ONCE);
            for &id in &waiting {
                if !p.open.contains(&id) && !p.queue.contains(&id) {
                    p.queue.push_back(id);
                }
            }
        }
        self.pages_step();
        Ok(waiting.len())
    }

    /// Stop opening pages; pages already open stay open.
    pub fn stop_pages(&self) {
        {
            let mut p = self.pages.lock();
            p.queue.clear();
            p.open.clear();
        }
        self.emit(Event::Pages { open: 0, waiting: 0 });
    }

    /// (pages open now, pages still to open).
    pub fn pages_state(&self) -> (usize, usize) {
        let p = self.pages.lock();
        (p.open.len(), p.queue.len())
    }

    fn waiting_rows(&self, ids: &[DownloadId]) -> Vec<DownloadId> {
        let entries = self.entries.lock();
        ids.iter()
            .copied()
            .filter(|id| entries.get(id).is_some_and(|e| !e.removed && e.rec.info.needs_link))
            .collect()
    }

    /// Forget open pages whose row got its file (or went away), and open the next ones.
    pub(super) fn pages_step(&self) {
        let tracked: Vec<DownloadId> = {
            let p = self.pages.lock();
            if p.open.is_empty() && p.queue.is_empty() {
                return;
            }
            p.open.iter().chain(p.queue.iter()).copied().collect()
        };
        let still = self.waiting_rows(&tracked);
        let (to_open, open, waiting) = {
            let mut p = self.pages.lock();
            p.open.retain(|id| still.contains(id));
            p.queue.retain(|id| still.contains(id));
            let mut to_open = Vec::new();
            while p.open.len() < p.at_once.max(1) {
                let Some(id) = p.queue.pop_front() else { break };
                p.open.push(id);
                to_open.push(id);
            }
            (to_open, p.open.len(), p.queue.len())
        };
        for id in to_open {
            if let Err(e) = self.open_page(id) {
                self.activity(id, e.to_string(), true);
            }
        }
        self.emit(Event::Pages { open, waiting });
    }
}
