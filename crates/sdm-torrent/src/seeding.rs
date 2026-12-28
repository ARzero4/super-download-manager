//! The seeding policy: decide when a finished torrent stops uploading.

use crate::types::{SeedingRules, SeedingStopReason};

/// Should a torrent that has finished downloading stop seeding now?
///
/// * `ratio`: uploaded / downloaded payload.
/// * `seeding_secs`: how long it has been seeding.
/// * `metered`: the current connection is metered.
pub fn should_stop_seeding(
    rules: &SeedingRules,
    ratio: f64,
    seeding_secs: u64,
    metered: bool,
) -> Option<SeedingStopReason> {
    if rules.disabled {
        return Some(SeedingStopReason::Disabled);
    }
    if rules.stop_on_metered && metered {
        return Some(SeedingStopReason::Metered);
    }
    if let Some(limit) = rules.ratio_limit
        && ratio >= limit
    {
        return Some(SeedingStopReason::RatioReached);
    }
    if let Some(limit) = rules.time_limit_secs
        && seeding_secs >= limit
    {
        return Some(SeedingStopReason::TimeReached);
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_policy() {
        let r = SeedingRules::default();
        assert_eq!(should_stop_seeding(&r, 0.5, 60, false), None);
        assert_eq!(
            should_stop_seeding(&r, 1.0, 60, false),
            Some(SeedingStopReason::RatioReached)
        );
        assert_eq!(
            should_stop_seeding(&r, 0.2, 3600, false),
            Some(SeedingStopReason::TimeReached)
        );
        assert_eq!(
            should_stop_seeding(&r, 0.0, 0, true),
            Some(SeedingStopReason::Metered)
        );
        let off = SeedingRules {
            disabled: true,
            ..r
        };
        assert_eq!(
            should_stop_seeding(&off, 0.0, 0, false),
            Some(SeedingStopReason::Disabled)
        );
        let forever = SeedingRules {
            ratio_limit: None,
            time_limit_secs: None,
            stop_on_metered: false,
            disabled: false,
        };
        assert_eq!(should_stop_seeding(&forever, 50.0, 1 << 30, true), None);
    }
}
