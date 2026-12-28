//! Native MPEG-DASH downloader (static / on-demand MPDs).
//!
//! Reads the MPD (`Period` / `AdaptationSet` / `Representation`, `BaseURL` at every
//! level), resolves each track's segments from `SegmentTemplate` (`$Number$`, `$Time$`,
//! `SegmentTimeline`, format widths), `SegmentList`, or `SegmentBase` with a `sidx`
//! index, picks the best video within the quality limit plus the best audio, and
//! downloads the segments in parallel with the same machinery as HLS (limiters,
//! progress, resumable `.sdmparts` folder). The tracks are then joined into one file:
//! ffmpeg (`-c copy`) when installed, else the built-in fragmented-MP4 joiner
//! ([`crate::mux::fmp4`]); WebM tracks without ffmpeg are kept as two files.
//!
//! Protected streams (`ContentProtection` with a DRM system, or encrypted init
//! segments) are refused: SDM never circumvents DRM. Live (`type="dynamic"`) and
//! multi-period MPDs are refused with an explanation.

use crate::MediaOutcome;
use crate::hls::{self, Ctx, PARTS_SUFFIX};
use crate::mux::fmp4;
use crate::playlist::{MapInfo, Media, Segment};
use sdm_engine::{Error, Phase, Progress, Result, filename, reqwest};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::Ordering;
use tokio::sync::watch;
use tokio_util::sync::CancellationToken;
use url::Url;

/// Same knobs as HLS: segment concurrency, speed limiters, ffmpeg.
pub type DashOptions = hls::HlsOptions;

#[derive(Debug, Clone)]
pub struct DashRequest {
    pub url: String,
    pub headers: Vec<(String, String)>,
    pub dest_dir: PathBuf,
    pub file_name: Option<String>,
    /// Resume into this output path (its `.sdmparts` folder holds finished segments).
    pub existing_path: Option<PathBuf>,
    pub max_height: Option<u32>,
    /// Sound only (the "Audio only" quality).
    pub audio_only: bool,
    /// Preferred audio language (e.g. "en", matches "en-US"); None = the stream's default.
    pub audio_lang: Option<String>,
}

/// Segment-count limit per track (a malformed `SegmentTimeline` repeat could ask for billions).
const MAX_SEGMENTS: usize = 500_000;

