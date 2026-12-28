//! Watched folders (FEATURE_PLAN F-5.1), as in qBittorrent and Transmission: a `.torrent`
//! dropped into one starts downloading, and a list of links (`.txt`, `.lst`, `.links`)
//! opens in the Link Grabber. The file then moves into an `added` sub-folder (`failed` if
//! SDM couldn't use it), so nothing is picked up twice. Local folders only: nothing is
//! polled on the internet.

use super::Manager;
use sdm_proto::grab::{Grab, GrabLink};
use sdm_proto::AddRequest;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, SystemTime};

/// A file younger than this may still be being copied in: wait for the next look.
const SETTLE: Duration = Duration::from_secs(2);

#[derive(Debug, Default)]
pub(super) struct Watch {
    ticks: u32,
    busy: bool,
}

/// What a dropped file is.
#[derive(Debug, PartialEq)]
enum Dropped {
    Torrent,
    Links,
}

fn kind_of(p: &Path) -> Option<Dropped> {
    let name = p.file_name()?.to_string_lossy().to_ascii_lowercase();
    if name.starts_with('.') || name.starts_with('~') {
        return None;
    }
    match name.rsplit_once('.')?.1 {
        "torrent" => Some(Dropped::Torrent),
        "txt" | "lst" | "links" => Some(Dropped::Links),
        _ => None,
    }
}

/// Every download link in a text: http(s), ftp(s) and magnet links, one per word.
pub(crate) fn links_in(text: &str) -> Vec<String> {
    text.split(|c: char| c.is_whitespace() || c == '"' || c == '<' || c == '>')
        .map(|w| w.trim_matches(|c: char| matches!(c, ',' | ';' | '(' | ')' | '[' | ']' | '\'')))
        .filter(|w| sdm_proto::is_download_url(w) || w.to_ascii_lowercase().starts_with("magnet:?"))
        .map(str::to_string)
        .collect()
}

/// Move `file` into `<its folder>\<sub>\`, under a free name. Returns where it went.
fn move_into(file: &Path, sub: &str) -> std::io::Result<PathBuf> {
    let dir = file.parent().unwrap_or(Path::new(".")).join(sub);
    std::fs::create_dir_all(&dir)?;
    let name = file.file_name().unwrap_or_default().to_string_lossy().into_owned();
    let (stem, ext) = name.rsplit_once('.').map(|(s, e)| (s.to_string(), format!(".{e}"))).unwrap_or((name.clone(), String::new()));
    let mut dest = dir.join(&name);
    let mut n = 2;
    while dest.exists() {
        dest = dir.join(format!("{stem} ({n}){ext}"));
        n += 1;
    }
    std::fs::rename(file, &dest)?;
    Ok(dest)
}

impl Manager {
    /// Called every second; looks into the watched folders every fifth time.
    pub(super) fn check_watch_folders(self: &Arc<Self>) {
        {
            let mut w = self.watched.lock();
            w.ticks = w.ticks.wrapping_add(1);
            if w.busy || w.ticks % 5 != 0 || self.settings.read().watch_folders.is_empty() {
                return;
            }
            w.busy = true;
        }
        let folders = self.settings.read().watch_folders.clone();
        let me = self.clone();
        tokio::task::spawn_blocking(move || {
            for f in folders.iter().map(|f| f.trim()).filter(|f| !f.is_empty()) {
                me.scan_watch_folder(Path::new(f));
            }
            me.watched.lock().busy = false;
        });
    }

    /// Take in what was dropped into one watched folder. Returns how many files were used.
    pub fn scan_watch_folder(self: &Arc<Self>, dir: &Path) -> usize {
        let Ok(rd) = std::fs::read_dir(dir) else { return 0 };
        let now = SystemTime::now();
        let mut used = 0;
        for e in rd.flatten() {
            let p = e.path();
            let Ok(meta) = e.metadata() else { continue };
            let Some(kind) = kind_of(&p).filter(|_| meta.is_file()) else { continue };
            if meta.modified().ok().and_then(|m| now.duration_since(m).ok()).is_some_and(|age| age < SETTLE) {
                continue;
            }
            let name = p.file_name().unwrap_or_default().to_string_lossy().into_owned();
            // Move it first, so a slow add never sees the same file twice.
            let Ok(moved) = move_into(&p, "added") else { continue };
            let result = match kind {
                Dropped::Torrent => match url::Url::from_file_path(&moved) {
                    Ok(u) => self
                        .add(AddRequest { url: u.to_string(), start: true, source: Some("watch".into()), ..Default::default() })
                        .map(|_| ())
                        .map_err(|e| e.to_string()),
                    Err(()) => Err("not a local file".into()),
                },
                Dropped::Links => {
                    let text = std::fs::read(&moved).map(|b| String::from_utf8_lossy(&b).into_owned()).unwrap_or_default();
                    let links: Vec<GrabLink> = links_in(&text)
                        .into_iter()
                        .map(|url| GrabLink { text: url.clone(), url, kind: "link".into(), ..Default::default() })
                        .collect();
                    self.open_grab(Grab { source: "watch".into(), title: Some(name.clone()), links, ..Default::default() })
                        .map(|_| ())
                        .map_err(|e| e.to_string())
                }
            };
            match result {
                Ok(()) => {
                    used += 1;
                    self.activity(0, format!("Took {name} from the watched folder {}", dir.display()), false);
                }
                Err(err) => {
                    let _ = move_into(&moved, "../failed");
                    self.activity(0, format!("Couldn't use {name} from the watched folder: {err}"), true);
                }
            }
        }
        used
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dropped_files_and_links() {
        assert_eq!(kind_of(Path::new("a/Ubuntu.ISO.torrent")), Some(Dropped::Torrent));
        assert_eq!(kind_of(Path::new("a/list.txt")), Some(Dropped::Links));
        assert_eq!(kind_of(Path::new("a/.partial.torrent")), None);
        assert_eq!(kind_of(Path::new("a/movie.mkv")), None);
        let l = links_in("see https://a.example/x.zip, and\n(magnet:?xt=urn:btih:abc) ftp://h/f \"https://b.example/y\" notalink http:/bad");
        assert_eq!(l, ["https://a.example/x.zip", "magnet:?xt=urn:btih:abc", "ftp://h/f", "https://b.example/y"]);
    }
}
