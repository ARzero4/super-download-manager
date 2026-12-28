//! HLS playlist parsing (RFC 8216): master and media playlists.

use url::Url;

#[derive(Debug, Clone, PartialEq)]
pub struct Variant {
    pub uri: Url,
    pub bandwidth: u64,
    pub resolution: Option<(u32, u32)>,
    pub audio_group: Option<String>,
    pub codecs: Option<String>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Rendition {
    pub kind: String,
    pub group: String,
    pub name: String,
    pub uri: Option<Url>,
    pub default: bool,
    pub language: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct Key {
    pub method: String,
    pub uri: Option<Url>,
    pub iv: Option<[u8; 16]>,
    pub keyformat: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct MapInfo {
    pub uri: Url,
    /// `(length, offset)`
    pub byterange: Option<(u64, u64)>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Segment {
    pub uri: Url,
    pub duration: f64,
    pub seq: u64,
    pub key: Option<Key>,
    /// `(length, offset)`
    pub byterange: Option<(u64, u64)>,
    pub map: Option<MapInfo>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Master {
    pub variants: Vec<Variant>,
    pub media: Vec<Rendition>,
    pub session_keys: Vec<Key>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Media {
    pub target_duration: f64,
    pub media_sequence: u64,
    pub segments: Vec<Segment>,
    pub ended: bool,
}

#[derive(Debug, Clone, PartialEq)]
pub enum Playlist {
    Master(Master),
    Media(Media),
}

/// Split an attribute list on commas that are not inside quotes.
fn attributes(s: &str) -> Vec<(String, String)> {
    let mut out = Vec::new();
    let mut cur = String::new();
    let mut q = false;
    let mut push = |cur: &mut String| {
        if let Some((k, v)) = cur.split_once('=') {
            out.push((k.trim().to_ascii_uppercase(), v.trim().trim_matches('"').to_string()));
        }
        cur.clear();
    };
    for c in s.chars() {
        match c {
            '"' => {
                q = !q;
                cur.push(c);
            }
            ',' if !q => push(&mut cur),
            _ => cur.push(c),
        }
    }
    push(&mut cur);
    out
}

fn attr<'a>(a: &'a [(String, String)], k: &str) -> Option<&'a str> {
    a.iter().find(|(n, _)| n == k).map(|(_, v)| v.as_str())
}

fn parse_iv(s: &str) -> Option<[u8; 16]> {
    let h = s.trim().trim_start_matches("0x").trim_start_matches("0X");
    let bytes = hex::decode(format!("{h:0>32}")).ok()?;
    bytes.try_into().ok()
}

fn parse_key(a: &[(String, String)], base: &Url) -> Key {
    Key {
        method: attr(a, "METHOD").unwrap_or("NONE").to_ascii_uppercase(),
        uri: attr(a, "URI").and_then(|u| base.join(u).ok()),
        iv: attr(a, "IV").and_then(parse_iv),
        keyformat: attr(a, "KEYFORMAT").map(str::to_string),
    }
}

/// `n[@o]` -> (length, explicit offset)
fn parse_byterange(s: &str) -> Option<(u64, Option<u64>)> {
    let s = s.trim().trim_matches('"');
    match s.split_once('@') {
        Some((n, o)) => Some((n.parse().ok()?, Some(o.parse().ok()?))),
        None => Some((s.parse().ok()?, None)),
    }
}

pub fn parse(text: &str, base: &Url) -> Result<Playlist, String> {
    let mut lines = text.lines().map(str::trim).filter(|l| !l.is_empty());
    match lines.next() {
        Some(l) if l.trim_start_matches('\u{feff}').starts_with("#EXTM3U") => {}
        _ => return Err("not an HLS playlist (missing #EXTM3U)".into()),
    }
    if text.contains("#EXT-X-STREAM-INF") {
        parse_master(text, base).map(Playlist::Master)
    } else {
        parse_media(text, base).map(Playlist::Media)
    }
}

fn parse_master(text: &str, base: &Url) -> Result<Master, String> {
    let mut m = Master { variants: Vec::new(), media: Vec::new(), session_keys: Vec::new() };
    let mut pending: Option<Vec<(String, String)>> = None;
    for line in text.lines().map(str::trim).filter(|l| !l.is_empty()) {
        if let Some(rest) = line.strip_prefix("#EXT-X-STREAM-INF:") {
            pending = Some(attributes(rest));
        } else if let Some(rest) = line.strip_prefix("#EXT-X-MEDIA:") {
            let a = attributes(rest);
            m.media.push(Rendition {
                kind: attr(&a, "TYPE").unwrap_or("").to_string(),
                group: attr(&a, "GROUP-ID").unwrap_or("").to_string(),
                name: attr(&a, "NAME").unwrap_or("").to_string(),
                uri: attr(&a, "URI").and_then(|u| base.join(u).ok()),
                default: attr(&a, "DEFAULT") == Some("YES"),
                language: attr(&a, "LANGUAGE").map(str::to_string),
            });
        } else if let Some(rest) = line.strip_prefix("#EXT-X-SESSION-KEY:") {
            m.session_keys.push(parse_key(&attributes(rest), base));
        } else if !line.starts_with('#')
            && let Some(a) = pending.take() {
                let uri = base.join(line).map_err(|e| format!("bad variant URI {line}: {e}"))?;
                let resolution = attr(&a, "RESOLUTION").and_then(|r| {
                    let (w, h) = r.split_once(['x', 'X'])?;
                    Some((w.parse().ok()?, h.parse().ok()?))
                });
                m.variants.push(Variant {
                    uri,
                    bandwidth: attr(&a, "BANDWIDTH").and_then(|b| b.parse().ok()).unwrap_or(0),
                    resolution,
                    audio_group: attr(&a, "AUDIO").map(str::to_string),
                    codecs: attr(&a, "CODECS").map(str::to_string),
                });
            }
    }
    if m.variants.is_empty() {
        return Err("master playlist has no variants".into());
    }
    Ok(m)
}

fn parse_media(text: &str, base: &Url) -> Result<Media, String> {
    let mut m = Media { target_duration: 6.0, media_sequence: 0, segments: Vec::new(), ended: false };
    let mut key: Option<Key> = None;
    let mut map: Option<MapInfo> = None;
    let mut duration = 0.0;
    let mut range: Option<(u64, Option<u64>)> = None;
    let mut next_offset: u64 = 0;
    let mut seq: Option<u64> = None;
    for line in text.lines().map(str::trim).filter(|l| !l.is_empty()) {
        if let Some(v) = line.strip_prefix("#EXT-X-TARGETDURATION:") {
            // "NaN" / "inf" parse as f64 but would panic as a `Duration` (live polling).
            m.target_duration = v.trim().parse().ok().filter(|d: &f64| d.is_finite() && *d >= 0.0).unwrap_or(6.0);
        } else if let Some(v) = line.strip_prefix("#EXT-X-MEDIA-SEQUENCE:") {
            m.media_sequence = v.trim().parse().unwrap_or(0);
        } else if let Some(v) = line.strip_prefix("#EXT-X-KEY:") {
            let k = parse_key(&attributes(v), base);
            key = if k.method == "NONE" { None } else { Some(k) };
        } else if let Some(v) = line.strip_prefix("#EXT-X-MAP:") {
            let a = attributes(v);
            let uri = attr(&a, "URI").ok_or("EXT-X-MAP without URI")?;
            map = Some(MapInfo {
                uri: base.join(uri).map_err(|e| e.to_string())?,
                byterange: attr(&a, "BYTERANGE").and_then(parse_byterange).map(|(n, o)| (n, o.unwrap_or(0))),
            });
        } else if let Some(v) = line.strip_prefix("#EXTINF:") {
            duration = v.split(',').next().and_then(|d| d.trim().parse().ok()).unwrap_or(0.0);
        } else if let Some(v) = line.strip_prefix("#EXT-X-BYTERANGE:") {
            range = parse_byterange(v);
        } else if line == "#EXT-X-ENDLIST" {
            m.ended = true;
        } else if !line.starts_with('#') {
            let uri = base.join(line).map_err(|e| format!("bad segment URI {line}: {e}"))?;
            let s = *seq.get_or_insert(m.media_sequence);
            let byterange = range.take().map(|(n, o)| {
                let off = o.unwrap_or(next_offset);
                // A wrapping range is refused when it is fetched.
                next_offset = off.saturating_add(n);
                (n, off)
            });
            m.segments.push(Segment { uri, duration, seq: s, key: key.clone(), byterange, map: map.clone() });
            seq = Some(s.checked_add(1).ok_or("media sequence number out of range")?);
            duration = 0.0;
        }
    }
    Ok(m)
}

/// Describe why a set of keys is DRM (anything other than clear-key AES-128).
pub fn drm_reason<'a>(keys: impl IntoIterator<Item = &'a Key>) -> Option<String> {
    for k in keys {
        let fmt = k.keyformat.as_deref().unwrap_or("identity");
        if k.method.starts_with("SAMPLE-AES") || !fmt.eq_ignore_ascii_case("identity") {
            let sys = if fmt.contains("fairplay") {
                "FairPlay"
            } else if fmt.contains("edef8ba9") || fmt.to_ascii_lowercase().contains("widevine") {
                "Widevine"
            } else if fmt.contains("9a04f079") || fmt.to_ascii_lowercase().contains("playready") {
                "PlayReady"
            } else {
                "SAMPLE-AES"
            };
            return Some(sys.to_string());
        }
    }
    None
}

/// Pick the best variant, optionally capped at `max_height`.
pub fn best_variant(m: &Master, max_height: Option<u32>) -> &Variant {
    let ok = |v: &&Variant| match (max_height, v.resolution) {
        (Some(maxh), Some((_, h))) => h <= maxh,
        _ => true,
    };
    m.variants
        .iter()
        .filter(ok)
        .max_by_key(|v| (v.resolution.map(|(w, h)| w as u64 * h as u64).unwrap_or(0), v.bandwidth))
        .unwrap_or_else(|| m.variants.iter().min_by_key(|v| v.bandwidth).unwrap())
}

/// Audio rendition with its own URI for the variant's AUDIO group, if any.
pub fn audio_for<'a>(m: &'a Master, v: &Variant) -> Option<&'a Rendition> {
    let g = v.audio_group.as_deref()?;
    let mut c: Vec<&Rendition> = m.media.iter().filter(|r| r.kind == "AUDIO" && r.group == g && r.uri.is_some()).collect();
    c.sort_by_key(|r| !r.default);
    c.into_iter().next()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn base() -> Url {
        Url::parse("https://cdn.test/v/master.m3u8").unwrap()
    }

    #[test]
    fn master() {
        let t = r#"#EXTM3U
#EXT-X-MEDIA:TYPE=AUDIO,GROUP-ID="aud",NAME="English",DEFAULT=YES,LANGUAGE="en",URI="audio/en.m3u8"
#EXT-X-STREAM-INF:BANDWIDTH=800000,RESOLUTION=640x360,CODECS="avc1.4d401e,mp4a.40.2",AUDIO="aud"
low/index.m3u8
#EXT-X-STREAM-INF:BANDWIDTH=5000000,RESOLUTION=1920x1080,AUDIO="aud"
hi/index.m3u8
"#;
        let Playlist::Master(m) = parse(t, &base()).unwrap() else { panic!() };
        assert_eq!(m.variants.len(), 2);
        let v = best_variant(&m, None);
        assert_eq!(v.uri.as_str(), "https://cdn.test/v/hi/index.m3u8");
        assert_eq!(best_variant(&m, Some(720)).resolution, Some((640, 360)));
        let a = audio_for(&m, v).unwrap();
        assert_eq!(a.uri.as_ref().unwrap().as_str(), "https://cdn.test/v/audio/en.m3u8");
    }

    #[test]
    fn media_with_keys_ranges_and_map() {
        let t = r#"#EXTM3U
#EXT-X-TARGETDURATION:4
#EXT-X-MEDIA-SEQUENCE:7
#EXT-X-MAP:URI="init.mp4",BYTERANGE="720@0"
#EXT-X-KEY:METHOD=AES-128,URI="key.bin",IV=0x000102030405060708090a0b0c0d0e0f
#EXTINF:4.0,
#EXT-X-BYTERANGE:1000@720
main.mp4
#EXTINF:4.0,
#EXT-X-BYTERANGE:500
main.mp4
#EXT-X-KEY:METHOD=NONE
#EXTINF:3.5,
https://other.test/s3.m4s
#EXT-X-ENDLIST
"#;
        let Playlist::Media(m) = parse(t, &base()).unwrap() else { panic!() };
        assert!(m.ended);
        assert_eq!(m.target_duration, 4.0);
        assert_eq!(m.segments.len(), 3);
        assert_eq!(m.segments[0].seq, 7);
        assert_eq!(m.segments[0].byterange, Some((1000, 720)));
        assert_eq!(m.segments[1].byterange, Some((500, 1720)));
        let k = m.segments[0].key.as_ref().unwrap();
        assert_eq!(k.iv.unwrap()[15], 0x0f);
        assert!(m.segments[2].key.is_none());
        assert_eq!(m.segments[0].map.as_ref().unwrap().byterange, Some((720, 0)));
        assert_eq!(m.segments[2].uri.as_str(), "https://other.test/s3.m4s");
        assert!(drm_reason(m.segments.iter().filter_map(|s| s.key.as_ref())).is_none());
    }

    /// Hostile playlists: never a panic (or an overflow) while parsing or picking.
    #[test]
    fn never_panics_on_hostile_playlists() {
        use crate::testutil::{Rng, mutate_text, no_panic};
        let samples = [
            "#EXTM3U\n#EXT-X-SESSION-KEY:METHOD=AES-128,URI=\"k\",IV=0x01\n#EXT-X-MEDIA:TYPE=AUDIO,GROUP-ID=\"aud\",NAME=\"English\",DEFAULT=YES,URI=\"a/en.m3u8\"\n\
             #EXT-X-STREAM-INF:BANDWIDTH=800000,RESOLUTION=640x360,CODECS=\"avc1.4d401e,mp4a.40.2\",AUDIO=\"aud\"\nlow/index.m3u8\n\
             #EXT-X-STREAM-INF:BANDWIDTH=5000000,RESOLUTION=1920x1080,AUDIO=\"aud\"\nhi/index.m3u8\n",
            "#EXTM3U\n#EXT-X-TARGETDURATION:4\n#EXT-X-MEDIA-SEQUENCE:7\n#EXT-X-MAP:URI=\"init.mp4\",BYTERANGE=\"720@0\"\n\
             #EXT-X-KEY:METHOD=AES-128,URI=\"key.bin\",IV=0x000102030405060708090a0b0c0d0e0f\n#EXTINF:4.0,\n#EXT-X-BYTERANGE:1000@720\nmain.mp4\n\
             #EXTINF:4.0,\n#EXT-X-BYTERANGE:500\nmain.mp4\n#EXT-X-DISCONTINUITY\n#EXT-X-MAP:URI=\"ad.mp4\"\n#EXT-X-KEY:METHOD=NONE\n#EXTINF:3.5,\nhttps://other.test/s3.m4s\n#EXT-X-ENDLIST\n",
            "#EXTM3U\n#EXT-X-KEY:METHOD=SAMPLE-AES,URI=\"skd://x\",KEYFORMAT=\"com.apple.streamingkeydelivery\"\n#EXTINF:4,\na.ts\n",
        ];
        let base = base();
        let mut rng = Rng::new(0x5eed_0001);
        let mut parsed_ok = 0;
        for i in 0..4000 {
            let text = mutate_text(&mut rng, samples[i % samples.len()]);
            no_panic("HLS playlist", &text, |t| match parse(t, &base) {
                Ok(Playlist::Master(m)) => {
                    parsed_ok += 1;
                    let _ = crate::quality::from_hls_master(&m, Some(1e300));
                    let v = best_variant(&m, Some(720));
                    let _ = audio_for(&m, v);
                    let _ = drm_reason(&m.session_keys);
                }
                Ok(Playlist::Media(m)) => {
                    parsed_ok += 1;
                    let _ = drm_reason(m.segments.iter().filter_map(|s| s.key.as_ref()));
                    // The live poll interval (hls::run).
                    let _ = std::time::Duration::from_secs_f64(m.target_duration.clamp(1.0, 10.0));
                }
                Err(_) => {}
            });
        }
        assert!(parsed_ok > 2000, "most mutants should still parse ({parsed_ok})");
    }

    #[test]
    fn drm_detected() {
        let t = r#"#EXTM3U
#EXT-X-KEY:METHOD=SAMPLE-AES,URI="skd://x",KEYFORMAT="com.apple.streamingkeydelivery"
#EXTINF:4,
a.ts
"#;
        let Playlist::Media(m) = parse(t, &base()).unwrap() else { panic!() };
        assert!(drm_reason(m.segments.iter().filter_map(|s| s.key.as_ref())).is_some());
        assert!(parse("<html>", &base()).is_err());
    }
}
