//! Speed Boost helpers that don't need a torrent library: the upload auto cap, the
//! extra-tracker rule (public torrents only), and the "why is it slow?" diagnosis.
//!
//! What Boost never does: fake upload numbers, pretend to be another client, add
//! trackers to private torrents, use DHT/PEX/LSD on private torrents, or open
//! hundreds of connections.

use crate::types::*;
use serde::{Deserialize, Serialize};
use std::collections::VecDeque;

/// Upload limit that keeps the line's uplink from saturating: about 80% of the
/// measured uplink (bytes/s). A saturated uplink delays the TCP acknowledgements every
/// download depends on; some upload is still needed because peers reward uploaders.
///
/// Never below 256 KiB/s: the meter learns from what peers ask for, which can be far
/// below the line (it learned 40 KB/s on a 20 Mbit/s line), and a cap that low makes
/// peers stop sending (2026-12-06 review).
pub fn auto_upload_cap(measured_uplink: u64) -> u64 {
    const FLOOR: u64 = 256 * 1024;
    if measured_uplink == 0 {
        return 0;
    }
    (measured_uplink / 10 * 8).max(FLOOR)
}

/// Learns the line's uplink from the session's own upload rate, so the auto cap can work
/// without a speed test. While nothing caps upload, the sustained (median over 5 s) peak over
/// the first 90 s of real uploading is taken as the uplink: an uncapped BitTorrent upload
/// fills the line. After that it stops learning (the cap now holds the rate below the
/// line, so higher readings can't happen). The engine starts a new meter each run.
#[derive(Debug, Default)]
pub struct UplinkMeter {
    window: VecDeque<(f64, u64)>,
    last_t: Option<f64>,
    learning_secs: f64,
    peak: u64,
    measured: Option<u64>,
}

impl UplinkMeter {
    const WINDOW_SECS: f64 = 5.0;
    const LEARN_SECS: f64 = 90.0;
    /// Below this the line clearly isn't busy; such a reading says nothing.
    const MIN_RATE: u64 = 16 * 1024;

    /// Feed the session upload rate (bytes/s) at time `t` (seconds) and the upload
    /// limit in force (0 = none). Returns the uplink once it has been learned.
    pub fn sample(&mut self, t: f64, rate: u64, limit: u64) -> Option<u64> {
        let dt = self.last_t.map_or(0.0, |l| (t - l).clamp(0.0, 5.0));
        self.last_t = Some(t);
        self.window.push_back((t, rate));
        while self.window.front().is_some_and(|&(s, _)| s < t - Self::WINDOW_SECS) {
            self.window.pop_front();
        }
        if self.measured.is_some() {
            return None;
        }
        // A full window only: one burst isn't the line's speed.
        if self.window.front().is_none_or(|&(s, _)| s > t - Self::WINDOW_SECS + 1.5) {
            return None;
        }
        // The window's median: steady like an average, but one burst can't move it.
        let mut rates: Vec<u64> = self.window.iter().map(|&(_, r)| r).collect();
        rates.sort_unstable();
        let avg = rates[rates.len() / 2];
        let held_by_limit = limit > 0 && avg * 10 >= limit * 9;
        if held_by_limit || avg < Self::MIN_RATE {
            return None;
        }
        self.learning_secs += dt;
        self.peak = self.peak.max(avg);
        if self.learning_secs >= Self::LEARN_SECS {
            self.measured = Some(self.peak);
            return self.measured;
        }
        None
    }

    pub fn measured(&self) -> Option<u64> {
        self.measured
    }
}

/// "Download first": while anything downloads, upload follows download, capped at half
/// the download rate (median of the last 8 s), never below 512 KiB/s.
///
/// The floor was 64 KB/s until 2026-12-06: on the owner's torrent that made a spiral
/// (less download → less upload allowed → peers send less → less download): 1.24 MB/s as
/// shipped, 1.58 MB/s with upload fixed at 1 MB/s, of which peers took only ~380 KB/s.
/// While downloading only the user's own limit lowers it further, never the learned
/// uplink cap (which reflects demand, not the line).
///
/// A peak-based uplink estimate isn't enough on mobile, hotspot and other variable
/// links: measured on 2026-12-05, a swarm took 2–3.4 MB/s of upload while download fell
/// from 4 MB/s to 20 KB/s, because the full uplink delayed every ACK. Tying the cap to
/// download heals itself: when download falls, the cap falls, the uplink clears and
/// download recovers. Peers still get a fair share (tit-for-tat needs some upload).
/// When nothing downloads, `base` (the user's limit or the learned-uplink cap) applies.
#[derive(Debug, Default)]
pub struct DownloadFirst {
    downs: VecDeque<u64>,
    applied: Option<u64>,
}

