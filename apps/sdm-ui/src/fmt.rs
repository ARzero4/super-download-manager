//! Numbers and dates for the list, in one place (docs/UI_REDESIGN.md §3.5 "Numbers").
//!
//! Sizes and speeds have three significant digits and a space before the unit, so units
//! line up down a right-aligned column: `5.70 GB`, `812 KB/s`, `12.4 MB/s`, `118 MB`.
//! [`DASH`] means "unknown or not applicable"; an empty string means "nothing to say".

use crate::i18n::{n_, tr, trf};
use chrono::{Datelike, Local, TimeZone};

/// Unknown or not applicable (en dash, drawn in `text3`).
pub const DASH: &str = "–";

const UNITS: [&str; 5] = [n_!("B"), n_!("KB"), n_!("MB"), n_!("GB"), n_!("TB")];

/// `5.70 GB`, `12.4 MB`, `118 MB`, `512 B` (binary units, three significant digits).
pub fn size(bytes: f64) -> String {
    let mut v = bytes.max(0.0);
    let mut i = 0;
    // Switch units at 1000 so the number never needs four digits ("0.98 GB", not "1003 MB").
    while v >= 999.5 && i < UNITS.len() - 1 {
        v /= 1024.0;
        i += 1;
    }
    let unit = tr(UNITS[i]);
    if i == 0 {
        return format!("{v:.0} {unit}");
    }
    if v < 9.995 {
        format!("{v:.2} {unit}")
    } else if v < 99.95 {
        format!("{v:.1} {unit}")
    } else {
        format!("{v:.0} {unit}")
    }
}

/// `12.4 MB/s`.
pub fn speed(bytes_per_sec: f64) -> String {
    trf!("{}/s", size(bytes_per_sec))
}

/// Time left: `0:42`, `2:14`, `1:02:33`, `3 d`.
pub fn eta(secs: f64) -> String {
    if !secs.is_finite() || secs < 0.0 {
        return DASH.into();
    }
    let s = secs.round() as u64;
    match s {
        0..=3599 => format!("{}:{:02}", s / 60, s % 60),
        3600..=86_399 => format!("{}:{:02}:{:02}", s / 3600, (s % 3600) / 60, s % 60),
        _ => trf!("{} d", s / 86_400),
    }
}

/// Whole percent, never 100 % before the end: `0%`, `63%`, `99%`.
pub fn percent(fraction: f64) -> String {
    let p = (fraction.clamp(0.0, 1.0) * 100.0).floor();
    format!("{p:.0}%")
}

const MONTHS: [&str; 12] = [
    n_!("Jan"),
    n_!("Feb"),
    n_!("Mar"),
    n_!("Apr"),
    n_!("May"),
    n_!("Jun"),
    n_!("Jul"),
    n_!("Aug"),
    n_!("Sep"),
    n_!("Oct"),
    n_!("Nov"),
    n_!("Dec"),
];

/// A date in a column: `14:02` today, `Yesterday`, `Oct 12` this year, else `2025-03-02`.
pub fn date(ms: i64) -> String {
    date_at(ms, Local::now())
}

pub fn date_at(ms: i64, now: chrono::DateTime<Local>) -> String {
    let Some(t) = Local.timestamp_millis_opt(ms).single() else { return DASH.into() };
    let (day, today) = (t.date_naive(), now.date_naive());
    if day == today {
        t.format("%H:%M").to_string()
    } else if today.pred_opt() == Some(day) {
        tr("Yesterday")
    } else if day.year() == today.year() && day < today {
        trf!("{month} {day}", month = tr(MONTHS[day.month0() as usize]), day = day.day())
    } else {
        t.format("%Y-%m-%d").to_string()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn three_significant_digits() {
        assert_eq!(size(0.0), "0 B");
        assert_eq!(size(512.0), "512 B");
        assert_eq!(size(999.0), "999 B");
        assert_eq!(size(1000.0), "0.98 KB");
        assert_eq!(size(2_410_000.0), "2.30 MB");
        assert_eq!(size(118.0 * 1_048_576.0), "118 MB");
        assert_eq!(size(12.44 * 1_048_576.0), "12.4 MB");
        assert_eq!(size(5.7 * 1_073_741_824.0), "5.70 GB");
        // Rounding up carries into the next precision, not a fourth digit.
        assert_eq!(size(9.996 * 1_048_576.0), "10.0 MB");
        assert_eq!(size(99.97 * 1_048_576.0), "100 MB");
        assert_eq!(speed(812.0 * 1024.0), "812 KB/s");
    }

    #[test]
    fn time_left() {
        assert_eq!(eta(42.0), "0:42");
        assert_eq!(eta(134.0), "2:14");
        assert_eq!(eta(3753.0), "1:02:33");
        assert_eq!(eta(3.0 * 86_400.0 + 5.0), "3 d");
        assert_eq!(eta(f64::INFINITY), DASH);
    }

    #[test]
    fn percents_never_round_up_to_done() {
        assert_eq!(percent(0.004), "0%");
        assert_eq!(percent(0.634), "63%");
        assert_eq!(percent(0.999), "99%");
        assert_eq!(percent(1.0), "100%");
    }

    #[test]
    fn dates() {
        let now = Local.with_ymd_and_hms(2026, 12, 5, 15, 30, 0).unwrap();
        let ms = |y, mo, d, h, mi| Local.with_ymd_and_hms(y, mo, d, h, mi, 0).unwrap().timestamp_millis();
        assert_eq!(date_at(ms(2026, 12, 5, 14, 2), now), "14:02");
        assert_eq!(date_at(ms(2026, 12, 4, 9, 0), now), "Yesterday");
        assert_eq!(date_at(ms(2026, 10, 12, 9, 0), now), "Oct 12");
        assert_eq!(date_at(ms(2025, 3, 2, 9, 0), now), "2025-03-02");
    }
}
