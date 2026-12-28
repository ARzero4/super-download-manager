//! A torrent's magnet link and `.torrent` file, for "Copy magnet link" and "Save .torrent
//! file" (docs/FEATURE_PLAN.md F-4.8).
//!
//! SDM keeps no `.torrent` files: a torrent added from a magnet link never had one. The
//! engine's resume data (`<data>/torrents/<hash>.resume`, bencoded) holds the torrent's
//! `info` dictionary and its trackers, which is all a `.torrent` file is. The `info` bytes
//! are copied as they are, so the file has the same info-hash.

/// `magnet:?xt=urn:btih:<hash>&dn=<name>&tr=<tracker>…` (BEP 9).
pub fn magnet_uri(hash: &str, name: &str, trackers: &[String]) -> String {
    // application/x-www-form-urlencoded, as browsers and torrent clients write them.
    let enc = |s: &str| {
        let mut o = String::new();
        for &c in s.as_bytes() {
            match c {
                b'a'..=b'z' | b'A'..=b'Z' | b'0'..=b'9' | b'-' | b'.' | b'_' | b'*' => o.push(c as char),
                b' ' => o.push('+'),
                _ => o.push_str(&format!("%{c:02X}")),
            }
        }
        o
    };
    let mut m = format!("magnet:?xt=urn:btih:{}", hash.to_ascii_lowercase());
    if !name.is_empty() {
        m.push_str("&dn=");
        m.push_str(&enc(name));
    }
    let mut seen = std::collections::HashSet::new();
    for t in trackers.iter().map(|t| t.trim()).filter(|t| !t.is_empty()) {
        if seen.insert(t.to_string()) {
            m.push_str("&tr=");
            m.push_str(&enc(t));
        }
    }
    m
}

/// A `.torrent` file from resume data: its `info` dictionary (byte for byte) and its
/// trackers by tier. None when the resume data has no `info` (a magnet link whose details
/// never came).
pub fn torrent_file_from_resume(resume: &[u8]) -> Option<Vec<u8>> {
    let info = dict_get(resume, b"info")?;
    if info.first() != Some(&b'd') {
        return None;
    }
    // "trackers": a list of tiers, each a list of URLs.
    let tiers: Vec<Vec<Vec<u8>>> = dict_get(resume, b"trackers")
        .map(|l| list_items(l).into_iter().map(|tier| list_items(tier).into_iter().filter_map(byte_string).filter(|u| !u.is_empty()).collect::<Vec<_>>()).filter(|t| !t.is_empty()).collect())
        .unwrap_or_default();
    // Dictionary keys in sorted order: announce, announce-list, info.
    let mut out = b"d".to_vec();
    if let Some(first) = tiers.first().and_then(|t| t.first()) {
        push_str(&mut out, b"announce");
        push_str(&mut out, first);
        push_str(&mut out, b"announce-list");
        out.push(b'l');
        for tier in &tiers {
            out.push(b'l');
            for u in tier {
                push_str(&mut out, u);
            }
            out.push(b'e');
        }
        out.push(b'e');
    }
    push_str(&mut out, b"info");
    out.extend_from_slice(info);
    out.push(b'e');
    Some(out)
}

/// The trackers in resume data, tier by tier.
pub fn resume_trackers(resume: &[u8]) -> Vec<String> {
    dict_get(resume, b"trackers")
        .map(|l| list_items(l).into_iter().flat_map(list_items).filter_map(byte_string).filter_map(|u| String::from_utf8(u).ok()).collect())
        .unwrap_or_default()
}

fn push_str(out: &mut Vec<u8>, s: &[u8]) {
    out.extend_from_slice(s.len().to_string().as_bytes());
    out.push(b':');
    out.extend_from_slice(s);
}

/// Where the bencoded value starting at `i` ends (one past its last byte).
fn value_end(b: &[u8], i: usize) -> Option<usize> {
    match *b.get(i)? {
        b'i' => Some(i + b[i..].iter().position(|&c| c == b'e')? + 1),
        b'l' | b'd' => {
            let mut j = i + 1;
            while *b.get(j)? != b'e' {
                j = value_end(b, j)?;
            }
            Some(j + 1)
        }
        b'0'..=b'9' => {
            let colon = i + b[i..].iter().position(|&c| c == b':')?;
            let len: usize = std::str::from_utf8(&b[i..colon]).ok()?.parse().ok()?;
            let end = colon.checked_add(1)?.checked_add(len)?;
            (end <= b.len()).then_some(end)
        }
        _ => None,
    }
}