impl DownloadFirst {
    pub const FLOOR: u64 = 512 * 1024;
    const SAMPLES: usize = 8;

    /// Feed one sample a second: the session download rate, whether any torrent is
    /// downloading (with peers), the user's own upload limit, and the cap in force when
    /// nothing downloads (0 = none). Returns the upload limit to apply (0 = none) when it
    /// should change by more than 15 %.
    pub fn sample(&mut self, down: u64, downloading: bool, user_limit: u64, idle_cap: u64) -> Option<u64> {
        let base = if downloading { user_limit } else { idle_cap };
        let target = if downloading {
            self.downs.push_back(down);
            while self.downs.len() > Self::SAMPLES {
                self.downs.pop_front();
            }
            let mut v: Vec<u64> = self.downs.iter().copied().collect();
            v.sort_unstable();
            let follow = (v[v.len() / 2] / 2).max(Self::FLOOR);
            if base == 0 { follow } else { follow.min(base) }
        } else {
            self.downs.clear();
            base
        };
        let change = match self.applied {
            None => true,
            Some(a) if a == 0 || target == 0 => a != target,
            Some(a) => a.abs_diff(target) * 100 > a * 15,
        };
        change.then(|| {
            self.applied = Some(target);
            target
        })
    }

    /// Something else just set the upload limit (new settings): apply ours again on the
    /// next sample.
    pub fn overridden(&mut self) {
        self.applied = None;
    }
}

/// The upload limit to apply, combining the user's limit and the auto cap
/// (0 = unlimited).
pub fn effective_upload_limit(s: &SessionSettings) -> u64 {
    let auto = match (s.upload_auto_cap, s.measured_uplink) {
        (true, Some(u)) if u > 0 => auto_upload_cap(u),
        _ => 0,
    };
    match (s.upload_limit, auto) {
        (0, a) => a,
        (u, 0) => u,
        (u, a) => u.min(a),
    }
}

/// Trackers Speed Boost may add to a torrent: none for private torrents (BEP 27) or
/// when Boost is off; otherwise the extra list minus what the torrent already has.
/// Only `http`, `https` and `udp` announce URLs are accepted.
pub fn trackers_to_add(
    private: bool,
    boost: bool,
    existing: &[String],
    extra: &[String],
) -> Vec<String> {
    if private || !boost {
        return Vec::new();
    }
    let norm = |u: &str| u.trim().trim_end_matches('/').to_ascii_lowercase();
    let mut have: Vec<String> = existing.iter().map(|u| norm(u)).collect();
    let mut out = Vec::new();
    for u in extra {
        let t = u.trim();
        let ok = ["http://", "https://", "udp://"]
            .iter()
            .any(|p| t.to_ascii_lowercase().starts_with(p));
        if !ok || have.contains(&norm(t)) {
            continue;
        }
        have.push(norm(t));
        out.push(t.to_string());
    }
    out
}

/// Long-lived public trackers Speed Boost adds to public torrents, with the user's own.
/// Each answered a BEP 15 connect on 2026-12-06 and has been listed for years (ngosang's
/// trackerslist "best"; opentor.net and evan.im worked on the owner's torrent). Keep it
/// short: every tracker is an announce every half hour per torrent.
pub const BUILTIN_TRACKERS: &[&str] = &[
    "udp://tracker.opentrackr.org:1337/announce",
    "udp://open.stealth.si:80/announce",
    "udp://tracker.torrent.eu.org:451/announce",
    "udp://open.demonii.com:1337/announce",
    "udp://tracker.qu.ax:6969/announce",
    "udp://explodie.org:6969/announce",
    "udp://opentor.net:6969/announce",
    "udp://evan.im:6969/announce",
    "udp://tracker.dler.org:6969/announce",
];

/// Parse a public tracker list as published online (one URL per line, blank lines and
/// `#` comments ignored).
pub fn parse_tracker_list(text: &str) -> Vec<String> {
    let lines: Vec<String> = text
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty() && !l.starts_with('#'))
        .map(String::from)
        .collect();
    trackers_to_add(false, true, &[], &lines)
}