// ------------------------------------------------------------------ model

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ContentKind {
    Video,
    Audio,
    Text,
    Other,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Container {
    Mp4,
    WebM,
    Ts,
    Other,
}

impl Container {
    fn from_mime(mime: Option<&str>) -> Self {
        match mime.unwrap_or("").to_ascii_lowercase() {
            m if m.ends_with("/mp4") || m.ends_with("/iso.segment") => Container::Mp4,
            m if m.ends_with("/webm") => Container::WebM,
            m if m.ends_with("/mp2t") => Container::Ts,
            _ => Container::Other,
        }
    }
}

/// One media segment: URL, optional inclusive byte range `(first, last)`, start and
/// length in seconds.
#[derive(Debug, Clone, PartialEq)]
pub struct SegRef {
    pub url: Url,
    pub range: Option<(u64, u64)>,
    pub start: f64,
    pub duration: f64,
}

#[derive(Debug, Clone, PartialEq)]
pub enum Addressing {
    /// The segments are listed (`SegmentTemplate`, `SegmentList`).
    Segments { init: Option<SegRef>, media: Vec<SegRef> },
    /// `SegmentBase`: one file whose `sidx` (at `index`, inclusive) lists the subsegments.
    Indexed { url: Url, init: Option<(u64, u64)>, index: (u64, u64) },
    /// One plain file.
    Single { url: Url },
}

#[derive(Debug, Clone, PartialEq)]
pub struct Representation {
    pub id: String,
    pub bandwidth: u64,
    pub width: Option<u32>,
    pub height: Option<u32>,
    pub codecs: Option<String>,
    pub mime: Option<String>,
    /// `ContentProtection@schemeIdUri` values (set + representation), lowercase.
    pub protection: Vec<String>,
    pub addressing: Addressing,
}

impl Representation {
    pub fn container(&self) -> Container {
        Container::from_mime(self.mime.as_deref())
    }

    /// A video representation that already carries sound.
    fn has_audio(&self) -> bool {
        self.codecs.as_deref().is_some_and(|c| c.split(',').any(|c| audio_codec(c.trim())))
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct AdaptationSet {
    pub kind: ContentKind,
    pub lang: Option<String>,
    /// `Role` "main" (or no role at all).
    pub main: bool,
    /// Trick-play (fast-forward thumbnails) set: never downloaded.
    pub trick: bool,
    pub reps: Vec<Representation>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Period {
    pub start: f64,
    pub duration: Option<f64>,
    pub sets: Vec<AdaptationSet>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Mpd {
    pub dynamic: bool,
    pub duration: Option<f64>,
    pub periods: Vec<Period>,
}

// ------------------------------------------------------------------ parsing helpers

/// ISO 8601 duration (`PT1H2M3.5S`, `P1DT2H`) in seconds.
pub fn parse_duration(s: &str) -> Option<f64> {
    let s = s.trim();
    let rest = s.strip_prefix('P').or_else(|| s.strip_prefix("-P"))?;
    let (date, time) = rest.split_once('T').unwrap_or((rest, ""));
    let mut total = 0.0;
    let mut eat = |part: &str, units: &[(char, f64)]| -> Option<()> {
        let mut num = String::new();
        for c in part.chars() {
            if c.is_ascii_digit() || c == '.' {
                num.push(c);
            } else {
                let mul = units.iter().find(|(u, _)| *u == c)?.1;
                total += num.parse::<f64>().ok()? * mul;
                num.clear();
            }
        }
        num.is_empty().then_some(())
    };
    eat(date, &[('Y', 365.0 * 86400.0), ('M', 30.0 * 86400.0), ('W', 7.0 * 86400.0), ('D', 86400.0)])?;
    eat(time, &[('H', 3600.0), ('M', 60.0), ('S', 1.0)])?;
    Some(total)
}

/// Fill a `SegmentTemplate` URL: `$RepresentationID$`, `$Number$`, `$Bandwidth$`,
/// `$Time$` (with optional `%0Nd` widths) and `$$`.
pub fn fill_template(t: &str, id: &str, number: u64, bandwidth: u64, time: u64) -> String {
    let mut out = String::with_capacity(t.len() + 16);
    render(&compile_template(t, id, bandwidth), number, time, &mut out);
    out
}

/// A template with everything fixed per representation filled in, split around the
/// per-segment `$Number$` / `$Time$` (with their widths).
#[derive(Debug, Clone, PartialEq)]
enum Piece {
    Text(String),
    Number(usize),
    Time(usize),
}

fn push_text(pieces: &mut Vec<Piece>, s: &str) {
    match pieces.last_mut() {
        Some(Piece::Text(t)) => t.push_str(s),
        _ => pieces.push(Piece::Text(s.to_string())),
    }
}

fn compile_template(t: &str, id: &str, bandwidth: u64) -> Vec<Piece> {
    let mut out = Vec::new();
    let mut rest = t;
    while let Some(i) = rest.find('$') {
        push_text(&mut out, &rest[..i]);
        let after = &rest[i + 1..];
        let Some(j) = after.find('$') else {
            push_text(&mut out, &rest[i..]);
            return out;
        };
        let tok = &after[..j];
        rest = &after[j + 1..];
        let (name, fmt) = match tok.split_once('%') {
            Some((n, f)) => (n, Some(f)),
            None => (tok, None),
        };
        // Untrusted: a huge width would make `format!` panic (or allocate without end).
        let width = fmt.and_then(|f| f.strip_suffix('d')).and_then(|w| w.parse::<usize>().ok()).unwrap_or(0).min(32);
        match name {
            "" => push_text(&mut out, "$"),
            "RepresentationID" => push_text(&mut out, id),
            "Number" => out.push(Piece::Number(width)),
            "Time" => out.push(Piece::Time(width)),
            "Bandwidth" => push_text(&mut out, &format!("{bandwidth:0width$}")),
            // Unknown identifier: keep it as written.
            _ => push_text(&mut out, &format!("${tok}$")),
        }
    }
    push_text(&mut out, rest);
    out
}

fn render(pieces: &[Piece], number: u64, time: u64, out: &mut String) {
    use std::fmt::Write;
    for p in pieces {
        let _ = match *p {
            Piece::Text(ref t) => {
                out.push_str(t);
                Ok(())
            }
            Piece::Number(w) => write!(out, "{number:0w$}"),
            Piece::Time(w) => write!(out, "{time:0w$}"),
        };
    }
}

/// Segment URLs from a `SegmentTemplate`, without resolving every one against the base
/// (a long `SegmentTimeline` has hundreds of thousands): the template is joined once
/// with a marker for each `$Number$` / `$Time$`, and each segment's URL is that result
/// with the digits put in. Only digits change between segments, and digits mean the
/// same anywhere in a path, query or fragment; anything else (a marker that landed in
/// the host, or was dropped by a `..`) falls back to a join per segment.
struct TemplateUrls<'a> {
    base: &'a Url,
    pieces: Vec<Piece>,
    /// The joined template split at the markers (one more part than markers).
    parts: Option<Vec<String>>,
    buf: String,
}

const MARK: &str = "zqZ";

impl<'a> TemplateUrls<'a> {
    fn new(t: &str, r: &RepCtx<'a>) -> Self {
        let pieces = compile_template(t, r.id, r.bandwidth);
        let parts = Self::split(r.base, &pieces);
        TemplateUrls { base: r.base, pieces, parts, buf: String::new() }
    }

    fn split(base: &Url, pieces: &[Piece]) -> Option<Vec<String>> {
        if pieces.iter().any(|p| matches!(p, Piece::Text(t) if t.contains(MARK))) {
            return None;
        }
        let mut marked = String::new();
        let mut n = 0;
        for p in pieces {
            match p {
                Piece::Text(t) => marked.push_str(t),
                _ => {
                    marked.push_str(&format!("{MARK}{n}{MARK}"));
                    n += 1;
                }
            }
        }
        let u = base.join(&marked).ok()?;
        if !matches!(u.scheme(), "http" | "https") {
            return None;
        }
        let s = u.as_str();
        // Markers count only after the host (path, query, fragment).
        let mut search = u[..url::Position::BeforePath].len();
        let mut at = 0;
        let mut parts = Vec::with_capacity(n + 1);
        for k in 0..n {
            let m = format!("{MARK}{k}{MARK}");
            let i = search + s.get(search..)?.find(&m)?;
            parts.push(s[at..i].to_string());
            at = i + m.len();
            search = at;
        }
        if s[at..].contains(MARK) {
            return None;
        }
        parts.push(s[at..].to_string());
        Some(parts)
    }

    fn url(&mut self, number: u64, time: u64) -> std::result::Result<Url, String> {
        use std::fmt::Write;
        self.buf.clear();
        let Some(parts) = &self.parts else {
            render(&self.pieces, number, time, &mut self.buf);
            return self.base.join(&self.buf).map_err(|e| format!("bad segment URL {}: {e}", self.buf));
        };
        let mut tokens = self.pieces.iter().filter(|p| !matches!(p, Piece::Text(_)));
        for (k, part) in parts.iter().enumerate() {
            if k > 0 {
                let _ = match tokens.next() {
                    Some(Piece::Number(w)) => write!(self.buf, "{number:0w$}"),
                    Some(Piece::Time(w)) => write!(self.buf, "{time:0w$}"),
                    _ => Ok(()),
                };
            }
            self.buf.push_str(part);
        }
        Url::parse(&self.buf).map_err(|e| format!("bad segment URL {}: {e}", self.buf))
    }
}

fn kids<'a, 'i>(n: roxmltree::Node<'a, 'i>, name: &'static str) -> impl Iterator<Item = roxmltree::Node<'a, 'i>> {
    n.children().filter(move |c| c.is_element() && c.tag_name().name() == name)
}

fn kid<'a, 'i>(n: roxmltree::Node<'a, 'i>, name: &'static str) -> Option<roxmltree::Node<'a, 'i>> {
    kids(n, name).next()
}

fn attr<T: std::str::FromStr>(n: roxmltree::Node, name: &str) -> Option<T> {
    n.attribute(name).and_then(|v| v.trim().parse().ok())
}

/// `"100-199"` → `(100, 199)`.
fn parse_range(s: &str) -> Option<(u64, u64)> {
    let (a, b) = s.trim().split_once('-')?;
    let (a, b) = (a.trim().parse().ok()?, b.trim().parse().ok()?);
    (b >= a).then_some((a, b))
}

/// Resolve the first `BaseURL` child of `n` against `base`.
fn base_of(n: roxmltree::Node, base: &Url) -> Url {
    kid(n, "BaseURL").and_then(|b| b.text()).map(str::trim).filter(|t| !t.is_empty()).and_then(|t| base.join(t).ok()).unwrap_or_else(|| base.clone())
}

fn audio_codec(c: &str) -> bool {
    let c = c.to_ascii_lowercase();
    ["mp4a", "opus", "ac-3", "ec-3", "ac-4", "vorbis", "flac", "dtsc", "mha1", "alac"].iter().any(|p| c.starts_with(p))
}

fn video_codec(c: &str) -> bool {
    let c = c.to_ascii_lowercase();
    ["avc", "hev", "hvc", "vp8", "vp9", "vp09", "av01", "dvh", "dva"].iter().any(|p| c.starts_with(p))
}

/// Segment information inherited down Period → AdaptationSet → Representation.
#[derive(Default, Clone)]
struct SegInfo<'a, 'i> {
    present: bool,
    media: Option<String>,
    init: Option<String>,
    init_range: Option<(u64, u64)>,
    index_range: Option<(u64, u64)>,
    start_number: Option<u64>,
    end_number: Option<u64>,
    timescale: Option<u64>,
    duration: Option<u64>,
    pto: Option<u64>,
    timeline: Option<roxmltree::Node<'a, 'i>>,
    urls: Option<roxmltree::Node<'a, 'i>>,
}

impl<'a, 'i> SegInfo<'a, 'i> {
    fn merge(&self, n: Option<roxmltree::Node<'a, 'i>>) -> Self {
        let Some(n) = n else { return self.clone() };
        let mut s = self.clone();
        s.present = true;
        let ini = kid(n, "Initialization");
        s.media = n.attribute("media").map(str::to_string).or(s.media);
        s.init = n.attribute("initialization").or_else(|| ini.and_then(|i| i.attribute("sourceURL"))).map(str::to_string).or(s.init);
        s.init_range = ini.and_then(|i| i.attribute("range")).and_then(parse_range).or(s.init_range);
        s.index_range = n.attribute("indexRange").and_then(parse_range).or(s.index_range);
        s.start_number = attr(n, "startNumber").or(s.start_number);
        s.end_number = attr(n, "endNumber").or(s.end_number);
        s.timescale = attr(n, "timescale").or(s.timescale);
        s.duration = attr(n, "duration").or(s.duration);
        s.pto = attr(n, "presentationTimeOffset").or(s.pto);
        s.timeline = kid(n, "SegmentTimeline").or(s.timeline);
        if kids(n, "SegmentURL").next().is_some() {
            s.urls = Some(n);
        }
        s
    }
}

struct RepCtx<'s> {
    id: &'s str,
    bandwidth: u64,
    base: &'s Url,
    /// Period length in seconds (needed for `$Number$` templates without a timeline).
    period: Option<f64>,
}

fn template_segments(t: &SegInfo, r: &RepCtx) -> std::result::Result<Addressing, String> {
    let media = t.media.as_deref().ok_or("SegmentTemplate without media")?;
    let ts = t.timescale.unwrap_or(1).max(1);
    let start_number = t.start_number.unwrap_or(1);
    let pto = t.pto.unwrap_or(0);
    let join = |u: String| r.base.join(&u).map_err(|e| format!("bad segment URL {u}: {e}"));
    let init = match &t.init {
        Some(i) => Some(SegRef { url: join(fill_template(i, r.id, start_number, r.bandwidth, 0))?, range: t.init_range, start: 0.0, duration: 0.0 }),
        None => None,
    };
    let mut urls = TemplateUrls::new(media, r);
    let mut segs = Vec::new();
    let mut push = |number: u64, time: u64, dur: u64| -> std::result::Result<(), String> {
        segs.push(SegRef { url: urls.url(number, time)?, range: None, start: time.saturating_sub(pto) as f64 / ts as f64, duration: dur as f64 / ts as f64 });
        Ok(())
    };
    // Untrusted numbers: counts are checked against the limit before any work, and
    // times / numbers that would wrap around are an error.
    let too_many = || "too many segments".to_string();
    let overflow = || "segment times or numbers out of range".to_string();
    if let Some(tl) = t.timeline {
        let period_end = r.period.map(|p| pto as f64 + p * ts as f64);
        let s: Vec<_> = kids(tl, "S").collect();
        let mut time = 0u64;
        let mut number = start_number;
        let mut total = 0u64;
        for (k, e) in s.iter().enumerate() {
            let d: u64 = attr(*e, "d").filter(|d| *d > 0).ok_or("SegmentTimeline entry without duration")?;
            if let Some(t0) = attr::<u64>(*e, "t") {
                time = t0;
            }
            let r_: i64 = attr(*e, "r").unwrap_or(0);
            let count = if r_ >= 0 {
                r_ as u64 + 1
            } else {
                // Repeat until the next entry's start or the end of the period.
                let until = s.get(k + 1).and_then(|n| attr::<u64>(*n, "t")).map(|t| t as f64).or(period_end).ok_or("open-ended SegmentTimeline repeat without a period length")?;
                ((until - time as f64) / d as f64).ceil().max(0.0) as u64
            };
            total = total.saturating_add(count);
            if total > MAX_SEGMENTS as u64 {
                return Err(too_many());
            }
            for _ in 0..count {
                push(number, time, d)?;
                time = time.checked_add(d).ok_or_else(overflow)?;
                number = number.checked_add(1).ok_or_else(overflow)?;
            }
        }
    } else {
        let d = t.duration.filter(|d| *d > 0).ok_or("SegmentTemplate without duration or timeline")?;
        let count = match (t.end_number, r.period) {
            (Some(end), _) if end >= start_number => (end - start_number).saturating_add(1),
            (_, Some(p)) => (p * ts as f64 / d as f64 - 1e-9).ceil().max(1.0) as u64,
            _ => return Err("cannot tell how many segments there are (no period length)".into()),
        };
        if count > MAX_SEGMENTS as u64 {
            return Err(too_many());
        }
        for k in 0..count {
            let number = start_number.checked_add(k).ok_or_else(overflow)?;
            let time = k.checked_mul(d).and_then(|t| t.checked_add(pto)).ok_or_else(overflow)?;
            push(number, time, d)?;
        }
    }
    Ok(Addressing::Segments { init, media: segs })
}

fn list_segments(l: &SegInfo, r: &RepCtx) -> std::result::Result<Addressing, String> {
    let ts = l.timescale.unwrap_or(1).max(1);
    let d = l.duration.unwrap_or(0);
    let init = match (&l.init, l.init_range) {
        (Some(u), range) => Some(SegRef { url: r.base.join(u).map_err(|e| e.to_string())?, range, start: 0.0, duration: 0.0 }),
        (None, Some(range)) => Some(SegRef { url: r.base.clone(), range: Some(range), start: 0.0, duration: 0.0 }),
        (None, None) => None,
    };
    let mut media = Vec::new();
    if let Some(n) = l.urls {
        for (k, s) in kids(n, "SegmentURL").enumerate() {
            let url = match s.attribute("media") {
                Some(m) => r.base.join(m).map_err(|e| e.to_string())?,
                None => r.base.clone(),
            };
            let range = s.attribute("mediaRange").and_then(parse_range);
            media.push(SegRef { url, range, start: k as f64 * d as f64 / ts as f64, duration: d as f64 / ts as f64 });
        }
    }
    if media.is_empty() {
        return Err("SegmentList without segments".into());
    }
    Ok(Addressing::Segments { init, media })
}

fn kind_of(set: roxmltree::Node, reps: &[roxmltree::Node]) -> ContentKind {
    let from_type = |t: &str| match t.split('/').next().unwrap_or("") {
        "video" => Some(ContentKind::Video),
        "audio" => Some(ContentKind::Audio),
        "text" => Some(ContentKind::Text),
        "image" => Some(ContentKind::Other),
        _ if t.contains("ttml") || t.contains("vtt") => Some(ContentKind::Text),
        _ => None,
    };
    set.attribute("contentType")
        .and_then(from_type)
        .or_else(|| set.attribute("mimeType").and_then(from_type))
        .or_else(|| kids(set, "ContentComponent").find_map(|c| c.attribute("contentType")).and_then(from_type))
        .or_else(|| reps.iter().find_map(|r| r.attribute("mimeType")).and_then(from_type))
        .or_else(|| {
            let codecs = set.attribute("codecs").or_else(|| reps.iter().find_map(|r| r.attribute("codecs")))?;
            let c = codecs.split(',').next()?.trim();
            if video_codec(c) {
                Some(ContentKind::Video)
            } else if audio_codec(c) {
                Some(ContentKind::Audio)
            } else if c.starts_with("stpp") || c.starts_with("wvtt") {
                Some(ContentKind::Text)
            } else {
                None
            }
        })
        .unwrap_or(ContentKind::Other)
}

fn protection_of<'a, 'i>(n: roxmltree::Node<'a, 'i>) -> impl Iterator<Item = String> + use<'a, 'i> {
    kids(n, "ContentProtection").filter_map(|c| c.attribute("schemeIdUri")).map(|s| s.trim().to_ascii_lowercase())
}

/// Parse an MPD; `base` is the URL it was fetched from (after redirects).
pub fn parse(text: &str, base: &Url) -> std::result::Result<Mpd, String> {
    let doc = roxmltree::Document::parse(text).map_err(|e| format!("not a valid MPD: {e}"))?;
    let root = doc.root_element();
    if root.tag_name().name() != "MPD" {
        return Err("not an MPD document".into());
    }
    let dynamic = root.attribute("type") == Some("dynamic");
    let duration = root.attribute("mediaPresentationDuration").and_then(parse_duration);
    let mpd_base = base_of(root, base);
    let period_nodes: Vec<_> = kids(root, "Period").collect();
    let mut periods = Vec::new();
    let mut prev_end = 0.0;
    for (k, pn) in period_nodes.iter().enumerate() {
        let start = pn.attribute("start").and_then(parse_duration).unwrap_or(prev_end);
        let next_start = period_nodes.get(k + 1).and_then(|n| n.attribute("start")).and_then(parse_duration);
        let pdur = pn
            .attribute("duration")
            .and_then(parse_duration)
            .or_else(|| next_start.map(|n| n - start))
            .or_else(|| if k + 1 == period_nodes.len() { duration.map(|d| d - start) } else { None })
            .filter(|d| *d > 0.0);
        prev_end = start + pdur.unwrap_or(0.0);
        let p_base = base_of(*pn, &mpd_base);
        let p_info = (
            SegInfo::default().merge(kid(*pn, "SegmentTemplate")),
            SegInfo::default().merge(kid(*pn, "SegmentList")),
            SegInfo::default().merge(kid(*pn, "SegmentBase")),
        );
        let mut sets = Vec::new();
        for an in kids(*pn, "AdaptationSet") {
            let rep_nodes: Vec<_> = kids(an, "Representation").collect();
            let kind = kind_of(an, &rep_nodes);
            let roles: Vec<String> = kids(an, "Role").filter_map(|r| r.attribute("value")).map(str::to_ascii_lowercase).collect();
            let trick = kids(an, "EssentialProperty").chain(kids(an, "SupplementalProperty")).any(|e| e.attribute("schemeIdUri").is_some_and(|s| s.contains("trickmode")));
            let a_base = base_of(an, &p_base);
            let a_info = (p_info.0.merge(kid(an, "SegmentTemplate")), p_info.1.merge(kid(an, "SegmentList")), p_info.2.merge(kid(an, "SegmentBase")));
            let a_prot: Vec<String> = protection_of(an).collect();
            let mut reps = Vec::new();
            for rn in rep_nodes {
                let id = rn.attribute("id").unwrap_or("").to_string();
                let bandwidth = attr(rn, "bandwidth").unwrap_or(0);
                let r_base = base_of(rn, &a_base);
                let (t, l, b) = (a_info.0.merge(kid(rn, "SegmentTemplate")), a_info.1.merge(kid(rn, "SegmentList")), a_info.2.merge(kid(rn, "SegmentBase")));
                let rc = RepCtx { id: &id, bandwidth, base: &r_base, period: pdur };
                let addressing = if t.present {
                    template_segments(&t, &rc)
                } else if l.present {
                    list_segments(&l, &rc)
                } else if let (true, Some(index)) = (b.present, b.index_range) {
                    Ok(Addressing::Indexed { url: r_base.clone(), init: b.init_range, index })
                } else {
                    Ok(Addressing::Single { url: r_base.clone() })
                };
                let addressing = addressing.map_err(|e| format!("representation {id}: {e}"))?;
                reps.push(Representation {
                    id,
                    bandwidth,
                    width: attr(rn, "width").or_else(|| attr(an, "width")),
                    height: attr(rn, "height").or_else(|| attr(an, "height")),
                    codecs: rn.attribute("codecs").or_else(|| an.attribute("codecs")).map(str::to_string),
                    mime: rn.attribute("mimeType").or_else(|| an.attribute("mimeType")).map(str::to_string),
                    protection: a_prot.iter().cloned().chain(protection_of(rn)).collect(),
                    addressing,
                });
            }
            sets.push(AdaptationSet {
                kind,
                lang: an.attribute("lang").map(str::to_string),
                main: roles.is_empty() || roles.iter().any(|r| r == "main"),
                trick,
                reps,
            });
        }
        periods.push(Period { start, duration: pdur, sets });
    }
    Ok(Mpd { dynamic, duration, periods })
}

// ------------------------------------------------------------------ protection

enum Protection {
    Clear,
    ClearKey,
    Drm(String),
}

fn classify(schemes: &[String]) -> Protection {
    if schemes.is_empty() {
        return Protection::Clear;
    }
    let mut drm: Vec<&str> = Vec::new();
    let mut clearkey = false;
    for s in schemes {
        let uuid = s.strip_prefix("urn:uuid:").unwrap_or("");
        let name = match uuid {
            "edef8ba9-79d6-4ace-a3c8-27dcd51d21ed" => "Widevine",
            "9a04f079-9840-4286-ab92-e65be0885f95" | "79f0049a-4098-8642-ab92-e65be0885f95" => "PlayReady",
            "94ce86fb-07ff-4f43-adb8-93d2fa968ca2" => "FairPlay",
            "5e629af5-38da-4063-8977-97ffbd9902d4" => "Marlin",
            "f239e769-efa3-4850-9c16-a903c6932efb" => "Adobe Primetime",
            "e2719d58-a985-b3c9-781a-b030af78d30e" | "1077efec-c0b2-4d02-ace3-3c1e52e2fb4b" => {
                clearkey = true;
                continue;
            }
            "" if s.starts_with("urn:mpeg:dash:mp4protection") => continue,
            _ => "unknown DRM system",
        };
        if !drm.contains(&name) {
            drm.push(name);
        }
    }
    if !drm.is_empty() {
        Protection::Drm(drm.join(", "))
    } else if clearkey {
        Protection::ClearKey
    } else {
        // Encrypted (mp4protection) without a named system.
        Protection::Drm("Common Encryption".into())
    }
}

fn protection_error(p: Protection) -> Error {
    match p {
        Protection::ClearKey => Error::Tool(
            "this DASH stream is encrypted with ClearKey, which Super Download Manager cannot decrypt yet; try downloading the page as a video page instead".into(),
        ),
        Protection::Drm(s) => Error::Drm(s),
        Protection::Clear => Error::Tool("no playable streams in this DASH manifest".into()),
    }
}

// ------------------------------------------------------------------ selection

#[derive(Debug, Clone, Copy)]
pub struct Pick<'a> {
    pub video: Option<&'a Representation>,
    pub audio: Option<&'a Representation>,
}

/// The tracks to download: the best video whose height is within `max_height` (the
/// lowest one if none fits) and the best audio (the preferred language, else the main
/// one, else the highest bitrate), preferring MP4 so the tracks can be joined.
pub fn pick<'a>(period: &'a Period, max_height: Option<u32>, audio_only: bool, lang: Option<&str>) -> Result<Pick<'a>> {
    let usable = |kind: ContentKind| -> std::result::Result<Vec<(&'a AdaptationSet, &'a Representation)>, Error> {
        let all: Vec<_> = period.sets.iter().filter(|s| s.kind == kind && !s.trick).flat_map(|s| s.reps.iter().map(move |r| (s, r))).collect();
        let clear: Vec<_> = all.iter().copied().filter(|(_, r)| matches!(classify(&r.protection), Protection::Clear)).collect();
        match (clear.is_empty(), all.first()) {
            (true, Some((_, r))) => Err(protection_error(classify(&r.protection))),
            _ => Ok(clear),
        }
    };
    let audio_all = usable(ContentKind::Audio)?;
    let video_all = if audio_only && !audio_all.is_empty() { Vec::new() } else { usable(ContentKind::Video)? };
    let video = if video_all.is_empty() {
        None
    } else {
        let h = |r: &Representation| r.height.unwrap_or(0);
        let fits: Vec<_> = video_all.iter().filter(|(_, r)| max_height.is_none_or(|m| h(r) <= m)).collect();
        let pool = if fits.is_empty() {
            let lowest = video_all.iter().map(|(_, r)| h(r)).min().unwrap_or(0);
            video_all.iter().filter(|(_, r)| h(r) == lowest).collect()
        } else {
            fits
        };
        pool.into_iter().map(|(_, r)| *r).max_by_key(|r| (h(r), r.container() == Container::Mp4, r.bandwidth))
    };
    let audio = if video.is_some_and(|v| v.has_audio()) {
        None
    } else {
        let want = video.map_or(Container::Mp4, |v| v.container());
        let lang = lang.map(str::to_ascii_lowercase).filter(|l| !l.is_empty());
        let lang_match = |s: &AdaptationSet| match (&lang, &s.lang) {
            (Some(l), Some(sl)) => {
                let sl = sl.to_ascii_lowercase();
                sl == *l || sl.starts_with(&format!("{l}-"))
            }
            _ => false,
        };
        audio_all.into_iter().max_by_key(|(s, r)| (lang_match(s), r.container() == want, s.main, r.bandwidth)).map(|(_, r)| r)
    };
    if video.is_none() && audio.is_none() {
        return Err(Error::Tool("no playable video or audio in this DASH manifest".into()));
    }
    Ok(Pick { video, audio })
}