/// The contents of a bencoded byte string.
fn byte_string(v: &[u8]) -> Option<Vec<u8>> {
    let colon = v.iter().position(|&c| c == b':')?;
    let len: usize = std::str::from_utf8(&v[..colon]).ok()?.parse().ok()?;
    v.get(colon + 1..colon + 1 + len).map(<[u8]>::to_vec)
}

/// The raw value of `key` in the top-level dictionary `b`.
fn dict_get<'a>(b: &'a [u8], key: &[u8]) -> Option<&'a [u8]> {
    if b.first() != Some(&b'd') {
        return None;
    }
    let mut i = 1;
    while *b.get(i)? != b'e' {
        let k_end = value_end(b, i)?;
        let k = byte_string(&b[i..k_end])?;
        let v_end = value_end(b, k_end)?;
        if k == key {
            return Some(&b[k_end..v_end]);
        }
        i = v_end;
    }
    None
}

/// The raw items of a bencoded list.
fn list_items(b: &[u8]) -> Vec<&[u8]> {
    let mut out = Vec::new();
    if b.first() != Some(&b'l') {
        return out;
    }
    let mut i = 1;
    while let Some(&c) = b.get(i) {
        if c == b'e' {
            break;
        }
        let Some(end) = value_end(b, i) else { break };
        out.push(&b[i..end]);
        i = end;
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn magnet_links_carry_name_and_trackers_once() {
        let m = magnet_uri("ABCDEF0123456789ABCDEF0123456789ABCDEF01", "My Show S01 [1080p]", &["udp://t.example:80/announce".into(), "udp://t.example:80/announce".into(), " ".into(), "https://t2.example/a?x=1&y=2".into()]);
        assert_eq!(
            m,
            "magnet:?xt=urn:btih:abcdef0123456789abcdef0123456789abcdef01&dn=My+Show+S01+%5B1080p%5D&tr=udp%3A%2F%2Ft.example%3A80%2Fannounce&tr=https%3A%2F%2Ft2.example%2Fa%3Fx%3D1%26y%3D2"
        );
        assert_eq!(magnet_uri("ab", "", &[]), "magnet:?xt=urn:btih:ab");
    }

    #[test]
    fn a_torrent_file_is_rebuilt_from_resume_data() {
        let info = b"d6:lengthi5e4:name5:a.bin12:piece lengthi16384e6:pieces20:aaaaaaaaaaaaaaaaaaaae";
        let resume = [
            b"d11:file-formati1e".as_slice(),
            b"4:info",
            info,
            b"8:trackersll21:udp://a.example:1/annel18:http://b.example/aee",
            b"e",
        ]
        .concat();
        let t = torrent_file_from_resume(&resume).unwrap();
        assert_eq!(dict_get(&t, b"info"), Some(info.as_slice()), "the info dictionary is copied byte for byte");
        assert_eq!(byte_string(dict_get(&t, b"announce").unwrap()).unwrap(), b"udp://a.example:1/ann");
        let tiers = list_items(dict_get(&t, b"announce-list").unwrap());
        assert_eq!(tiers.len(), 2);
        assert_eq!(value_end(&t, 0), Some(t.len()), "one well-formed dictionary");
        assert_eq!(resume_trackers(&resume), ["udp://a.example:1/ann", "http://b.example/a"]);
        // No trackers: just the info.
        let bare = [b"d4:info".as_slice(), info, b"e"].concat();
        assert_eq!(torrent_file_from_resume(&bare).unwrap(), bare);
        // A magnet link whose details never came: nothing to save.
        assert!(torrent_file_from_resume(b"d4:name3:abce").is_none());
        assert!(torrent_file_from_resume(b"garbage").is_none());
        assert!(torrent_file_from_resume(b"d4:info5:12").is_none(), "cut off");
    }
}
