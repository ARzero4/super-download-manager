//! Alternative speed on a schedule (FEATURE_PLAN F-5.3), as qBittorrent and Transmission
//! do it: from HH:MM to HH:MM on the chosen days the alternative limit applies, to
//! downloads and torrents alike. SDM switches only when a window starts or ends, so the
//! user can still turn the alternative speed on or off by hand in between.

use super::Manager;
use chrono::{Datelike, NaiveDateTime, Timelike};

/// Whether `now` is inside the window `from`–`to` (minutes after midnight) on `days`
/// (Monday = bit 0). A window that ends before it starts runs past midnight and belongs
/// to the day it started on. `from == to` is never in the window.
pub fn in_window(now: NaiveDateTime, from: (u32, u32), to: (u32, u32), days: u8) -> bool {
    let (f, t) = (from.0 * 60 + from.1, to.0 * 60 + to.1);
    let m = now.hour() * 60 + now.minute();
    let day_bit = |d: chrono::Weekday| days & (1 << d.num_days_from_monday()) != 0;
    if f < t {
        day_bit(now.weekday()) && (f..t).contains(&m)
    } else if f > t {
        // Overnight: tonight's part, or the early-morning part of yesterday's window.
        (m >= f && day_bit(now.weekday())) || (m < t && day_bit(now.weekday().pred()))
    } else {
        false
    }
}

impl Manager {
    /// Called every second; switches the alternative speed when a window starts or ends.
    pub(super) fn check_speed_schedule(&self) {
        // Most of the time there is no schedule: don't copy the settings every second.
        if !self.settings.read().alt_schedule && self.live.alt_scheduled.lock().is_none() {
            return;
        }
        let s = self.settings();
        let want = s.alt_schedule
            && match (super::status::parse_hhmm(&s.alt_schedule_from), super::status::parse_hhmm(&s.alt_schedule_to)) {
                (Some(f), Some(t)) => in_window(chrono::Local::now().naive_local(), f, t, s.alt_schedule_days),
                _ => false,
            };
        let changed = {
            let mut last = self.live.alt_scheduled.lock();
            let changed = *last != Some(want) && (s.alt_schedule || last.is_some());
            *last = s.alt_schedule.then_some(want);
            changed
        };
        if !changed || s.alt_speed == want {
            return;
        }
        let change = sdm_proto::live::SpeedLimitChange { alt: Some(want), ..Default::default() };
        if self.set_speed_limit(change).is_ok() {
            let msg = if want {
                format!("Alternative speed on until {} (schedule).", s.alt_schedule_to)
            } else {
                "Alternative speed off (schedule).".to_string()
            };
            self.activity(0, msg, false);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::NaiveDate;

    fn at(d: u32, h: u32, m: u32) -> NaiveDateTime {
        // 2026-12-07 is a Monday.
        NaiveDate::from_ymd_opt(2026, 12, d).unwrap().and_hms_opt(h, m, 0).unwrap()
    }

    #[test]
    fn daytime_windows() {
        let all = 0x7f;
        assert!(in_window(at(7, 8, 0), (8, 0), (20, 0), all));
        assert!(in_window(at(7, 19, 59), (8, 0), (20, 0), all));
        assert!(!in_window(at(7, 20, 0), (8, 0), (20, 0), all), "the end is outside");
        assert!(!in_window(at(7, 7, 59), (8, 0), (20, 0), all));
        // Weekdays only: Saturday the 12th is out.
        assert!(in_window(at(11, 12, 0), (8, 0), (20, 0), 0x1f));
        assert!(!in_window(at(12, 12, 0), (8, 0), (20, 0), 0x1f));
        assert!(!in_window(at(7, 12, 0), (9, 0), (9, 0), all), "empty window");
    }

    #[test]
    fn overnight_windows_belong_to_the_day_they_start() {
        // 22:00–06:00 on Fridays only (bit 4).
        let fri = 1 << 4;
        assert!(in_window(at(11, 23, 0), (22, 0), (6, 0), fri), "Friday night");
        assert!(in_window(at(12, 5, 59), (22, 0), (6, 0), fri), "early Saturday is Friday's window");
        assert!(!in_window(at(12, 23, 0), (22, 0), (6, 0), fri), "Saturday night isn't");
        assert!(!in_window(at(11, 5, 0), (22, 0), (6, 0), fri), "early Friday is Thursday's window");
    }
}