/// The single period to download (live and multi-period manifests are refused).
pub fn check(mpd: &Mpd) -> Result<&Period> {
    if mpd.dynamic {
        return Err(Error::Tool("this is a live DASH stream; Super Download Manager records live HLS streams but not live DASH yet".into()));
    }
    match &mpd.periods[..] {
        [p] => Ok(p),
        [] => Err(Error::Protocol("DASH manifest without periods".into())),
        ps => Err(Error::Tool(format!(
            "this DASH stream has {} periods (e.g. ad breaks), which Super Download Manager cannot join yet; try downloading the page as a video page instead",
            ps.len()
        ))),
    }
}

// ------------------------------------------------------------------ download

/// Turn a representation into an HLS-style segment list (resolving `sidx` indexes).
async fn resolve(ctx: &Ctx, rep: &Representation) -> Result<Media> {
    let sidx = match &rep.addressing {
        Addressing::Indexed { url, index, .. } => {
            let data = ctx.get(url, Some(len_off(*index)?)).await?.bytes().await?;
            Some(fmp4::parse_sidx(&data).map_err(|e| Error::Protocol(format!("segment index: {e}")))?)
        }
        _ => None,
    };
    media_of(rep, sidx.as_ref())
}

/// An inclusive byte range `(first, last)` as `(length, offset)`.
fn len_off(r: (u64, u64)) -> Result<(u64, u64)> {
    match r.1.checked_sub(r.0).and_then(|n| n.checked_add(1)) {
        Some(n) => Ok((n, r.0)),
        None => Err(Error::Protocol(format!("invalid byte range {}-{} in the manifest", r.0, r.1))),
    }
}

