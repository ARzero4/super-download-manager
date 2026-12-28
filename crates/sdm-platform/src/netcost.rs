//! Whether the internet connection is metered (Windows' connection cost), so SDM can follow
//! Microsoft's guidance for metered and data-limited connections.

pub use sdm_proto::live::NetCost;

/// The internet connection's cost now; `None` without a connection or off Windows.
pub fn connection_cost() -> Option<NetCost> {
    imp::connection_cost()
}

#[cfg(windows)]
mod imp {
    use super::NetCost;
    use std::sync::OnceLock;
    use windows::Networking::Connectivity::{NetworkCostType, NetworkInformation};
    use windows::Win32::System::Com::CoIncrementMTAUsage;

    /// WinRT here needs the multithreaded apartment, and windows-rs keeps the activation
    /// factory it gets in a process-wide cache. Starting and ending COM per call (as this
    /// did) tore the apartment down under that cache, and the next call crashed. So the
    /// MTA is kept for the life of the process, and calls run on any thread in it.
    pub fn connection_cost() -> Option<NetCost> {
        static MTA: OnceLock<bool> = OnceLock::new();
        if !*MTA.get_or_init(|| unsafe { CoIncrementMTAUsage().is_ok() }) {
            return None;
        }
        // A thread that never joined an apartment uses the MTA implicitly; one that is
        // in a single-threaded apartment (a UI thread) mustn't: ask from a fresh thread.
        std::thread::spawn(read).join().ok().flatten()
    }

    fn read() -> Option<NetCost> {
        let profile = NetworkInformation::GetInternetConnectionProfile().ok()?;
        let cost = profile.GetConnectionCost().ok()?;
        let kind = cost.NetworkCostType().ok()?;
        let roaming = cost.Roaming().unwrap_or(false);
        Some(NetCost {
            // Microsoft: Fixed and Variable plans are metered; so is roaming.
            metered: kind == NetworkCostType::Fixed || kind == NetworkCostType::Variable || roaming,
            roaming,
            approaching_limit: cost.ApproachingDataLimit().unwrap_or(false),
            over_limit: cost.OverDataLimit().unwrap_or(false),
        })
    }
}

#[cfg(not(windows))]
mod imp {
    pub fn connection_cost() -> Option<super::NetCost> {
        None
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn answers_without_hanging() {
        // Whatever this PC's connection is: a value or None, quickly, no panic.
        let t = std::time::Instant::now();
        let _ = super::connection_cost();
        assert!(t.elapsed() < std::time::Duration::from_secs(5));
    }

    /// The service asks every 5 s from whichever thread runs its loop. Asking repeatedly,
    /// from several threads at once, must keep working (it crashed on the second call).
    #[test]
    fn asking_again_and_again_from_many_threads() {
        let first = super::connection_cost();
        let threads: Vec<_> = (0..8)
            .map(|_| std::thread::spawn(|| (0..25).map(|_| super::connection_cost()).collect::<Vec<_>>()))
            .collect();
        for t in threads {
            for answer in t.join().expect("no crash") {
                assert_eq!(answer.is_some(), first.is_some());
            }
        }
    }
}
