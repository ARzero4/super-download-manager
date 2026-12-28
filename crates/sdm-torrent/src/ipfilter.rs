//! IP filter lists: eMule `ipfilter.dat` and PeerGuardian `.p2p` text formats.
//!
//! - eMule: `001.009.096.105 - 001.009.096.105 , 000 , Some Org` (access level ≤ 127 = blocked).
//! - P2P:   `Some Org:1.9.96.105-1.9.96.105`
//!
//! Comment lines start with `#` or `//`. Unparseable lines are skipped and counted.

use serde::{Deserialize, Serialize};
use std::net::{IpAddr, Ipv4Addr};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct IpRange {
    pub first: IpAddr,
    pub last: IpAddr,
}

#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct ParsedFilter {
    pub blocked: Vec<IpRange>,
    pub skipped_lines: usize,
}

/// IPv4 with optional leading zeros in each octet (eMule lists pad them: `001.002.003.004`).
fn parse_v4_padded(s: &str) -> Option<Ipv4Addr> {
    let mut o = [0u8; 4];
    let mut parts = s.trim().split('.');
    for b in &mut o {
        let p = parts.next()?;
        if p.is_empty() || p.len() > 3 || !p.bytes().all(|c| c.is_ascii_digit()) {
            return None;
        }
        *b = p.parse::<u16>().ok().filter(|&v| v <= 255)? as u8;
    }
    parts.next().is_none().then(|| Ipv4Addr::from(o))
}

fn parse_ip(s: &str) -> Option<IpAddr> {
    let s = s.trim();
    parse_v4_padded(s)
        .map(IpAddr::V4)
        .or_else(|| s.parse::<IpAddr>().ok())
}

fn parse_range(s: &str) -> Option<IpRange> {
    // IPv6 addresses contain no '-', so splitting on the first '-' is safe.
    let (a, b) = s.split_once('-')?;
    let (first, last) = (parse_ip(a)?, parse_ip(b)?);
    if first.is_ipv4() != last.is_ipv4() || first > last {
        return None;
    }
    Some(IpRange { first, last })
}

/// Parse either format (detected per line).
pub fn parse(text: &str) -> ParsedFilter {
    let mut out = ParsedFilter::default();
    for line in text.lines() {
        let l = line.trim();
        if l.is_empty() || l.starts_with('#') || l.starts_with("//") {
            continue;
        }
        let parsed = if l.contains(',') {
            // eMule: range , level , description
            let mut f = l.splitn(3, ',');
            let range = f.next().and_then(parse_range);
            let level = f.next().and_then(|v| v.trim().parse::<u32>().ok());
            match (range, level) {
                (Some(r), Some(lv)) if lv <= 127 => Some(Some(r)),
                (Some(_), Some(_)) => Some(None), // allowed range: not an error, not blocked
                (Some(r), None) => Some(Some(r)),
                _ => None,
            }
        } else if let Some((_, range)) = l.rsplit_once(':').filter(|(_, r)| r.contains('.')) {
            parse_range(range).map(Some)
        } else {
            parse_range(l).map(Some)
        };
        match parsed {
            Some(Some(r)) => out.blocked.push(r),
            Some(None) => {}
            None => out.skipped_lines += 1,
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn both_formats() {
        let t = "# list\n\
            001.009.096.105 - 001.009.096.110 , 000 , Org A\n\
            002.000.000.000 - 002.000.000.255 , 200 , allowed\n\
            Org B:3.3.3.0-3.3.3.255\n\
            Org: with colon:4.4.4.4-4.4.4.4\n\
            garbage\n\
            10.0.0.9 - 10.0.0.1 , 0 , reversed\n";
        let p = parse(t);
        assert_eq!(p.blocked.len(), 3, "{p:?}");
        assert_eq!(p.blocked[0].first, "1.9.96.105".parse::<IpAddr>().unwrap());
        assert_eq!(p.blocked[0].last, "1.9.96.110".parse::<IpAddr>().unwrap());
        assert_eq!(p.blocked[1].first, "3.3.3.0".parse::<IpAddr>().unwrap());
        assert_eq!(p.blocked[2].last, "4.4.4.4".parse::<IpAddr>().unwrap());
        assert_eq!(p.skipped_lines, 2);
    }
}