/// The subsegments a `sidx` (read from `index` of `url`) lists. Untrusted sizes: an
/// empty subsegment or offsets past `u64::MAX` are errors.
fn sidx_refs(url: &Url, index: (u64, u64), sidx: &fmp4::Sidx) -> Result<Vec<SegRef>> {
    if sidx.refs.iter().any(|r| r.is_index) {
        return Err(Error::Tool("this DASH stream uses a nested segment index, which is not supported yet".into()));
    }
    let bad = || Error::Protocol("the segment index points outside the file".into());
    let mut off = index.0.checked_add(sidx.box_size).and_then(|o| o.checked_add(sidx.first_offset)).ok_or_else(bad)?;
    let mut t = sidx.earliest;
    let ts = sidx.timescale.max(1) as f64;
    let mut refs = Vec::with_capacity(sidx.refs.len());
    for r in &sidx.refs {
        if r.size == 0 {
            return Err(Error::Protocol("empty subsegment in the segment index".into()));
        }
        let last = off.checked_add(r.size as u64 - 1).ok_or_else(bad)?;
        refs.push(SegRef { url: url.clone(), range: Some((off, last)), start: t as f64 / ts, duration: r.duration as f64 / ts });
        off = last.checked_add(1).ok_or_else(bad)?;
        t = t.saturating_add(r.duration as u64);
    }
    Ok(refs)
}

