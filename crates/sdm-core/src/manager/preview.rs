//! "Watch while downloading": a download fills its file in order (and its last few MB
//! early, where many MP4s keep their index), and the service streams what is already on
//! disk to a player. Nothing locks the partial file, so finishing works as usual.

use super::{DownloadId, Manager, ManagerError, Result};
use sdm_proto::Status;
use std::path::PathBuf;

/// What of a download a player can read right now.
#[derive(Debug, Clone, PartialEq)]
pub struct PreviewSource {
    pub path: PathBuf,
    pub name: String,
    pub total: Option<u64>,
    /// Byte ranges `[from, to)` on disk, in order.
    pub readable: Vec<(u64, u64)>,
    pub complete: bool,
}

impl Manager {
    /// Switch a download to filling its file in order (restarting it if it runs) and make
    /// sure it is downloading.
    pub fn watch(&self, id: DownloadId) -> Result<()> {
        let mut entries = self.entries.lock();
        let e = entries.get_mut(&id).ok_or(ManagerError::NotFound(id))?;
        if e.rec.info.kind == "torrent" {
            return Err(ManagerError::Other("torrents are watched through watch_torrent".into()));
        }
        if e.rec.info.kind != "http" {
            return Err(ManagerError::Other("only files can be watched while they download".into()));
        }
        if e.rec.info.status == Status::Completed {
            return Ok(());
        }
        if !e.sequential {
            e.sequential = true;
            if let Some(r) = &e.run {
                // Back to the queue and straight on again, now in order.
                e.hold_for_network = true;
                r.cancel.cancel();
            }
        }
        if e.run.is_none() && e.rec.info.status != Status::Queued {
            e.rec.info.status = Status::Queued;
            e.rec.info.error = None;
            let _ = self.write_now(&e.rec);
            let info = e.rec.info.clone();
            drop(entries);
            self.emit(sdm_proto::Event::Updated { downloads: vec![info] });
        }
        self.wake.notify_one();
        Ok(())
    }

    /// [`Manager::preview_source`], torrents included (their engine is asked).
    pub async fn preview_source_any(&self, id: DownloadId) -> Result<PreviewSource> {
        let torrent = self.entries.lock().get(&id).is_some_and(|e| e.rec.info.kind == "torrent");
        if torrent { self.torrent_preview_source(id).await } else { self.preview_source(id) }
    }

    /// The file and the byte ranges of a download that are on disk.
    pub fn preview_source(&self, id: DownloadId) -> Result<PreviewSource> {
        let entries = self.entries.lock();
        let e = entries.get(&id).ok_or(ManagerError::NotFound(id))?;
        let name = e.rec.info.file_name.clone().unwrap_or_default();
        if e.rec.info.status == Status::Completed {
            let path = PathBuf::from(e.rec.info.file_path.clone().ok_or_else(|| ManagerError::Other("the file isn't there".into()))?);
            let total = e.rec.info.total;
            return Ok(PreviewSource { path, name, total, readable: vec![(0, total.unwrap_or(u64::MAX))], complete: true });
        }
        let run = e.run.as_ref().ok_or_else(|| ManagerError::Other("the download isn't running".into()))?;
        let p = run.progress.borrow().clone();
        // The partial file sits next to where the file will be; the state file may not be
        // written yet early on.
        let part = match &p.file_path {
            Some(fp) => sdm_engine::filename::with_suffix(fp, sdm_engine::state::PART_SUFFIX),
            None => {
                let state = p.state_path.clone().or_else(|| e.rec.state_path.clone().map(PathBuf::from));
                state.and_then(|s| sdm_engine::SavedState::load(&s).ok()).map(|s| s.part_path).ok_or_else(|| ManagerError::Other("not started yet".into()))?
            }
        };
        if !part.exists() {
            return Err(ManagerError::Other("not started yet".into()));
        }
        let total = p.total;
        let mut readable = vec![(0, p.contiguous)];
        if let (Some(t), Some(tail)) = (total, p.tail_from)
            && tail < t
            && tail > p.contiguous
        {
            readable.push((tail, t));
        }
        Ok(PreviewSource { path: part, name, total, readable, complete: false })
    }
}
