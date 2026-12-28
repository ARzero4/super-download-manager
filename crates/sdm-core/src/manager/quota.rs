//! Download quota for capped plans (IDM's "download quota"): at most N MB per hour and/or
//! per day. When a limit is used up, running downloads stop and wait in their queue and
//! nothing new starts until the next hour (or day); then they continue by themselves.
//! Usage is counted from the downloads' progress and starts again when SDM restarts.

use super::{DownloadId, Manager};
use std::collections::HashMap;

#[derive(Debug, Default)]
pub(super) struct Quota {
    /// (hour since 1970, bytes in it).
    hour: (i64, u64),
    /// (local day number, bytes in it).
    day: (i64, u64),
    /// Last `downloaded` seen per download.
    last: HashMap<DownloadId, u64>,
    held: bool,
}

const MB: u64 = 1024 * 1024;

impl Manager {
    /// Count the bytes downloaded since the last check; hold or release downloads.
    pub(super) fn check_quota(&self) {
        let (hour_mb, day_mb) = {
            let s = self.settings.read();
            (s.quota_hour_mb, s.quota_day_mb)
        };
        if hour_mb == 0 && day_mb == 0 {
            // No quota: nothing to count. One just turned off lets go of its hold.
            let released = {
                let mut q = self.quota.lock();
                q.last.clear();
                std::mem::take(&mut q.held)
            };
            if released {
                self.activity(0, "The download limit allows more again: downloads continue.".into(), false);
                self.wake.notify_one();
            }
            return;
        }
        let now = chrono::Local::now();
        let hour = now.timestamp().div_euclid(3600);
        let day = i64::from(chrono::Datelike::num_days_from_ce(&now.date_naive()));
        let progress: Vec<(DownloadId, u64)> = self.entries.lock().values().filter(|e| !e.removed).map(|e| (e.rec.info.id, e.rec.info.downloaded)).collect();
        let (over, newly, released, msg) = {
            let mut q = self.quota.lock();
            if q.hour.0 != hour {
                q.hour = (hour, 0);
            }
            if q.day.0 != day {
                q.day = (day, 0);
            }
            let mut added = 0u64;
            for (id, now_bytes) in &progress {
                let prev = q.last.insert(*id, *now_bytes);
                // A download restarted from 0 counts again from there.
                if let Some(p) = prev.filter(|p| now_bytes >= p) {
                    added += now_bytes - p;
                }
            }
            let listed: std::collections::HashSet<DownloadId> = progress.iter().map(|(id, _)| *id).collect();
            q.last.retain(|id, _| listed.contains(id));
            q.hour.1 += added;
            q.day.1 += added;
            let hour_over = hour_mb > 0 && q.hour.1 >= hour_mb * MB;
            let day_over = day_mb > 0 && q.day.1 >= day_mb * MB;
            let over = hour_over || day_over;
            let msg = if day_over {
                format!("Daily download limit ({day_mb} MB) reached: downloads wait until tomorrow.")
            } else {
                let next = (hour + 1) * 3600;
                let at = chrono::DateTime::from_timestamp(next, 0).map(|t| t.with_timezone(&chrono::Local).format("%H:%M").to_string()).unwrap_or_default();
                format!("Hourly download limit ({hour_mb} MB) reached: downloads wait until {at}.")
            };
            let newly = over && !q.held;
            let released = !over && q.held;
            q.held = over;
            (over, newly, released, msg)
        };
        if newly {
            let mut n = 0;
            {
                let mut entries = self.entries.lock();
                for e in entries.values_mut().filter(|e| !e.removed) {
                    let Some(r) = &e.run else { continue };
                    e.hold_for_network = true;
                    r.cancel.cancel();
                    n += 1;
                    e.note(sdm_proto::live::LogKind::Waiting, msg.clone(), false);
                }
            }
            tracing::info!(stopped = n, "download quota reached");
            self.activity(0, msg, false);
        } else if released {
            self.activity(0, "The download limit allows more again: downloads continue.".into(), false);
            self.wake.notify_one();
        }
        let _ = over;
    }

    /// Whether the quota currently holds downloads.
    pub fn quota_held(&self) -> bool {
        self.quota.lock().held
    }

    /// Bytes downloaded this hour and today (as counted for the quota).
    pub fn quota_usage(&self) -> (u64, u64) {
        let q = self.quota.lock();
        (q.hour.1, q.day.1)
    }
}
