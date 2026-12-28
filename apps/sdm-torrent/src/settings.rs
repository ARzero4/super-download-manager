//! SessionSettings → libtorrent `settings_pack` entries (by libtorrent's setting names).
//! Pure Rust so it is unit-tested without libtorrent.

use sdm_torrent::boost::effective_upload_limit;
use sdm_torrent::{EncryptionMode, SessionSettings};
use std::net::IpAddr;

#[derive(Debug, Clone, PartialEq)]
pub enum Value {
    Int(i64),
    Bool(bool),
    Str(String),
}

fn clamp_rate(v: u64) -> i64 {
    v.min(i32::MAX as u64) as i64
}

fn host_port(ip: IpAddr, port: u16) -> String {
    match ip {
        IpAddr::V4(a) => format!("{a}:{port}"),
        IpAddr::V6(a) => format!("[{a}]:{port}"),
    }
}

/// Connections for all torrents together unless the user set a number.
pub const DEFAULT_CONNECTIONS: u32 = 300;

/// `listen_port` is the port to use (0 = any).
pub fn lt_settings(
    s: &SessionSettings,
    listen_port: u16,
    version: &str,
) -> Vec<(&'static str, Value)> {
    use Value::*;
    let (listen, outgoing) = match s.bind_ip {
        Some(ip) => {
            // The adapter's other addresses too (IPv6), each once.
            let mut all = vec![ip];
            for x in &s.bind_extra {
                if !all.contains(x) {
                    all.push(*x);
                }
            }
            (
                all.iter().map(|a| host_port(*a, listen_port)).collect::<Vec<_>>().join(","),
                all.iter().map(|a| a.to_string()).collect::<Vec<_>>().join(","),
            )
        }
        None => (
            format!("0.0.0.0:{listen_port},[::]:{listen_port}"),
            String::new(),
        ),
    };
    // libtorrent: pe_forced = 0, pe_enabled = 1, pe_disabled = 2; pe_both = 3.
    let enc = match s.encryption {
        EncryptionMode::Require => 0,
        EncryptionMode::Prefer => 1,
        EncryptionMode::Disabled => 2,
    };
    let mut v = vec![
        ("download_rate_limit", Int(clamp_rate(s.download_limit))),
        (
            "upload_rate_limit",
            Int(clamp_rate(effective_upload_limit(s))),
        ),
        ("listen_interfaces", Str(listen)),
        ("outgoing_interfaces", Str(outgoing)),
        ("enable_upnp", Bool(s.upnp && !s.network_blocked)),
        ("enable_natpmp", Bool(s.natpmp && !s.network_blocked)),
        ("enable_dht", Bool(s.dht)),
        ("enable_lsd", Bool(s.lsd && !s.anonymous)),
        ("out_enc_policy", Int(enc)),
        ("in_enc_policy", Int(enc)),
        ("allowed_enc_level", Int(3)),
        // F-8 (2026-12-06, live A/B on the owner's Wi-Fi, two interleaved rounds): TCP-only
        // 2.64 and 1.18 MB/s against 0.87 and 0.88 MB/s with uTP; uTP peers took most
        // connection slots and sent little (LEDBAT backs off on Wi-Fi's own delay swings;
        // on loopback both are equal). So SDM opens its own connections over TCP and still
        // accepts uTP from peers that can only reach it that way. With TCP off, uTP it is.
        ("enable_outgoing_utp", Bool(s.utp && !s.tcp)),
        ("enable_incoming_utp", Bool(s.utp)),
        ("enable_outgoing_tcp", Bool(s.tcp)),
        ("enable_incoming_tcp", Bool(s.tcp)),
        ("anonymous_mode", Bool(s.anonymous)),
        // Speed Boost: talk to every tracker in every tier, not just the first that works.
        ("announce_to_all_tiers", Bool(true)),
        ("announce_to_all_trackers", Bool(true)),
        // Fewer new connection attempts a second (libtorrent's and qBittorrent's default is
        // 30). At 30 a big swarm kept ~150 handshakes half-open, which home routers and
        // phone hotspots handle badly: their NAT tables fill and every connection suffers.
        // 2026-12-06 (docs/SPEED_PLAN.md §0, F-4): 30 attempts a second, each given up
        // after 7 s: worst case 210 half-open sockets, fewer than the old 15 × 15 s, but
        // twice the tries, so a big swarm fills the peer slots instead of plateauing.
        ("connection_speed", Int(30)),
        ("peer_connect_timeout", Int(7)),
        ("torrent_connect_boost", Int(60)),
        ("max_peerlist_size", Int(4000)),
        // F-6 tried 10 % every minute; measured on the owner's torrent (2026-12-06) it
        // dropped seeds that were about to unchoke us (a seed serving others sends nothing
        // until our turn): connected seeds fell from ~200 to ~100. libtorrent's own values
        // (4 % every 5 minutes) did better: 1.58 → 1.78 MB/s. Set explicitly to say so.
        ("peer_turnover", Int(4)),
        ("peer_turnover_interval", Int(300)),
        // F-7 tried rate_based_choker (2); measured 2026-12-06 (swarm test `transport_ab`):
        // a fresh seed capped at 512 KiB/s delivered its first download at 166 KiB/s
        // (24.6 s for 4 MiB) instead of ~450 KiB/s (9 s) with fixed slots: the rate-based
        // choker starts with too few slots and grows them slowly. Fixed slots (0) it is.
        ("choking_algorithm", Int(0)),
        // 20 upload slots instead of libtorrent's 8 (2026-12-06 live A/B on the owner's
        // torrent, two interleaved rounds each in two separate A/Bs: 20 slots won 3 and tied
        // 1; e.g. 4.46 vs 4.12 and 9.62 vs 6.67 MB/s). With 84 peers wanting our data and
        // DownloadFirst capping total upload, more peers get something back and reciprocate.
        ("unchoke_slots_limit", Int(20)),
        // F-8 / T-2: don't hold TCP peers back for uTP ones (libtorrent's default only
        // ever throttles TCP; qBittorrent ships prefer_tcp).
        ("mixed_mode_algorithm", Int(0)),
        // F-10 / T-1: let Windows cache writes instead of write-through + a flush per
        // batch (libtorrent 2.1's Windows default); needed at 10–20 MB/s on HDD/USB.
        ("disk_io_write_mode", Int(0)),
        // Room for bursts (many torrents finishing, resume data for all at shutdown):
        // libtorrent drops alerts past this (default 2000), and a lost resume-data or
        // finished alert is lost for good.
        ("alert_queue_size", Int(10000)),
        // More routers to join the DHT quickly (qBittorrent's set).
        (
            "dht_bootstrap_nodes",
            Str("dht.libtorrent.org:25401,router.bittorrent.com:6881,router.utorrent.com:6881,dht.transmissionbt.com:6881,dht.aelitis.com:6881".into()),
        ),
        (
            "user_agent",
            Str(if s.anonymous {
                String::new()
            } else {
                format!("SDM/{version}")
            }),
        ),
    ];
    // F-5: room for the extra peers (libtorrent's default is 200; qBittorrent's 500).
    let limit = s.max_connections.unwrap_or(DEFAULT_CONNECTIONS);
    v.push(("connections_limit", Int(limit.min(i32::MAX as u32) as i64)));
    v
}

