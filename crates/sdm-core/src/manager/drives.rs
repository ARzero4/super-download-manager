//! "Waiting for drive E:" (FEATURE_PLAN F-6.1): when the download folder's drive or network
//! share goes away (USB unplugged, NAS asleep, drive letter gone), its downloads wait in the
//! queue instead of failing, and continue by themselves once it's back.

use super::Manager;
use std::collections::HashSet;
use std::path::{Path, PathBuf};

#[derive(Debug, Default)]
pub(super) struct Drives {
    /// Roots that were missing when a download needed them ("E:\", "\\nas\share\").
    pub(super) missing: HashSet<PathBuf>,
    ticks: u32,
}

/// The drive or share a folder lives on: "E:\" for "E:\Downloads\x", "\\nas\share\" for a
/// UNC path. `None` for a relative path.
pub(crate) fn drive_root(dir: &str) -> Option<PathBuf> {
    let p = Path::new(dir);
    if !p.has_root() {
        return None;
    }
    p.ancestors().last().map(Path::to_path_buf).filter(|r| !r.as_os_str().is_empty())
}

/// A readable name: "E:" or "\\nas\share".
pub(crate) fn drive_name(root: &Path) -> String {
    root.to_string_lossy().trim_end_matches(['\\', '/']).to_string()
}

impl Manager {
    /// Whether a download in `dest_dir` must wait for its drive (it was missing at the last
    /// check).
    pub(super) fn drive_missing(&self, dest_dir: &str) -> bool {
        let drives = self.drives.lock();
        !drives.missing.is_empty() && drive_root(dest_dir).is_some_and(|r| drives.missing.contains(&r))
    }

    /// A download failed because its folder's drive or share isn't there. `Some(drive)` if
    /// that's really so (the root is gone, not just a folder): it then waits for it.
    pub(super) fn note_missing_drive(&self, dest_dir: &str) -> Option<String> {
        let root = drive_root(dest_dir)?;
        if root.exists() {
            return None;
        }
        let name = drive_name(&root);
        if self.drives.lock().missing.insert(root) {
            self.activity(0, format!("{name} isn't available: its downloads wait and continue when it's back."), false);
        }
        Some(name)
    }

    /// Every 5 s (called every second): has a missing drive come back?
    pub(super) fn check_drives(self: &std::sync::Arc<Self>) {
        let roots: Vec<PathBuf> = {
            let mut d = self.drives.lock();
            d.ticks = d.ticks.wrapping_add(1);
            if d.missing.is_empty() || d.ticks % 5 != 0 {
                return;
            }
            d.missing.iter().cloned().collect()
        };
        // A sleeping NAS can take seconds to answer: don't hold up the scheduler loop.
        let me = self.clone();
        tokio::task::spawn_blocking(move || {
            let back: Vec<PathBuf> = roots.into_iter().filter(|r| r.exists()).collect();
            if back.is_empty() {
                return;
            }
            {
                let mut d = me.drives.lock();
                for r in &back {
                    d.missing.remove(r);
                }
            }
            for r in &back {
                me.activity(0, format!("{} is back: its downloads continue.", drive_name(r)), false);
            }
            me.wake.notify_one();
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    #[cfg(windows)]
    fn roots_of_folders() {
        assert_eq!(drive_root(r"E:\Downloads\Video"), Some(PathBuf::from(r"E:\")));
        assert_eq!(drive_root(r"\\nas\share\dl"), Some(PathBuf::from(r"\\nas\share\")));
        assert_eq!(drive_root("relative"), None);
        assert_eq!(drive_name(Path::new(r"E:\")), "E:");
        assert_eq!(drive_name(Path::new(r"\\nas\share\")), r"\\nas\share");
    }
}
