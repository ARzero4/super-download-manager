//! Metered connections (FEATURE_PLAN F-1.7), following Microsoft's guidance: on a metered
//! connection torrents stop seeding, and downloads do what `Settings.metered_action` says
//! ("keep", "no_new" or "pause"). Over the data limit set in Windows, everything waits.
//! The service plugs in `sdm_platform::netcost::connection_cost`; it is read every 5 s.

use super::Manager;
use sdm_proto::live::{LogKind, MeteredState, NetCost};

pub type CostProbe = fn() -> Option<NetCost>;

#[derive(Debug, Default)]
pub(super) struct Metered {
    probe: Option<CostProbe>,
    cost: Option<NetCost>,
    /// Downloads are held (paused and waiting).
    held: bool,
    ticks: u32,
}

/// (hold everything, start nothing new) for a cost and the user's choice.
pub(super) fn policy(cost: Option<NetCost>, action: &str) -> (bool, bool) {
    let Some(c) = cost else { return (false, false) };
    let hold = c.over_limit || (c.metered && action == "pause");
    (hold, hold || (c.metered && action == "no_new"))
}

impl Manager {
    /// How to read the connection cost (the service passes the Windows one).
    pub fn set_cost_probe(&self, probe: CostProbe) {
        self.metered.lock().probe = Some(probe);
    }

    /// The connection cost as last read.
    pub fn net_cost(&self) -> Option<NetCost> {
        self.metered.lock().cost
    }

    /// Whether the connection is metered now (torrents don't seed then).
    pub(super) fn is_metered(&self) -> bool {
        self.metered.lock().cost.is_some_and(|c| c.metered || c.over_limit)
    }

    /// Nothing new may start (the metered policy).
    pub(super) fn metered_blocks_new(&self) -> bool {
        let cost = self.net_cost();
        policy(cost, &self.settings.read().metered_action).1
    }

    /// For the status bar: only when the connection is metered or over its limit.
    pub fn metered_state(&self) -> Option<MeteredState> {
        let cost = self.net_cost().filter(|c| c.metered || c.over_limit)?;
        let (holding, no_new) = policy(Some(cost), &self.settings().metered_action);
        Some(MeteredState { cost, holding, no_new })
    }

    /// Called every second by the scheduler loop; reads the cost every fifth call.
    pub(super) fn check_metered(&self) {
        let probe = {
            let mut m = self.metered.lock();
            m.ticks = m.ticks.wrapping_add(1);
            match m.probe {
                Some(p) if m.ticks % 5 == 1 => p,
                _ => return,
            }
        };
        let cost = probe();
        self.apply_cost(cost);
    }

    /// React to a (new) connection cost: tell the torrent engine, hold or release downloads.
    pub(super) fn apply_cost(&self, cost: Option<NetCost>) {
        let action = self.settings().metered_action;
        let (hold, _) = policy(cost, &action);
        let (metered_changed, newly, released) = {
            let mut m = self.metered.lock();
            let was_metered = m.cost.is_some_and(|c| c.metered || c.over_limit);
            m.cost = cost;
            let now_metered = cost.is_some_and(|c| c.metered || c.over_limit);
            let newly = hold && !m.held;
            let released = !hold && m.held;
            m.held = hold;
            (was_metered != now_metered, newly, released)
        };
        if metered_changed {
            tracing::info!(?cost, "connection cost changed");
            self.push_torrent_settings();
        }
        if newly {
            let why = if cost.is_some_and(|c| c.over_limit) {
                "This connection is over the data limit set in Windows: downloads wait until it's unmetered or the limit is raised."
            } else {
                "This connection is metered: downloads are paused until you're on an unmetered one (Settings › Network)."
            };
            let mut n = 0;
            {
                let mut entries = self.entries.lock();
                for e in entries.values_mut().filter(|e| !e.removed) {
                    let Some(r) = &e.run else { continue };
                    e.hold_for_network = true;
                    r.cancel.cancel();
                    n += 1;
                    e.note(LogKind::Waiting, why.to_string(), false);
                }
            }
            tracing::info!(stopped = n, "metered connection: downloads held");
            self.activity(0, why.into(), false);
        } else if released {
            self.activity(0, "The connection isn't metered any more: downloads continue.".into(), false);
            self.wake.notify_one();
        }
    }

    /// Whether the metered policy holds downloads now.
    pub fn metered_held(&self) -> bool {
        self.metered.lock().held
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn policy_follows_the_setting_and_the_limit() {
        let metered = NetCost { metered: true, ..Default::default() };
        let over = NetCost { over_limit: true, ..Default::default() };
        assert_eq!(policy(None, "pause"), (false, false));
        assert_eq!(policy(Some(NetCost::default()), "pause"), (false, false), "unmetered: nothing changes");
        assert_eq!(policy(Some(metered), "keep"), (false, false));
        assert_eq!(policy(Some(metered), "no_new"), (false, true));
        assert_eq!(policy(Some(metered), "pause"), (true, true));
        assert_eq!(policy(Some(over), "keep"), (true, true), "over the data limit everything waits");
    }
}