#[cfg(test)]
mod tests {
    use super::*;

    fn get<'a>(v: &'a [(&'static str, Value)], k: &str) -> &'a Value {
        &v.iter().find(|(n, _)| *n == k).unwrap().1
    }

    #[test]
    fn boost_defaults() {
        let v = lt_settings(&SessionSettings::default(), 6881, "0.1.0");
        assert_eq!(
            get(&v, "out_enc_policy"),
            &Value::Int(1),
            "encryption prefer, not force"
        );
        assert_eq!(get(&v, "enable_outgoing_utp"), &Value::Bool(false), "outgoing over TCP (F-8)");
        assert_eq!(get(&v, "enable_incoming_utp"), &Value::Bool(true));
        assert_eq!(get(&v, "enable_outgoing_tcp"), &Value::Bool(true));
        let utp_only = lt_settings(&SessionSettings { tcp: false, ..SessionSettings::default() }, 6881, "0.1.0");
        assert_eq!(get(&utp_only, "enable_outgoing_utp"), &Value::Bool(true), "without TCP, uTP");
        assert_eq!(get(&v, "enable_dht"), &Value::Bool(true));
        assert_eq!(get(&v, "enable_upnp"), &Value::Bool(true));
        assert_eq!(
            get(&v, "listen_interfaces"),
            &Value::Str("0.0.0.0:6881,[::]:6881".into())
        );
    }

    #[test]
    fn bind_and_anonymous() {
        let s = SessionSettings {
            bind_ip: Some("10.8.0.2".parse().unwrap()),
            anonymous: true,
            measured_uplink: Some(1_000_000),
            ..Default::default()
        };
        let v = lt_settings(&s, 5000, "0.1.0");
        assert_eq!(
            get(&v, "listen_interfaces"),
            &Value::Str("10.8.0.2:5000".into())
        );
        assert_eq!(
            get(&v, "outgoing_interfaces"),
            &Value::Str("10.8.0.2".into())
        );
        assert_eq!(get(&v, "enable_lsd"), &Value::Bool(false));
        assert_eq!(get(&v, "anonymous_mode"), &Value::Bool(true));
        assert_eq!(get(&v, "upload_rate_limit"), &Value::Int(800_000));
        // The adapter's IPv6 address joins the IPv4 one.
        let s6 = SessionSettings {
            bind_extra: vec!["2401:4900::17".parse().unwrap()],
            ..s
        };
        let v = lt_settings(&s6, 5000, "0.1.0");
        assert_eq!(
            get(&v, "listen_interfaces"),
            &Value::Str("10.8.0.2:5000,[2401:4900::17]:5000".into())
        );
        assert_eq!(
            get(&v, "outgoing_interfaces"),
            &Value::Str("10.8.0.2,2401:4900::17".into())
        );
    }

    #[test]
    fn speed_settings() {
        let v = lt_settings(&SessionSettings::default(), 6881, "0.1.0");
        assert_eq!(get(&v, "connection_speed"), &Value::Int(30));
        assert_eq!(get(&v, "peer_connect_timeout"), &Value::Int(7));
        assert_eq!(get(&v, "connections_limit"), &Value::Int(300));
        assert_eq!(get(&v, "choking_algorithm"), &Value::Int(0));
        assert_eq!(get(&v, "unchoke_slots_limit"), &Value::Int(20));
        assert_eq!(get(&v, "mixed_mode_algorithm"), &Value::Int(0));
        assert_eq!(get(&v, "disk_io_write_mode"), &Value::Int(0));
        let own = SessionSettings { max_connections: Some(120), ..Default::default() };
        assert_eq!(get(&lt_settings(&own, 6881, "0.1.0"), "connections_limit"), &Value::Int(120));
    }
}