/// The segment list of `rep`; `sidx` is its parsed segment index (`SegmentBase`).
fn media_of(rep: &Representation, sidx: Option<&fmp4::Sidx>) -> Result<Media> {
    let (init, refs): (Option<MapInfo>, Vec<SegRef>) = match &rep.addressing {
        Addressing::Segments { init, media } => {
            let init = match init {
                Some(i) => Some(MapInfo { uri: i.url.clone(), byterange: i.range.map(len_off).transpose()? }),
                None => None,
            };
            (init, media.clone())
        }
        Addressing::Single { url } => (None, vec![SegRef { url: url.clone(), range: None, start: 0.0, duration: 0.0 }]),
        Addressing::Indexed { url, init, index } => {
            let sidx = sidx.ok_or_else(|| Error::Protocol("segment index not loaded".into()))?;
            let refs = sidx_refs(url, *index, sidx)?;
            let init = init.or((index.0 > 0).then(|| (0, index.0 - 1)));
            let init = match init {
                Some(r) => Some(MapInfo { uri: url.clone(), byterange: Some(len_off(r)?) }),
                None => None,
            };
            (init, refs)
        }
    };
    if refs.is_empty() {
        return Err(Error::Protocol(format!("representation {} has no segments", rep.id)));
    }
    let mut segments = Vec::with_capacity(refs.len());
    for (k, s) in refs.into_iter().enumerate() {
        segments.push(Segment {
            uri: s.url,
            duration: s.duration,
            seq: k as u64,
            key: None,
            byterange: s.range.map(len_off).transpose()?,
            map: if k == 0 { init.clone() } else { None },
        });
    }
    Ok(Media { target_duration: 0.0, media_sequence: 0, segments, ended: true })
}

/// Start a track folder; a leftover folder from another representation (a different
/// quality picked before resuming) is cleared. Segment URLs are left out of the check:
/// signed CDN links change between fetches of the manifest.
fn prepare_track(dir: &Path, rep: &Representation, media: &Media) -> std::io::Result<()> {
    let tag = format!("{}|{}|{:?}|{:?}|{}", rep.id, rep.bandwidth, rep.height, rep.mime, media.segments.len());
    let marker = dir.join("track.id");
    if dir.exists() && std::fs::read_to_string(&marker).ok().as_deref() != Some(tag.as_str()) {
        std::fs::remove_dir_all(dir)?;
    }
    std::fs::create_dir_all(dir)?;
    std::fs::write(marker, tag)
}

/// Fetch the init segment ahead of the media segments and refuse encrypted tracks.
async fn fetch_init(ctx: &Ctx, media: &Media, dir: &Path) -> Result<()> {
    let Some(map) = media.segments.first().and_then(|s| s.map.as_ref()) else { return Ok(()) };
    let path = dir.join("init.seg");
    let data = match std::fs::read(&path) {
        Ok(d) => d,
        Err(_) => {
            let d = ctx.bytes(&map.uri, map.byterange).await?;
            hls::atomic_write(&path, &d)?;
            d
        }
    };
    if fmp4::is_encrypted(&data) {
        return Err(Error::Drm("Common Encryption".into()));
    }
    Ok(())
}

fn ext_for(c: Container, audio: bool) -> &'static str {
    match (c, audio) {
        (Container::WebM, _) => "webm",
        (Container::Ts, _) => "ts",
        (Container::Mp4, true) => "m4a",
        _ => "mp4",
    }
}

fn track_input(dir: &Path) -> std::io::Result<fmp4::TrackInput> {
    Ok(fmp4::TrackInput { init: dir.join("init.seg"), segments: hls::segment_files(dir)? })
}

/// One track → `out`: the built-in joiner tidies fMP4 (drops per-segment indexes);
/// anything else is concatenated as-is (valid for fMP4, WebM and TS segments).
fn single_track(dir: &Path, container: Container, out: &Path) -> std::io::Result<()> {
    if container == Container::Mp4 && dir.join("init.seg").exists() {
        let tmp = filename::with_suffix(out, ".tmp");
        match track_input(dir).and_then(|t| fmp4::join(&[t], &tmp).map_err(std::io::Error::other)) {
            Ok(_) => return std::fs::rename(&tmp, out),
            Err(e) => {
                tracing::info!("fMP4 tidy-up not used: {e}");
                let _ = std::fs::remove_file(&tmp);
            }
        }
    }
    hls::concat(dir, out).map(|_| ())
}

struct Plan {
    video: Option<Container>,
    audio: Option<Container>,
    ffmpeg: Option<PathBuf>,
}

/// Join the downloaded tracks into the final file (blocking). Returns the output path.
fn assemble(parts: &Path, final_path: &Path, plan: &Plan) -> std::io::Result<PathBuf> {
    let (vdir, adir) = (parts.join("v"), parts.join("a"));
    let out = match (plan.video, plan.audio) {
        (Some(vc), None) => {
            single_track(&vdir, vc, final_path)?;
            final_path.to_path_buf()
        }
        (None, Some(ac)) => {
            single_track(&adir, ac, final_path)?;
            final_path.to_path_buf()
        }
        (Some(vc), Some(ac)) => {
            let mut out = final_path.to_path_buf();
            let mut joined = false;
            if let Some(ff) = &plan.ffmpeg {
                let v_raw = parts.join(format!("video.{}", ext_for(vc, false)));
                let a_raw = parts.join(format!("audio.{}", ext_for(ac, true)));
                single_track(&vdir, vc, &v_raw)?;
                single_track(&adir, ac, &a_raw)?;
                let tmp = parts.join(format!("joined.{}", final_path.extension().and_then(|e| e.to_str()).unwrap_or("mp4")));
                let mut args: Vec<&std::ffi::OsStr> =
                    vec!["-i".as_ref(), v_raw.as_os_str(), "-i".as_ref(), a_raw.as_os_str(), "-map".as_ref(), "0:v".as_ref(), "-map".as_ref(), "1:a".as_ref(), "-c".as_ref(), "copy".as_ref()];
                if final_path.extension().is_some_and(|e| e == "mp4") {
                    args.extend::<[&std::ffi::OsStr; 2]>(["-movflags".as_ref(), "+faststart".as_ref()]);
                }
                args.push(tmp.as_os_str());
                if hls::run_ffmpeg(ff, &args) {
                    std::fs::rename(&tmp, &out)?;
                    joined = true;
                } else {
                    tracing::warn!("ffmpeg could not join the DASH tracks; trying the built-in joiner");
                }
            }
            if !joined && vc == Container::Mp4 && ac == Container::Mp4 {
                let tmp = filename::with_suffix(&out, ".tmp");
                match fmp4::join(&[track_input(&vdir)?, track_input(&adir)?], &tmp) {
                    Ok(s) => {
                        tracing::info!(fragments = s.fragments, "DASH tracks joined (built-in)");
                        std::fs::rename(&tmp, &out)?;
                        joined = true;
                    }
                    Err(e) => {
                        tracing::warn!("built-in fMP4 join failed: {e}");
                        let _ = std::fs::remove_file(&tmp);
                    }
                }
            }
            if !joined {
                // Keep both tracks, playable on their own (VLC / mpv can load the audio too).
                tracing::warn!("DASH video and audio kept as two files (install ffmpeg to join them)");
                out.set_extension(ext_for(vc, false));
                if out.exists() && out != final_path {
                    let dir = out.parent().unwrap().to_path_buf();
                    out = filename::unique_path(&dir, &out.file_name().unwrap().to_string_lossy(), PARTS_SUFFIX);
                }
                single_track(&vdir, vc, &out)?;
                let stem = out.file_stem().unwrap().to_string_lossy().into_owned();
                let dir = out.parent().unwrap().to_path_buf();
                let an = filename::unique_path(&dir, &format!("{stem} (audio).{}", ext_for(ac, true)), PARTS_SUFFIX);
                single_track(&adir, ac, &an)?;
            }
            out
        }
        (None, None) => return Err(std::io::Error::other("nothing downloaded")),
    };
    let _ = std::fs::remove_dir_all(parts);
    Ok(out)
}