/// One reason a torrent is slow, with the fix SDM can offer.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "reason", rename_all = "snake_case")]
pub enum SlowReason {
    /// The kill switch is holding all torrent traffic.
    NetworkBlocked,
    /// Nobody can connect to us: port mapping failed and no peer has connected in.
    NotReachable,
    /// UPnP and NAT-PMP are both off, so peers behind NAT can't reach us.
    PortMappingOff,
    /// The router forwards the port, but nobody connects in (provider-level NAT).
    BehindCgnat,
    /// A magnet link with nobody to fetch the torrent's metadata from.
    NoMetadataPeers,
    /// No seeds anywhere: the torrent may never finish.
    NoSeeds,
    /// Only a few seeds in the swarm.
    FewSeeds { seeds: u32 },
    /// No peers at all and no way to find more (DHT/PEX off, trackers failing).
    NoPeers,
    /// Every tracker fails.
    TrackersFailing,
    /// Every tracker fails, but DHT and peer exchange still find peers (a note, not a
    /// fault: a magnet with dead trackers works).
    NoWorkingTracker,
    /// Our upload fills the line, which slows downloads too.
    UploadSaturating,
    /// Peers keep us choked; uploading a little more earns more download.
    ChokedByPeers,
    /// The disk can't keep up.
    DiskBound,
    /// The user's download limit is the cap.
    DownloadLimited { limit: u64 },
    /// Plain peers are much slower than encrypted ones (ISP throttling?).
    PlainPeersThrottled,
}

/// A one-click fix the UI can offer next to a reason.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Fix {
    EnablePortMapping,
    EnableUploadAutoCap,
    EnableDht,
    AddMirrors,
    RaiseDownloadLimit,
    RequireEncryption,
    MoveToFasterDisk,
}

impl SlowReason {
    pub fn fix(&self) -> Option<Fix> {
        match self {
            SlowReason::NotReachable | SlowReason::PortMappingOff => Some(Fix::EnablePortMapping),
            SlowReason::UploadSaturating | SlowReason::ChokedByPeers => {
                Some(Fix::EnableUploadAutoCap)
            }
            SlowReason::NoPeers | SlowReason::TrackersFailing | SlowReason::NoMetadataPeers => {
                Some(Fix::EnableDht)
            }
            SlowReason::NoSeeds | SlowReason::FewSeeds { .. } => Some(Fix::AddMirrors),
            SlowReason::DownloadLimited { .. } => Some(Fix::RaiseDownloadLimit),
            SlowReason::PlainPeersThrottled => Some(Fix::RequireEncryption),
            SlowReason::DiskBound => Some(Fix::MoveToFasterDisk),
            SlowReason::NetworkBlocked | SlowReason::NoWorkingTracker | SlowReason::BehindCgnat => None,
        }
    }

    /// Plain-English text for the "why is it slow?" panel.
    pub fn describe(&self) -> String {
        match self {
            SlowReason::NetworkBlocked => "The VPN adapter is down, so the kill switch is holding torrent traffic.".into(),
            SlowReason::NotReachable => "Other peers can't connect to you. Turn on UPnP/NAT-PMP or forward the port on your router.".into(),
            SlowReason::PortMappingOff => "UPnP and NAT-PMP are off, so peers behind a router may not reach you.".into(),
            SlowReason::BehindCgnat => "Your router forwards the port, but no peer connects in: your provider may share one address among customers (CGNAT).".into(),
            SlowReason::NoMetadataPeers => "Nobody is sharing this magnet link's file list yet.".into(),
            SlowReason::NoSeeds => "No one has the complete file. The download may never finish unless a seed comes back or you add an HTTP mirror.".into(),
            SlowReason::FewSeeds { seeds } => format!("Only {seeds} seed(s) share this torrent; speed depends on them. An HTTP mirror would help."),
            SlowReason::NoPeers => "No peers found. Turn on DHT and peer exchange to find more.".into(),
            SlowReason::TrackersFailing => "Every tracker is failing to answer.".into(),
            SlowReason::NoWorkingTracker => "No tracker answers; peers come from DHT and peer exchange instead.".into(),
            SlowReason::UploadSaturating => "Your upload is filling the line, which slows downloads too. Let SDM cap it automatically.".into(),
            SlowReason::ChokedByPeers => "Peers aren't sending to you; they favour peers that upload. Allow a little more upload.".into(),
            SlowReason::DiskBound => "The disk can't keep up with the download.".into(),
            SlowReason::DownloadLimited { limit } => format!("Your download limit ({} KB/s) is the cap.", limit / 1024),
            SlowReason::PlainPeersThrottled => "Unencrypted peers are much slower than encrypted ones; your ISP may be slowing BitTorrent.".into(),
        }
    }
}

