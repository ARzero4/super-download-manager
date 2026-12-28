//! Self-update through Velopack: the `update.check` / `update.apply` RPC methods, the
//! background download, and installing a downloaded update at startup.
//!
//! The feed is `Settings::update_feed_url` (empty = updates off): a web folder holding
//! the release files from `scripts/package.ps1` (`releases.win.json` + packages), a
//! GitHub repository URL whose releases carry them, or a local / network folder.
//! Only a copy installed by Setup.exe (or the portable zip) can update itself; a dev
//! build reports that instead.

use sdm_core::Manager;
use serde::Serialize;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use velopack::sources::{AutoSource, NoneSource};
use velopack::{UpdateCheck, UpdateManager, VelopackAsset};

const OFF: &str = "updates are off: set an update feed (update_feed_url) in the settings";
const NOT_INSTALLED: &str = "this copy of SDM wasn't installed with its installer (for example a developer build), so it can't update itself";

/// One check/download/apply at a time (the background task and RPC calls share the
/// packages folder).
static BUSY: Mutex<()> = Mutex::new(());

#[derive(Debug, Clone, Default, PartialEq, Serialize)]
pub struct UpdateStatus {
    /// The version running now.
    pub current: String,
    /// A newer version (check) or the one being installed (apply); `None` = up to date.
    pub version: Option<String>,
    /// Release notes of `version`, Markdown.
    pub notes: String,
    /// `version` is already downloaded.
    pub downloaded: bool,
    /// `update.apply` only: the updater runs now and SDM restarts.
    pub restarting: bool,
}

fn open(feed: &str) -> Result<UpdateManager, String> {
    let feed = feed.trim();
    if feed.is_empty() {
        return Err(OFF.into());
    }
    UpdateManager::new(AutoSource::new(feed), None, None).map_err(describe)
}

fn describe(e: velopack::Error) -> String {
    match e {
        velopack::Error::NotInstalled(_) => NOT_INSTALLED.into(),
        e => e.to_string(),
    }
}

fn status(um: &UpdateManager, target: Option<&VelopackAsset>, downloaded: bool) -> UpdateStatus {
    UpdateStatus {
        current: um.get_current_version_as_string(),
        version: target.map(|t| t.Version.clone()),
        notes: target.map(|t| t.NotesMarkdown.clone()).unwrap_or_default(),
        downloaded,
        restarting: false,
    }
}

/// Ask the feed for a newer version. Blocking.
pub fn check(feed: &str) -> Result<UpdateStatus, String> {
    let _busy = BUSY.lock().unwrap_or_else(|e| e.into_inner());
    let um = open(feed)?;
    let pending = um.get_update_pending_restart();
    Ok(match um.check_for_updates().map_err(describe)? {
        UpdateCheck::UpdateAvailable(info) => {
            let t = &info.TargetFullRelease;
            let have = pending.as_ref().is_some_and(|p| p.Version == t.Version);
            status(&um, Some(t), have)
        }
        _ => status(&um, pending.as_ref(), pending.is_some()),
    })
}

/// Download the newest version unless it is already here. `None` = up to date.
fn fetch(um: &UpdateManager) -> Result<Option<VelopackAsset>, String> {
    let pending = um.get_update_pending_restart();
    match um.check_for_updates() {
        Ok(UpdateCheck::UpdateAvailable(info)) => {
            if let Some(p) = pending.filter(|p| p.Version == info.TargetFullRelease.Version) {
                return Ok(Some(p));
            }
            um.download_updates(&info, None).map_err(describe)?;
            Ok(Some(info.TargetFullRelease.clone()))
        }
        Ok(_) => Ok(pending),
        // Offline, but a download from earlier can still be installed.
        Err(e) => pending.map(Some).ok_or_else(|| describe(e)),
    }
}

/// Download a newer version in the background. Blocking. `None` = up to date.
pub fn download(feed: &str) -> Result<Option<UpdateStatus>, String> {
    let _busy = BUSY.lock().unwrap_or_else(|e| e.into_inner());
    let um = open(feed)?;
    Ok(fetch(&um)?.map(|t| status(&um, Some(&t), true)))
}

/// Download the newest version and start the updater, which waits for this process to
/// exit, installs, and starts SDM again with `restart_args`. The caller must then quit.
/// Blocking.
pub fn apply(feed: &str, restart_args: Vec<String>) -> Result<UpdateStatus, String> {
    let _busy = BUSY.lock().unwrap_or_else(|e| e.into_inner());
    let um = open(feed)?;
    let Some(target) = fetch(&um)? else {
        return Ok(status(&um, None, false));
    };
    um.wait_exit_then_apply_updates(&target, false, true, restart_args)
        .map_err(describe)?;
    tracing::info!(version = %target.Version, "update downloaded; restarting to install it");
    Ok(UpdateStatus {
        restarting: true,
        ..status(&um, Some(&target), true)
    })
}

/// Install an update downloaded earlier, before the service starts. Exits the process
/// when it does (the updater starts SDM again with the same arguments). Each version is
/// tried once, so a broken package can't stop SDM from starting.
pub fn apply_pending(args: &[String]) {
    let Ok(um) = UpdateManager::new(NoneSource {}, None, None) else {
        return;
    };
    let Some(pending) = um.get_update_pending_restart() else {
        return;
    };
    let marker = sdm_platform::data_dir().join("update-attempt.txt");
    if std::fs::read_to_string(&marker).is_ok_and(|v| v.trim() == pending.Version) {
        tracing::warn!(version = %pending.Version, "installing this update failed before; skipping it");
        return;
    }
    let _ = std::fs::write(&marker, &pending.Version);
    tracing::info!(version = %pending.Version, "installing downloaded update");
    if let Err(e) = um.apply_updates_and_restart_with_args(&pending, args) {
        tracing::error!(error = %e, "could not start the updater");
    }
}

/// With a feed set and `update_auto` on: check a few minutes after start and then every
/// six hours; download a newer version and say so once.
pub async fn background(m: Arc<Manager>) {
    let mut announced: Option<String> = None;
    tokio::time::sleep(Duration::from_secs(180)).await;
    loop {
        let s = m.settings();
        if s.update_auto && !s.update_feed_url.trim().is_empty() {
            let feed = s.update_feed_url.clone();
            match tokio::task::spawn_blocking(move || download(&feed)).await {
                Ok(Ok(Some(st))) if st.version != announced => {
                    let v = st.version.clone().unwrap_or_default();
                    tracing::info!(version = %v, "update downloaded");
                    sdm_platform::notify(
                        "Update ready",
                        &format!(
                            "{} {v} will be installed the next time SDM starts.",
                            sdm_platform::APP_NAME
                        ),
                        None,
                    );
                    announced = st.version;
                }
                Ok(Err(e)) => tracing::debug!(error = %e, "update check failed"),
                _ => {}
            }
        }
        tokio::time::sleep(Duration::from_secs(6 * 3600)).await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn no_feed_means_updates_off() {
        assert_eq!(check("").unwrap_err(), OFF);
        assert_eq!(check("   ").unwrap_err(), OFF);
        assert_eq!(apply("", Vec::new()).unwrap_err(), OFF);
    }

    #[test]
    fn a_dev_build_cannot_update_itself() {
        // Test binaries don't run from an installed `current\` folder.
        assert_eq!(
            check("https://updates.invalid/sdm").unwrap_err(),
            NOT_INSTALLED
        );
        assert_eq!(download(r"C:\no\such\feed").unwrap_err(), NOT_INSTALLED);
    }
}