pub async fn run(
    client: reqwest::Client,
    req: DashRequest,
    opts: DashOptions,
    progress: watch::Sender<Progress>,
    cancel: CancellationToken,
) -> Result<MediaOutcome> {
    let mut p = Progress::new(&req.url);
    progress.send_replace(p.clone());
    let ctx = Arc::new(Ctx::new(client, &req.headers, opts.limiters.clone()));
    let fail = |p: &mut Progress, e: &Error| {
        p.phase = Phase::Failed;
        p.error = Some(e.to_string());
        progress.send_replace(p.clone());
    };

    // 1. Manifest, tracks and their segments.
    let prepare = async {
        let url = Url::parse(&req.url).map_err(|e| Error::Protocol(format!("invalid URL: {e}")))?;
        let (text, final_url) = ctx.text(&url).await?;
        let mpd = parse(&text, &final_url).map_err(Error::Protocol)?;
        let period = check(&mpd)?;
        let pick = pick(period, req.max_height, req.audio_only, req.audio_lang.as_deref())?;
        let video = match pick.video {
            Some(r) => Some((r.clone(), resolve(&ctx, r).await?)),
            None => None,
        };
        let audio = match pick.audio {
            Some(r) => Some((r.clone(), resolve(&ctx, r).await?)),
            None => None,
        };
        Ok::<_, Error>((url, video, audio))
    };
    let prepared = tokio::select! {
        r = prepare => r,
        _ = cancel.cancelled() => Err(Error::Cancelled),
    };
    let (url, video, audio) = match prepared {
        Ok(v) => v,
        Err(Error::Cancelled) => {
            p.phase = Phase::Paused;
            progress.send_replace(p);
            return Ok(MediaOutcome::Paused);
        }
        Err(e) => {
            fail(&mut p, &e);
            return Err(e);
        }
    };
    let plan = Plan { video: video.as_ref().map(|(r, _)| r.container()), audio: audio.as_ref().map(|(r, _)| r.container()), ffmpeg: opts.ffmpeg.clone() };

    // 2. Output paths.
    let ext = match (plan.video, plan.audio) {
        (Some(v), Some(a)) if v == a => ext_for(v, false),
        (Some(v), Some(_)) => {
            if plan.ffmpeg.is_some() {
                "mkv"
            } else {
                ext_for(v, false)
            }
        }
        (Some(v), None) => ext_for(v, false),
        (None, Some(a)) => ext_for(a, true),
        (None, None) => "mp4",
    };
    let final_path = match &req.existing_path {
        Some(p) => p.clone(),
        None => {
            std::fs::create_dir_all(&req.dest_dir)?;
            filename::unique_path(&req.dest_dir, &format!("{}.{ext}", hls::base_name(req.file_name.as_deref(), &url)), PARTS_SUFFIX)
        }
    };
    let parts = filename::with_suffix(&final_path, PARTS_SUFFIX);
    std::fs::create_dir_all(&parts)?;
    let tracks: Vec<(&Representation, &Media, PathBuf)> = video
        .iter()
        .map(|(r, m)| (r, m, parts.join("v")))
        .chain(audio.iter().map(|(r, m)| (r, m, parts.join("a"))))
        .collect();
    for (rep, media, dir) in &tracks {
        prepare_track(dir, rep, media)?;
    }
    tracing::info!(
        url = %req.url,
        video = ?video.as_ref().map(|(r, m)| (&r.id, r.height, m.segments.len())),
        audio = ?audio.as_ref().map(|(r, m)| (&r.id, m.segments.len())),
        "DASH download"
    );

    let n_total: usize = tracks.iter().map(|(_, m, _)| m.segments.len()).sum();
    ctx.total.store(n_total, Ordering::Relaxed);
    *ctx.done_map.lock() = vec![false; n_total];
    p.phase = Phase::Downloading;
    p.file_name = final_path.file_name().map(|n| n.to_string_lossy().into_owned());
    p.file_path = Some(final_path.clone());
    p.resumable = true;
    progress.send_replace(p.clone());

    // 3. Download.
    let ticker_stop = CancellationToken::new();
    let ticker = hls::spawn_ticker(ctx.clone(), progress.clone(), p.clone(), ticker_stop.clone());
    let concurrency = opts.concurrency.clamp(1, 16);
    let result = async {
        for (_, media, dir) in &tracks {
            tokio::select! {
                r = fetch_init(&ctx, media, dir) => r?,
                _ = cancel.cancelled() => return Err(Error::Cancelled),
            }
        }
        let mut base = 0;
        for (_, media, dir) in &tracks {
            hls::download_track(&ctx, media, dir, &mut hls::Inits::default(), concurrency, base, false, &cancel).await?;
            base += media.segments.len();
        }
        Ok(())
    }
    .await;
    ticker_stop.cancel();
    let _ = ticker.await;
    match result {
        Ok(()) => {}
        Err(Error::Cancelled) => {
            p.phase = Phase::Paused;
            p.speed = 0.0;
            p.connections = 0;
            progress.send_replace(p);
            return Ok(MediaOutcome::Paused);
        }
        Err(e) => {
            fail(&mut p, &e);
            return Err(e);
        }
    }

    // 4. Join.
    p.phase = Phase::Finalizing;
    progress.send_replace(p.clone());
    let (parts2, final2) = (parts.clone(), final_path.clone());
    let assembled = tokio::task::spawn_blocking(move || assemble(&parts2, &final2, &plan)).await.map_err(|e| Error::Io(std::io::Error::other(e)))?;
    let out = match assembled {
        Ok(o) => o,
        Err(e) => {
            let e = Error::Io(e);
            fail(&mut p, &e);
            return Err(e);
        }
    };
    let size = std::fs::metadata(&out).map(|m| m.len()).unwrap_or(0);
    p.phase = Phase::Completed;
    p.file_name = out.file_name().map(|n| n.to_string_lossy().into_owned());
    p.file_path = Some(out.clone());
    p.downloaded = size;
    p.total = Some(size);
    p.speed = 0.0;
    p.connections = 0;
    progress.send_replace(p);
    Ok(MediaOutcome::Completed { path: out, size })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn base() -> Url {
        Url::parse("https://cdn.test/vod/manifest.mpd").unwrap()
    }

    #[test]
    fn durations() {
        assert_eq!(parse_duration("PT1H2M3.5S"), Some(3723.5));
        assert_eq!(parse_duration("PT0S"), Some(0.0));
        assert_eq!(parse_duration("P1DT1S"), Some(86401.0));
        assert_eq!(parse_duration("PT2M"), Some(120.0));
        assert_eq!(parse_duration("1:00"), None);
        assert_eq!(parse_duration("PT5X"), None);
    }

    #[test]
    fn templates() {
        assert_eq!(fill_template("$RepresentationID$/seg-$Number%05d$.m4s", "v1", 7, 0, 0), "v1/seg-00007.m4s");
        assert_eq!(fill_template("t-$Time$-$Bandwidth$.m4s?x=$$", "a", 1, 128000, 90000), "t-90000-128000.m4s?x=$");
        assert_eq!(fill_template("$Number$-$Other$-$", "a", 3, 0, 0), "3-$Other$-$");
        assert_eq!(fill_template("plain.m4s", "a", 3, 0, 0), "plain.m4s");
        // A hostile width must not panic (format! rejects widths over u16::MAX).
        let huge = fill_template("$Number%99999999d$", "a", 3, 0, 0);
        assert_eq!(huge.len(), 32);
        assert!(huge.ends_with('3'));
    }

    const MPD: &str = r#"<?xml version="1.0"?>
<MPD xmlns="urn:mpeg:dash:schema:mpd:2011" type="static" mediaPresentationDuration="PT10S">
  <BaseURL>media/</BaseURL>
  <Period>
    <AdaptationSet contentType="video" mimeType="video/mp4">
      <SegmentTemplate timescale="1000" duration="4000" startNumber="1" initialization="$RepresentationID$/init.mp4" media="$RepresentationID$/$Number%03d$.m4s"/>
      <Representation id="v360" bandwidth="800000" width="640" height="360" codecs="avc1.4d401e"/>
      <Representation id="v1080" bandwidth="5000000" width="1920" height="1080" codecs="avc1.640028">
        <BaseURL>hd/</BaseURL>
      </Representation>
      <Representation id="v720" bandwidth="3000000" width="1280" height="720" codecs="avc1.4d401f"/>
    </AdaptationSet>
    <AdaptationSet contentType="video" mimeType="video/mp4">
      <EssentialProperty schemeIdUri="http://dashif.org/guidelines/trickmode" value="1"/>
      <Representation id="trick" bandwidth="100" height="2160"/>
    </AdaptationSet>
    <AdaptationSet mimeType="audio/mp4" lang="en">
      <Role schemeIdUri="urn:mpeg:dash:role:2011" value="main"/>
      <SegmentTemplate timescale="48000" media="a-$Time$.m4s" initialization="a-init.mp4">
        <SegmentTimeline><S t="0" d="96000" r="3"/><S d="48000" r="-1"/></SegmentTimeline>
      </SegmentTemplate>
      <Representation id="a1" bandwidth="128000" codecs="mp4a.40.2"/>
    </AdaptationSet>
    <AdaptationSet mimeType="audio/mp4" lang="de">
      <Role schemeIdUri="urn:mpeg:dash:role:2011" value="dub"/>
      <SegmentList timescale="1000" duration="5000">
        <Initialization sourceURL="de/init.mp4"/>
        <SegmentURL media="de/1.m4s"/><SegmentURL media="de/2.m4s" mediaRange="10-19"/>
      </SegmentList>
      <Representation id="a-de" bandwidth="196000" codecs="mp4a.40.2"/>
    </AdaptationSet>
    <AdaptationSet mimeType="text/vtt" lang="en"><Representation id="sub" bandwidth="1"><BaseURL>en.vtt</BaseURL></Representation></AdaptationSet>
  </Period>
</MPD>"#;

    #[test]
    fn parses_template_timeline_and_list() {
        let mpd = parse(MPD, &base()).unwrap();
        assert!(!mpd.dynamic);
        let p = check(&mpd).unwrap();
        assert_eq!(p.duration, Some(10.0));
        let v = &p.sets[0];
        assert_eq!(v.kind, ContentKind::Video);
        let Addressing::Segments { init, media } = &v.reps[0].addressing else { panic!() };
        assert_eq!(init.as_ref().unwrap().url.as_str(), "https://cdn.test/vod/media/v360/init.mp4");
        assert_eq!(media.len(), 3, "10 s in 4 s segments");
        assert_eq!(media[2].url.as_str(), "https://cdn.test/vod/media/v360/003.m4s");
        let Addressing::Segments { media, .. } = &v.reps[1].addressing else { panic!() };
        assert_eq!(media[0].url.as_str(), "https://cdn.test/vod/media/hd/v1080/001.m4s", "representation BaseURL");
        assert!(p.sets[1].trick);
        let a = &p.sets[2];
        assert_eq!((a.kind, a.lang.as_deref(), a.main), (ContentKind::Audio, Some("en"), true));
        let Addressing::Segments { media, .. } = &a.reps[0].addressing else { panic!() };
        // 4 × 2 s, then 1 s segments until the end of the 10 s period.
        assert_eq!(media.len(), 6);
        assert_eq!(media[4].url.as_str(), "https://cdn.test/vod/media/a-384000.m4s");
        assert_eq!(media[5].start, 9.0);
        let Addressing::Segments { init, media } = &p.sets[3].reps[0].addressing else { panic!() };
        assert_eq!(init.as_ref().unwrap().url.as_str(), "https://cdn.test/vod/media/de/init.mp4");
        assert_eq!(media[1].range, Some((10, 19)));
        assert_eq!(media[1].start, 5.0);
        assert_eq!(p.sets[4].kind, ContentKind::Text);
    }

    #[test]
    fn picks_quality_and_language() {
        let mpd = parse(MPD, &base()).unwrap();
        let p = &mpd.periods[0];
        let k = pick(p, Some(720), false, None).unwrap();
        assert_eq!(k.video.unwrap().id, "v720");
        assert_eq!(k.audio.unwrap().id, "a1", "main role beats the higher bitrate");
        assert_eq!(pick(p, None, false, None).unwrap().video.unwrap().id, "v1080", "trick-play set ignored");
        assert_eq!(pick(p, Some(240), false, None).unwrap().video.unwrap().id, "v360", "nothing fits: lowest");
        assert_eq!(pick(p, None, false, Some("de")).unwrap().audio.unwrap().id, "a-de");
        let a = pick(p, Some(720), true, None).unwrap();
        assert!(a.video.is_none());
        assert_eq!(a.audio.unwrap().id, "a1");
    }

    #[test]
    fn segment_base_and_single_file() {
        let mpd = r#"<MPD type="static" mediaPresentationDuration="PT4S"><Period>
          <AdaptationSet mimeType="video/mp4">
            <Representation id="1" bandwidth="1" height="480"><BaseURL>https://other.test/v.mp4</BaseURL>
              <SegmentBase indexRange="800-899"><Initialization range="0-799"/></SegmentBase></Representation>
            <Representation id="2" bandwidth="1" height="240"><BaseURL>plain.mp4</BaseURL></Representation>
          </AdaptationSet></Period></MPD>"#;
        let m = parse(mpd, &base()).unwrap();
        let reps = &m.periods[0].sets[0].reps;
        assert_eq!(reps[0].addressing, Addressing::Indexed { url: Url::parse("https://other.test/v.mp4").unwrap(), init: Some((0, 799)), index: (800, 899) });
        assert_eq!(reps[1].addressing, Addressing::Single { url: Url::parse("https://cdn.test/vod/plain.mp4").unwrap() });
    }

    #[test]
    fn drm_live_and_multi_period_refused() {
        let wv = r#"<MPD type="static" mediaPresentationDuration="PT4S"><Period><AdaptationSet mimeType="video/mp4">
            <ContentProtection schemeIdUri="urn:mpeg:dash:mp4protection:2011" value="cenc"/>
            <ContentProtection schemeIdUri="urn:uuid:EDEF8BA9-79D6-4ACE-A3C8-27DCD51D21ED"/>
            <ContentProtection schemeIdUri="urn:uuid:9a04f079-9840-4286-ab92-e65be0885f95"/>
            <Representation id="1" bandwidth="1"><BaseURL>v.mp4</BaseURL></Representation></AdaptationSet></Period></MPD>"#;
        let m = parse(wv, &base()).unwrap();
        match pick(&m.periods[0], None, false, None) {
            Err(Error::Drm(s)) => assert_eq!(s, "Widevine, PlayReady"),
            r => panic!("{r:?}"),
        }
        let ck = wv.replace("urn:uuid:EDEF8BA9-79D6-4ACE-A3C8-27DCD51D21ED", "urn:uuid:e2719d58-a985-b3c9-781a-b030af78d30e").replace("urn:uuid:9a04f079-9840-4286-ab92-e65be0885f95", "urn:mpeg:dash:mp4protection:2011");
        let m = parse(&ck, &base()).unwrap();
        assert!(matches!(pick(&m.periods[0], None, false, None), Err(Error::Tool(s)) if s.contains("ClearKey")));
        let live = parse(r#"<MPD type="dynamic"><Period/></MPD>"#, &base()).unwrap();
        assert!(matches!(check(&live), Err(Error::Tool(s)) if s.contains("live")));
        let two = parse(r#"<MPD type="static"><Period start="PT0S"/><Period start="PT30S"/></MPD>"#, &base()).unwrap();
        assert!(matches!(check(&two), Err(Error::Tool(s)) if s.contains("2 periods")));
        assert!(parse("<html/>", &base()).is_err());
    }

    /// The template filler as it was before templates were compiled: the reference.
    fn fill_reference(t: &str, id: &str, number: u64, bandwidth: u64, time: u64) -> String {
        let mut out = String::new();
        let mut rest = t;
        while let Some(i) = rest.find('$') {
            out.push_str(&rest[..i]);
            let after = &rest[i + 1..];
            let Some(j) = after.find('$') else {
                out.push_str(&rest[i..]);
                return out;
            };
            let tok = &after[..j];
            rest = &after[j + 1..];
            let (name, fmt) = match tok.split_once('%') {
                Some((n, f)) => (n, Some(f)),
                None => (tok, None),
            };
            let v = match name {
                "" => {
                    out.push('$');
                    continue;
                }
                "RepresentationID" => {
                    out.push_str(id);
                    continue;
                }
                "Number" => number,
                "Bandwidth" => bandwidth,
                "Time" => time,
                _ => {
                    out.push('$');
                    out.push_str(tok);
                    out.push('$');
                    continue;
                }
            };
            let width = fmt.and_then(|f| f.strip_suffix('d')).and_then(|w| w.parse::<usize>().ok()).unwrap_or(0).min(32);
            out.push_str(&format!("{v:0width$}"));
        }
        out.push_str(rest);
        out
    }

    /// Joining the template once gives exactly what a join per segment gives, for
    /// templates with queries, fragments, `..`, absolute URLs, odd IDs and markers in
    /// places digits cannot go (the host), which fall back to the slow path.
    #[test]
    fn shared_base_urls_match_a_join_per_segment() {
        use crate::testutil::Rng;
        let templates = [
            "$RepresentationID$/seg-$Number%05d$.m4s",
            "t-$Time$-$Bandwidth$.m4s?x=$$&n=$Number$",
            "seg.m4s?time=$Time%010d$#frag$Number$",
            "../up/$Number$/../x-$Time$.m4s",
            "a b/é/$Number$%20q.m4s?q=a b&t=$Time$",
            "/abs/$Number$.m4s",
            "//other.test/p/$Number$.m4s",
            "https://cdn$Number$.test/$Time$.m4s",
            "https://u$Number$:p@cdn.test/$Time$.m4s",
            "https://cdn.test:80$Number$/x.m4s",
            "data:text/plain,$Number$",
            "$Number$",
            "$Number$/..",
            "%$Number$/%2$Time$/.$Number$/..$Time$",
            "x\\y\\$Number$.m4s",
            "plain.m4s",
            "$Number$-$Other$-$",
            "zqZ$Number$zqZ",
            "$RepresentationID$-$Number$",
        ];
        let ids = ["v1", "a b", "../x", "?q", "#f", "zqZ0zqZ", "$Number$", "é"];
        let bases = ["https://cdn.test/vod/manifest.mpd?token=abc", "http://h.test/a/b/", "https://h.test", "http://[::1]:8080/m.mpd#x"];
        let mut rng = Rng::new(42);
        for t in templates {
            for id in ids {
                for b in bases {
                    let base = Url::parse(b).unwrap();
                    let rc = RepCtx { id, bandwidth: 128_000, base: &base, period: None };
                    let mut urls = TemplateUrls::new(t, &rc);
                    for _ in 0..20 {
                        let (n, tm) = match rng.below(3) {
                            0 => (rng.below(1000) as u64, rng.next() % 1_000_000),
                            1 => (rng.next(), rng.next()),
                            _ => (u64::MAX, 0),
                        };
                        assert_eq!(fill_template(t, id, n, 128_000, tm), fill_reference(t, id, n, 128_000, tm));
                        let slow = base.join(&fill_template(t, id, n, 128_000, tm)).map_err(|_| ());
                        let fast = urls.url(n, tm).map_err(|_| ());
                        assert_eq!(fast, slow, "template {t:?} id {id:?} base {b} n {n} t {tm}");
                    }
                }
            }
        }
        // The fast path is taken for the usual layouts.
        let base = Url::parse(bases[0]).unwrap();
        let rc = RepCtx { id: "v1", bandwidth: 1, base: &base, period: None };
        assert!(TemplateUrls::new(templates[0], &rc).parts.is_some());
        assert!(TemplateUrls::new(templates[1], &rc).parts.is_some());
        assert!(TemplateUrls::new(templates[7], &rc).parts.is_none(), "marker in the host");
        // Random templates and formats: same as the reference filler, never a panic.
        let alphabet = ["$", "Number", "Time", "Bandwidth", "RepresentationID", "%", "0", "5", "d", "99999999999999999999", "x", "/", "?", "é"];
        for _ in 0..3000 {
            let t: String = (0..rng.below(12)).map(|_| *rng.pick(&alphabet)).collect();
            let (n, tm, bw) = (rng.next(), rng.next(), rng.next());
            assert_eq!(fill_template(&t, "id", n, bw, tm), fill_reference(&t, "id", n, bw, tm), "{t:?}");
        }
    }

    /// Hostile manifests: never a panic (or an overflow) while parsing, picking or
    /// turning a representation into segments, including templates and timelines with
    /// huge numbers.
    #[test]
    fn never_panics_on_hostile_mpds() {
        use crate::testutil::{Rng, mutate_bytes, mutate_numbers, mutate_text, no_panic};
        let fixture = std::fs::read_to_string(Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/dash/manifest.mpd")).unwrap();
        let extra = r#"<MPD type="static" mediaPresentationDuration="PT4S"><Period>
          <AdaptationSet mimeType="video/mp4">
            <Representation id="1" bandwidth="1" height="480"><BaseURL>https://other.test/v.mp4</BaseURL>
              <SegmentBase indexRange="800-899"><Initialization range="0-799"/></SegmentBase></Representation>
            <Representation id="2" bandwidth="1" height="240"><BaseURL>plain.mp4</BaseURL></Representation>
            <Representation id="3" bandwidth="1" height="360"><SegmentTemplate media="$Number$.m4s" startNumber="18446744073709551610" endNumber="18446744073709551615" duration="1"/></Representation>
          </AdaptationSet>
          <AdaptationSet mimeType="audio/mp4"><ContentProtection schemeIdUri="urn:uuid:e2719d58-a985-b3c9-781a-b030af78d30e"/>
            <Representation id="a" bandwidth="96000"><SegmentTemplate media="$Time$.m4s" timescale="1"><SegmentTimeline><S t="18446744073709551610" d="2" r="1"/></SegmentTimeline></SegmentTemplate></Representation>
          </AdaptationSet></Period><Period start="PT4S"/></MPD>"#;
        let samples = [MPD, extra, fixture.as_str()];
        let mut sidx = vec![0u8; 0];
        sidx.extend(0u32.to_be_bytes()); // version 0, flags
        sidx.extend(1u32.to_be_bytes()); // reference_ID
        sidx.extend(1000u32.to_be_bytes()); // timescale
        sidx.extend(0u32.to_be_bytes()); // earliest
        sidx.extend(16u32.to_be_bytes()); // first_offset
        sidx.extend([0, 0, 0, 2]);
        for (size, dur) in [(5000u32, 2000u32), (6000, 1500)] {
            sidx.extend(size.to_be_bytes());
            sidx.extend(dur.to_be_bytes());
            sidx.extend(0x9000_0000u32.to_be_bytes());
        }
        let mut sidx_box = ((sidx.len() + 8) as u32).to_be_bytes().to_vec();
        sidx_box.extend(b"sidx");
        sidx_box.extend(&sidx);
        let base = base();
        let mut rng = Rng::new(0x5eed_0002);
        let mut parsed_ok = 0;
        for i in 0..3000 {
            // Mostly numbers only (XML breaks easily, and then nothing past the parser runs).
            let sample = samples[i % samples.len()];
            let text = if i % 3 == 0 { mutate_text(&mut rng, sample) } else { mutate_numbers(&mut rng, sample) };
            let index = mutate_bytes(&mut rng, &sidx_box);
            no_panic("DASH manifest", &(text, index), |(text, index)| {
                let Ok(mpd) = parse(text, &base) else { return };
                parsed_ok += 1;
                let _ = crate::quality::from_dash(&mpd);
                let _ = check(&mpd);
                let parsed = fmp4::parse_sidx(index).ok();
                for p in &mpd.periods {
                    for (h, ao, lang) in [(None, false, None), (Some(720), false, Some("de")), (Some(0), true, Some(""))] {
                        let _ = pick(p, h, ao, lang);
                    }
                    for s in &p.sets {
                        for r in &s.reps {
                            let _ = r.container();
                            let _ = media_of(r, parsed.as_ref());
                        }
                    }
                }
            });
        }
        assert!(parsed_ok > 1500, "most mutants should still parse ({parsed_ok})");
        // The sidx conversion on its own, with extreme numbers.
        let url = base.clone();
        for (index, size, first_offset) in [((0, 99), 0u32, 0u64), ((u64::MAX - 10, u64::MAX), 5, 0), ((0, 99), 1, u64::MAX), ((0, 0), 0x7fff_ffff, u64::MAX - 0x7fff_fff0)] {
            let s = fmp4::Sidx { timescale: 0, earliest: u64::MAX, first_offset, box_size: 100, refs: vec![fmp4::SidxRef { is_index: false, size, duration: u32::MAX }; 3] };
            no_panic("sidx", &s, |s| {
                let _ = sidx_refs(&url, index, s);
            });
        }
        for s in ["P", "PT", "P1Y2M3W4DT5H6M7.5S", "PT99999999999999999999999999999999999999H", "-PT1S", "PT.S", "PT1..5S", "P1DT", "PTNaNS"] {
            no_panic("duration", &s, |s| {
                let _ = parse_duration(s);
            });
        }
    }

    #[test]
    fn muxed_video_needs_no_audio() {
        let mpd = r#"<MPD type="static" mediaPresentationDuration="PT4S"><Period>
          <AdaptationSet mimeType="video/mp4"><Representation id="av" bandwidth="1" height="360" codecs="avc1.42c01e,mp4a.40.2"><BaseURL>av.mp4</BaseURL></Representation></AdaptationSet>
          <AdaptationSet mimeType="audio/mp4"><Representation id="a" bandwidth="1"><BaseURL>a.mp4</BaseURL></Representation></AdaptationSet>
        </Period></MPD>"#;
        let m = parse(mpd, &base()).unwrap();
        let k = pick(&m.periods[0], None, false, None).unwrap();
        assert_eq!(k.video.unwrap().id, "av");
        assert!(k.audio.is_none());
    }
}
