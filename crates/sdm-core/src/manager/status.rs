//! What the status bar shows (UI redesign R7): speed and its limit, quota, the bound
//! adapter and its kill switch, remote access, the schedule and the free disk space.

use super::{Manager, Result};
use chrono::{Datelike, Local, NaiveDateTime, TimeZone};
use sdm_proto::live::{AdapterState, QuotaState, RemoteState, ScheduleState, SpeedLimit, SpeedLimitChange, StatusBar};
use std::time::{Duration, Instant};

const MB: u64 = 1024 * 1024;
/// The free space is looked up at most this often (a network drive can be slow to answer).
const FREE_SPACE_TTL: Duration = Duration::from_secs(5);

/// "HH:MM" → (hour, minute).
pub fn parse_hhmm(s: &str) -> Option<(u32, u32)> {
    let (h, m) = s.trim().split_once(':')?;
    let (h, m) = (h.parse().ok()?, m.parse().ok()?);
    (h < 24 && m < 60).then_some((h, m))
}

/// The first time after `now` that is `hm` on a ticked day (`days`: Monday = bit 0).
pub fn next_schedule(now: NaiveDateTime, hm: (u32, u32), days: u8) -> Option<NaiveDateTime> {
    (0..=7).find_map(|k| {
        let date = now.date() + chrono::Days::new(k);
        let at = date.and_hms_opt(hm.0, hm.1, 0)?;
        (days & (1 << date.weekday().num_days_from_monday()) != 0 && at > now).then_some(at)
    })
}

/// [`next_schedule`] from the local clock, as unix ms.
fn next_local(hhmm: &str, days: u8) -> Option<i64> {
    let at = next_schedule(Local::now().naive_local(), parse_hhmm(hhmm)?, days)?;
    // A time skipped by a daylight-saving change has no local instant: use the next one.
    Local.from_local_datetime(&at).earliest().or_else(|| Local.from_local_datetime(&(at + chrono::Duration::hours(1))).earliest()).map(|t| t.timestamp_millis())
}

impl Manager {
    /// Everything the status bar shows, in one call.
    pub fn status_bar(&self) -> StatusBar {
        let s = self.settings();
        let (active, total, speed) = {
            let entries = self.entries.lock();
            let live = entries.values().filter(|e| !e.removed);
            let (mut active, mut total, mut speed) = (0, 0, 0.0);
            for e in live {
                total += 1;
                if e.run.is_some() {
                    active += 1;
                    speed += e.rec.info.speed;
                }
            }
            (active, total, speed)
        };
        let quota = (s.quota_hour_mb > 0 || s.quota_day_mb > 0).then(|| {
            let (hour_used, day_used) = self.quota_usage();
            QuotaState { hour_used, hour_limit: s.quota_hour_mb * MB, day_used, day_limit: s.quota_day_mb * MB, held: self.quota_held() }
        });
        let adapter = s.bind_adapter.as_deref().filter(|n| !n.trim().is_empty()).map(|name| AdapterState {
            name: name.to_string(),
            up: self.bound_ip.read().is_some(),
            kill_switch: s.kill_switch,
            holding: self.network_held(),
        });
        let remote = s.web_enabled.then(|| RemoteState { bind: s.web_bind.clone(), port: s.web_port });
        let schedule = s.schedule_enabled.then(|| ScheduleState {
            start: s.schedule_start.clone(),
            stop: s.schedule_stop.clone(),
            next_start: next_local(&s.schedule_start, s.schedule_days),
            next_stop: next_local(&s.schedule_stop, s.schedule_days),
        });
        StatusBar {
            active,
            total,
            speed: speed.max(0.0) as u64,
            speed_limit: s.speed_limit(),
            quota,
            adapter,
            remote,
            schedule,
            free_space: self.free_space_cached(&s.download_dir),
            metered: self.metered_state(),
            download_dir: s.download_dir,
        }
    }

    /// Change the global limit, the alternative limit or switch between them; the rest of
    /// the settings stay as they are.
    pub fn set_speed_limit(&self, c: SpeedLimitChange) -> Result<SpeedLimit> {
        let mut s = self.settings();
        if let Some(l) = c.limit {
            s.global_speed_limit = l;
        }
        if let Some(l) = c.alt_limit {
            s.alt_speed_limit = l;
        }
        if let Some(on) = c.alt {
            s.alt_speed = on;
        }
        Ok(self.set_settings(s)?.speed_limit())
    }

    fn free_space_cached(&self, dir: &str) -> Option<u64> {
        let mut cache = self.live.free_space.lock();
        if let Some((at, d, v)) = cache.as_ref()
            && d == dir
            && at.elapsed() < FREE_SPACE_TTL
        {
            return *v;
        }
        let v = (*self.free_space.read())(std::path::Path::new(dir));
        *cache = Some((Instant::now(), dir.to_string(), v));
        v
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::NaiveDate;

    fn at(y: i32, m: u32, d: u32, h: u32, min: u32) -> NaiveDateTime {
        NaiveDate::from_ymd_opt(y, m, d).unwrap().and_hms_opt(h, min, 0).unwrap()
    }

    #[test]
    fn next_schedule_skips_unticked_days() {
        // 2026-12-04 is a Friday.
        let fri_noon = at(2026, 12, 4, 12, 0);
        assert_eq!(next_schedule(fri_noon, (13, 0), 0x7f), Some(at(2026, 12, 4, 13, 0)));
        // Already past today: tomorrow.
        assert_eq!(next_schedule(fri_noon, (2, 0), 0x7f), Some(at(2026, 12, 5, 2, 0)));
        // Exactly now counts as passed.
        assert_eq!(next_schedule(fri_noon, (12, 0), 0x7f), Some(at(2026, 12, 5, 12, 0)));
        // Weekdays only (Mon-Fri = bits 0-4): Friday night → Monday.
        assert_eq!(next_schedule(fri_noon, (1, 0), 0x1f), Some(at(2026, 12, 7, 1, 0)));
        // Only Fridays, already past: a week later.
        assert_eq!(next_schedule(fri_noon, (8, 0), 1 << 4), Some(at(2026, 12, 11, 8, 0)));
        assert_eq!(next_schedule(fri_noon, (8, 0), 0), None);
    }

    #[test]
    fn hhmm() {
        assert_eq!(parse_hhmm(" 01:05 "), Some((1, 5)));
        assert_eq!(parse_hhmm("24:00"), None);
        assert_eq!(parse_hhmm(""), None);
    }
}