/// Turn a detailed status (with `peer_summary` and `trackers`) into reasons, most
/// important first. Returns nothing for torrents that aren't downloading.
pub fn diagnose(
    t: &TorrentStatus,
    session: &SessionStatus,
    settings: &SessionSettings,
) -> Vec<SlowReason> {
    let mut out = Vec::new();
    if t.paused
        || !matches!(
            t.state,
            TorrentState::Downloading | TorrentState::DownloadingMetadata
        )
    {
        return out;
    }
    if session.network_blocked || settings.network_blocked {
        out.push(SlowReason::NetworkBlocked);
        return out;
    }
    let ps = t.peer_summary.clone().unwrap_or_default();
    let discovery = (settings.dht || settings.pex) && !t.private;

    if !t.has_metadata && t.peers == 0 {
        out.push(SlowReason::NoMetadataPeers);
    }
    let mapping_off = !settings.upnp && !settings.natpmp;
    match session.reachability {
        // With port mapping off, turning it on is the fix to offer first.
        Reachability::NotReachable | Reachability::Unknown if mapping_off && !t.has_incoming => {
            out.push(SlowReason::PortMappingOff)
        }
        Reachability::NotReachable if !t.has_incoming => out.push(SlowReason::NotReachable),
        Reachability::MappedUnreached { .. } if !t.has_incoming => out.push(SlowReason::BehindCgnat),
        _ => {}
    }
    if t.has_metadata {
        let seeds_known = t.seeds.max(t.swarm_seeds.unwrap_or(0));
        if seeds_known == 0 && ps.web_seeds == 0 && t.web_seeds.is_empty() {
            out.push(SlowReason::NoSeeds);
        } else if seeds_known > 0 && seeds_known < 3 && ps.web_seeds == 0 {
            out.push(SlowReason::FewSeeds { seeds: seeds_known });
        }
    }
    let trackers_failing =
        !t.trackers.is_empty() && t.trackers.iter().all(|tr| !tr.working && tr.fails > 0);
    if t.peers == 0
        && t.connect_candidates == 0
        && t.has_metadata
        && (!discovery || trackers_failing)
    {
        out.push(SlowReason::NoPeers);
    } else if trackers_failing && !discovery {
        out.push(SlowReason::TrackersFailing);
    } else if trackers_failing {
        out.push(SlowReason::NoWorkingTracker);
    }
    if let Some(up) = settings.measured_uplink.or(session.measured_uplink).filter(|&u| u > 0) {
        let limit = session.effective_upload_limit;
        if session.upload_rate * 10 >= up * 9 && (limit == 0 || limit * 10 >= up * 9) {
            out.push(SlowReason::UploadSaturating);
        }
    }
    let remote = t.peers.saturating_sub(ps.web_seeds);
    if remote >= 3 && ps.choked_by_peer * 10 >= remote * 8 {
        out.push(SlowReason::ChokedByPeers);
    }
    if t.peers > 0 && ps.waiting_disk * 2 >= t.peers.max(1) {
        out.push(SlowReason::DiskBound);
    }
    if settings.download_limit > 0 && session.download_rate * 10 >= settings.download_limit * 9 {
        out.push(SlowReason::DownloadLimited {
            limit: settings.download_limit,
        });
    }
    if settings.encryption == EncryptionMode::Prefer && ps.encrypted >= 2 && ps.plain >= 2 {
        let enc = ps.encrypted_rate / ps.encrypted as u64;
        let plain = ps.plain_rate / ps.plain as u64;
        if enc > 16 * 1024 && plain * 3 < enc {
            out.push(SlowReason::PlainPeersThrottled);
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn upload_cap_is_80_percent_with_a_floor() {
        assert_eq!(auto_upload_cap(0), 0);
        assert_eq!(auto_upload_cap(1_000_000), 800_000);
        assert_eq!(auto_upload_cap(5_000), 256 * 1024);
        assert_eq!(auto_upload_cap(300_000), 256 * 1024);
        let mut s = SessionSettings {
            measured_uplink: Some(1_000_000),
            ..Default::default()
        };
        assert_eq!(effective_upload_limit(&s), 800_000);
        s.upload_limit = 100_000;
        assert_eq!(effective_upload_limit(&s), 100_000);
        s.upload_auto_cap = false;
        s.upload_limit = 0;
        assert_eq!(effective_upload_limit(&s), 0);
    }

    #[test]
    fn private_torrents_get_no_extra_trackers() {
        let extra = vec![
            "udp://a.example:1337/announce".to_string(),
            "http://b.example/announce".into(),
        ];
        assert!(trackers_to_add(true, true, &[], &extra).is_empty());
        assert!(trackers_to_add(false, false, &[], &extra).is_empty());
        let existing = vec!["http://B.example/announce/".to_string()];
        assert_eq!(
            trackers_to_add(false, true, &existing, &extra),
            vec!["udp://a.example:1337/announce".to_string()]
        );
    }

    #[test]
    fn tracker_list_parsing() {
        let t = "udp://a.example:1/announce\n\n# comment\nwss://x.example\nhttp://b.example/announce\nudp://a.example:1/announce\n";
        assert_eq!(
            parse_tracker_list(t),
            vec![
                "udp://a.example:1/announce".to_string(),
                "http://b.example/announce".into()
            ]
        );
    }

    fn downloading() -> TorrentStatus {
        TorrentStatus {
            state: TorrentState::Downloading,
            has_metadata: true,
            peers: 5,
            seeds: 4,
            peer_summary: Some(PeerSummary::default()),
            ..Default::default()
        }
    }

    #[test]
    fn a_mapping_nobody_uses_is_reported_as_cgnat() {
        let ss = SessionStatus { reachability: Reachability::MappedUnreached { external_port: 6881 }, ..Default::default() };
        let mut t = downloading();
        assert_eq!(diagnose(&t, &ss, &SessionSettings::default()), vec![SlowReason::BehindCgnat]);
        t.has_incoming = true;
        assert!(diagnose(&t, &ss, &SessionSettings::default()).is_empty(), "someone connected in after all");
    }

    #[test]
    fn dead_trackers_with_dht_are_a_note_not_a_fault() {
        let dead = TrackerStatus { url: "udp://gone/announce".into(), fails: 4, problem: TrackerProblem::Gone, ..Default::default() };
        let mut t = downloading();
        t.trackers = vec![dead.clone()];
        let r = diagnose(&t, &SessionStatus::default(), &SessionSettings::default());
        assert_eq!(r, vec![SlowReason::NoWorkingTracker]);
        assert_eq!(r[0].fix(), None);
        // One working tracker: nothing to say.
        t.trackers.push(TrackerStatus { url: "udp://ok/announce".into(), working: true, ..Default::default() });
        assert!(diagnose(&t, &SessionStatus::default(), &SessionSettings::default()).is_empty());
        // Without DHT and peer exchange, failing trackers are the fault.
        t.trackers = vec![dead];
        let off = SessionSettings { dht: false, pex: false, ..SessionSettings::default() };
        assert_eq!(diagnose(&t, &SessionStatus::default(), &off), vec![SlowReason::TrackersFailing]);
    }

    #[test]
    fn diagnosis_reasons() {
        let s = SessionSettings::default();
        let mut ss = SessionStatus::default();
        assert!(diagnose(&downloading(), &ss, &s).is_empty());

        ss.reachability = Reachability::NotReachable;
        let mut t = downloading();
        t.seeds = 1;
        t.swarm_seeds = Some(1);
        let r = diagnose(&t, &ss, &s);
        assert_eq!(
            r,
            vec![SlowReason::NotReachable, SlowReason::FewSeeds { seeds: 1 }]
        );
        assert_eq!(r[0].fix(), Some(Fix::EnablePortMapping));
        // Mapping turned off: say that, not the generic "not reachable".
        let off = SessionSettings {
            upnp: false,
            natpmp: false,
            ..SessionSettings::default()
        };
        assert_eq!(diagnose(&t, &ss, &off)[0], SlowReason::PortMappingOff);
        // Someone connected in: reachable after all.
        t.has_incoming = true;
        assert!(!diagnose(&t, &ss, &off).contains(&SlowReason::PortMappingOff));

        let mut t = downloading();
        t.seeds = 0;
        t.peer_summary = Some(PeerSummary {
            waiting_disk: 4,
            ..Default::default()
        });
        let r = diagnose(&t, &SessionStatus::default(), &s);
        assert!(
            r.contains(&SlowReason::NoSeeds) && r.contains(&SlowReason::DiskBound),
            "{r:?}"
        );

        let s2 = SessionSettings {
            measured_uplink: Some(100_000),
            upload_auto_cap: false,
            ..Default::default()
        };
        let ss2 = SessionStatus {
            upload_rate: 95_000,
            ..Default::default()
        };
        assert!(diagnose(&downloading(), &ss2, &s2).contains(&SlowReason::UploadSaturating));

        let mut t = downloading();
        t.peer_summary = Some(PeerSummary {
            encrypted: 2,
            plain: 3,
            encrypted_rate: 2_000_000,
            plain_rate: 90_000,
            ..Default::default()
        });
        assert!(
            diagnose(&t, &SessionStatus::default(), &s).contains(&SlowReason::PlainPeersThrottled)
        );

        let mut t = downloading();
        t.paused = true;
        t.seeds = 0;
        assert!(diagnose(&t, &ss, &s).is_empty());
    }

    #[test]
    fn the_uplink_is_learned_from_a_sustained_uncapped_upload() {
        let mut m = UplinkMeter::default();
        let mut got = None;
        // Ramps up, then holds 700 KB/s with noise; a one-second spike doesn't count.
        for t in 0..200 {
            let rate = if t == 3 { 5_000_000 } else if t < 20 { t * 30_000 } else { 700_000 + (t % 3) * 10_000 };
            if let Some(u) = m.sample(t as f64, rate, 0) {
                got = Some((t, u));
            }
        }
        let (t, u) = got.expect("learned");
        assert!(t >= 90, "learned too early: {t}");
        assert!((690_000..=720_000).contains(&u), "{u}");
        assert_eq!(m.measured(), Some(u));
        // Once learned it stays put.
        assert_eq!(m.sample(300.0, 2_000_000, 0), None);
    }

    #[test]
    fn a_user_limit_or_an_idle_line_teaches_nothing() {
        let mut m = UplinkMeter::default();
        for t in 0..300 {
            assert_eq!(m.sample(t as f64, 100_000, 100_000), None, "held by the user's limit");
        }
        let mut m = UplinkMeter::default();
        for t in 0..300 {
            assert_eq!(m.sample(t as f64, 2_000, 0), None, "too little upload to say anything");
        }
    }

    #[test]
    fn upload_follows_download_and_recovers() {
        let mut g = DownloadFirst::default();
        // Starting: nothing downloaded yet, so the floor.
        assert_eq!(g.sample(0, true, 0, 0), Some(DownloadFirst::FLOOR));
        // Download climbs to 4 MB/s: upload may use half once the median gets there.
        let mut last = None;
        for _ in 0..8 {
            if let Some(c) = g.sample(4_000_000, true, 0, 0) {
                last = Some(c);
            }
        }
        assert_eq!(last, Some(2_000_000));
        // Download collapses: the cap follows it down to the floor.
        for _ in 0..8 {
            g.sample(20_000, true, 0, 0);
        }
        assert_eq!(g.applied, Some(DownloadFirst::FLOOR), "never below 512 KiB/s");
        assert_eq!(g.sample(20_000, true, 0, 0), None, "already at the floor");
        assert_eq!(g.applied, Some(DownloadFirst::FLOOR));
        // A user limit below the follow value wins.
        let mut g = DownloadFirst::default();
        for _ in 0..8 {
            g.sample(4_000_000, true, 500_000, 500_000);
        }
        assert_eq!(g.applied, Some(500_000));
        // Nothing downloading: back to the base cap (0 = unlimited).
        assert_eq!(g.sample(0, false, 0, 0), Some(0));
        assert_eq!(g.sample(0, false, 0, 0), None);
    }

    #[test]
    fn a_learned_cap_doesnt_hold_upload_down_while_downloading() {
        let mut g = DownloadFirst::default();
        // The learned (demand-based) cap is 32 KB/s; while downloading it doesn't apply.
        for _ in 0..8 {
            g.sample(200_000, true, 0, 32 * 1024);
        }
        assert_eq!(g.applied, Some(DownloadFirst::FLOOR));
        // Seeding only: the idle cap applies.
        assert_eq!(g.sample(0, false, 0, 300_000), Some(300_000));
        assert_eq!(auto_upload_cap(40_000), 256 * 1024, "a demand-based reading can't cap below 256 KiB/s");
        assert_eq!(auto_upload_cap(10_000_000), 8_000_000);
    }

    #[test]
    fn small_changes_are_not_reapplied() {
        let mut g = DownloadFirst::default();
        for _ in 0..8 {
            g.sample(4_000_000, true, 0, 0);
        }
        assert_eq!(g.applied, Some(2_000_000));
        for _ in 0..8 {
            assert_eq!(g.sample(4_400_000, true, 0, 0), None, "within 15 %");
        }
    }
}
