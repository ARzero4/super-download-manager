//! Fragmented MP4 (DASH / CMAF) joiner: the init segment and media segments of one or
//! two tracks (typically video + audio) become one fragmented MP4, without re-encoding
//! and without ffmpeg.
//!
//! Each track's segments are valid fMP4 on their own (`init` + `moof`/`mdat` pairs);
//! joining two tracks only needs a combined `moov` (both `trak`s and `trex`es, track
//! IDs renumbered, durations rescaled to one movie timescale) and the fragments
//! interleaved by decode time with their `tfhd` track IDs and `mfhd` sequence numbers
//! patched. Sample data is copied byte for byte. `trun` data offsets stay valid because
//! each `moof` is copied together with the boxes that follow it up to its last `mdat`.
//! Index boxes (`sidx`, `styp`, `emsg`, `prft`, `mfra`) between fragments are dropped.
//!
//! Memory stays flat: a first pass reads only box headers and `moof`s, the second
//! streams the data.

use super::MuxError;
use std::fs::File;
use std::io::{BufWriter, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};

type Result<T> = std::result::Result<T, MuxError>;

/// One track: its init segment and its media segments in order.
#[derive(Debug, Clone)]
pub struct TrackInput {
    pub init: PathBuf,
    pub segments: Vec<PathBuf>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct JoinStats {
    pub tracks: usize,
    pub fragments: usize,
    pub size: u64,
}

fn invalid(s: impl Into<String>) -> MuxError {
    MuxError::Invalid(s.into())
}

fn be16(b: &[u8], i: usize) -> Option<u16> {
    Some(u16::from_be_bytes(b.get(i..i + 2)?.try_into().ok()?))
}

fn be32(b: &[u8], i: usize) -> Option<u32> {
    Some(u32::from_be_bytes(b.get(i..i + 4)?.try_into().ok()?))
}

fn be64(b: &[u8], i: usize) -> Option<u64> {
    Some(u64::from_be_bytes(b.get(i..i + 8)?.try_into().ok()?))
}

fn put32(b: &mut [u8], i: usize, v: u32) {
    b[i..i + 4].copy_from_slice(&v.to_be_bytes());
}

fn put64(b: &mut [u8], i: usize, v: u64) {
    b[i..i + 8].copy_from_slice(&v.to_be_bytes());
}

/// Write `v` at `b[i..]`, which must lie inside the box ending at `end` (untrusted
/// input: a field the box is too short for is an error, not a panic).
fn put_in(b: &mut [u8], i: usize, end: usize, v: &[u8]) -> Result<()> {
    match i.checked_add(v.len()) {
        Some(e) if e <= end && end <= b.len() => {
            b[i..e].copy_from_slice(v);
            Ok(())
        }
        _ => Err(invalid("box too short for its fields")),
    }
}

/// A box inside a buffer: absolute offsets of the box start, its body and its end.
#[derive(Debug, Clone, Copy)]
struct BoxAt {
    kind: [u8; 4],
    start: usize,
    body: usize,
    end: usize,
}

/// The boxes laid out in `data[from..to]`.
fn boxes(data: &[u8], from: usize, to: usize) -> Result<Vec<BoxAt>> {
    let mut out = Vec::new();
    let mut i = from;
    while i < to {
        if to - i < 8 {
            return Err(invalid("truncated box header"));
        }
        let size = be32(data, i).unwrap() as u64;
        let kind: [u8; 4] = data[i + 4..i + 8].try_into().unwrap();
        let (size, hdr) = match size {
            0 => ((to - i) as u64, 8),
            1 => (be64(data, i + 8).ok_or_else(|| invalid("truncated box header"))?, 16),
            s => (s, 8),
        };
        if size < hdr as u64 || size > (to - i) as u64 {
            return Err(invalid(format!("bad size of box {}", String::from_utf8_lossy(&kind))));
        }
        out.push(BoxAt { kind, start: i, body: i + hdr, end: i + size as usize });
        i += size as usize;
    }
    Ok(out)
}

fn child(data: &[u8], parent: BoxAt, kind: &[u8; 4]) -> Option<BoxAt> {
    boxes(data, parent.body, parent.end).ok()?.into_iter().find(|b| &b.kind == kind)
}

fn path(data: &[u8], root: BoxAt, path: &[&[u8; 4]]) -> Option<BoxAt> {
    path.iter().try_fold(root, |b, k| child(data, b, k))
}

fn top(data: &[u8], kind: &[u8; 4]) -> Option<BoxAt> {
    boxes(data, 0, data.len()).ok()?.into_iter().find(|b| &b.kind == kind)
}

/// Whether an init segment (`ftyp` + `moov`) describes encrypted tracks (`pssh`, or
/// `encv`/`enca` sample entries). Unparsable input is reported as not encrypted.
pub fn is_encrypted(init: &[u8]) -> bool {
    let Some(moov) = top(init, b"moov") else { return false };
    let Ok(children) = boxes(init, moov.body, moov.end) else { return false };
    children.iter().any(|b| &b.kind == b"pssh")
        || children.iter().filter(|b| &b.kind == b"trak").any(|t| {
            path(init, *t, &[b"mdia", b"minf", b"stbl", b"stsd"])
                .and_then(|stsd| boxes(init, stsd.body + 8, stsd.end).ok())
                .is_some_and(|entries| entries.iter().any(|e| matches!(&e.kind, b"encv" | b"enca" | b"encs" | b"enct")))
        })
}

// ------------------------------------------------------------------ sidx

/// One `sidx` reference: a subsegment (or, with `is_index`, another `sidx`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SidxRef {
    pub is_index: bool,
    pub size: u32,
    pub duration: u32,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Sidx {
    pub timescale: u32,
    pub earliest: u64,
    /// Bytes from the end of the `sidx` box to the first subsegment.
    pub first_offset: u64,
    /// Size of the `sidx` box itself.
    pub box_size: u64,
    pub refs: Vec<SidxRef>,
}

/// Parse the first `sidx` box in `data` (a segment index fetched by byte range).
pub fn parse_sidx(data: &[u8]) -> Result<Sidx> {
    let all = boxes(data, 0, data.len()).or_else(|_| {
        // The fetched range may stop inside a following box: only the first one matters.
        let size = be32(data, 0).ok_or_else(|| invalid("empty index"))? as usize;
        boxes(data, 0, size.min(data.len()))
    })?;
    let b = all.into_iter().find(|b| &b.kind == b"sidx").ok_or_else(|| invalid("no sidx box in the segment index"))?;
    let d = &data[b.body..b.end];
    let short = || invalid("truncated sidx");
    let version = *d.first().ok_or_else(short)?;
    let timescale = be32(d, 8).ok_or_else(short)?;
    let (earliest, first_offset, mut i) = if version == 0 {
        (be32(d, 12).ok_or_else(short)? as u64, be32(d, 16).ok_or_else(short)? as u64, 20)
    } else {
        (be64(d, 12).ok_or_else(short)?, be64(d, 20).ok_or_else(short)?, 28)
    };
    let count = be16(d, i + 2).ok_or_else(short)? as usize;
    i += 4;
    let mut refs = Vec::with_capacity(count);
    for _ in 0..count {
        let a = be32(d, i).ok_or_else(short)?;
        let duration = be32(d, i + 4).ok_or_else(short)?;
        refs.push(SidxRef { is_index: a >> 31 == 1, size: a & 0x7fff_ffff, duration });
        i += 12;
    }
    Ok(Sidx { timescale, earliest, first_offset, box_size: (b.end - b.start) as u64, refs })
}

// ------------------------------------------------------------------ init

struct InitInfo {
    data: Vec<u8>,
    moov: BoxAt,
    trak: BoxAt,
    trex: Option<BoxAt>,
    track_id: u32,
    movie_timescale: u32,
    media_timescale: u32,
    default_duration: u32,
}

fn fullbox_version(data: &[u8], b: BoxAt) -> u8 {
    data.get(b.body).copied().unwrap_or(0)
}

fn read_init(p: &Path) -> Result<InitInfo> {
    let len = std::fs::metadata(p)?.len();
    if len > 64 << 20 {
        return Err(invalid("init segment too large"));
    }
    init_info(std::fs::read(p)?)
}

fn init_info(data: Vec<u8>) -> Result<InitInfo> {
    let moov = top(&data, b"moov").ok_or_else(|| invalid("init segment has no moov"))?;
    let children = boxes(&data, moov.body, moov.end)?;
    let traks: Vec<BoxAt> = children.iter().copied().filter(|b| &b.kind == b"trak").collect();
    let [trak] = traks[..] else {
        return Err(MuxError::Unsupported(format!("init segment with {} tracks", traks.len())));
    };
    let mvex = children.iter().copied().find(|b| &b.kind == b"mvex").ok_or_else(|| invalid("not a fragmented MP4 (no mvex)"))?;
    let mvhd = children.iter().copied().find(|b| &b.kind == b"mvhd").ok_or_else(|| invalid("no mvhd"))?;
    let ts_at = |b: BoxAt| if fullbox_version(&data, b) == 1 { b.body + 20 } else { b.body + 12 };
    let movie_timescale = be32(&data, ts_at(mvhd)).filter(|t| *t > 0).ok_or_else(|| invalid("bad mvhd"))?;
    let tkhd = child(&data, trak, b"tkhd").ok_or_else(|| invalid("no tkhd"))?;
    let id_at = if fullbox_version(&data, tkhd) == 1 { tkhd.body + 20 } else { tkhd.body + 12 };
    let track_id = be32(&data, id_at).ok_or_else(|| invalid("bad tkhd"))?;
    let mdhd = path(&data, trak, &[b"mdia", b"mdhd"]).ok_or_else(|| invalid("no mdhd"))?;
    let media_timescale = be32(&data, ts_at(mdhd)).filter(|t| *t > 0).ok_or_else(|| invalid("bad mdhd"))?;
    let trex = boxes(&data, mvex.body, mvex.end)?.into_iter().find(|b| &b.kind == b"trex" && be32(&data[..b.end], b.body + 4) == Some(track_id));
    let default_duration = trex.and_then(|t| be32(&data[..t.end], t.body + 12)).unwrap_or(0);
    Ok(InitInfo { data, moov, trak, trex, track_id, movie_timescale, media_timescale, default_duration })
}

fn rescale(v: u64, from: u32, to: u32) -> u64 {
    if from == to { v } else { (v as u128 * to as u128 / from as u128).min(u64::MAX as u128) as u64 }
}

fn wrap(kind: &[u8; 4], body: &[u8]) -> Vec<u8> {
    let mut v = Vec::with_capacity(body.len() + 8);
    v.extend_from_slice(&(body.len() as u32 + 8).to_be_bytes());
    v.extend_from_slice(kind);
    v.extend_from_slice(body);
    v
}

/// The `trak` of `init` with its track ID set to `id` and its durations (`tkhd`,
/// `elst`) moved to the output's movie timescale.
fn patched_trak(init: &InitInfo, id: u32, movie_ts: u32) -> Result<Vec<u8>> {
    let d = &init.data;
    let mut out = d[init.trak.start..init.trak.end].to_vec();
    let base = init.trak.start;
    if let Some(tkhd) = child(d, init.trak, b"tkhd") {
        // Fields are read and written only inside the tkhd box itself.
        let end = tkhd.end - base;
        let tk = &d[..tkhd.end];
        if fullbox_version(d, tkhd) == 1 {
            put_in(&mut out, tkhd.body + 20 - base, end, &id.to_be_bytes())?;
            if let Some(v) = be64(tk, tkhd.body + 28) {
                put_in(&mut out, tkhd.body + 28 - base, end, &rescale(v, init.movie_timescale, movie_ts).to_be_bytes())?;
            }
        } else {
            put_in(&mut out, tkhd.body + 12 - base, end, &id.to_be_bytes())?;
            if let Some(v) = be32(tk, tkhd.body + 20) {
                let v = rescale(v as u64, init.movie_timescale, movie_ts).min(u32::MAX as u64) as u32;
                put_in(&mut out, tkhd.body + 20 - base, end, &v.to_be_bytes())?;
            }
        }
    }
    if let Some(elst) = path(d, init.trak, &[b"edts", b"elst"]) {
        let v1 = fullbox_version(d, elst) == 1;
        let n = be32(d, elst.body + 4).unwrap_or(0) as usize;
        let step = if v1 { 20 } else { 12 };
        for k in 0..n {
            let at = elst.body + 8 + k * step;
            if at + step > elst.end {
                break;
            }
            if v1 {
                let v = be64(d, at).unwrap();
                put64(&mut out, at - base, rescale(v, init.movie_timescale, movie_ts));
            } else {
                let v = be32(d, at).unwrap() as u64;
                put32(&mut out, at - base, rescale(v, init.movie_timescale, movie_ts).min(u32::MAX as u64) as u32);
            }
        }
    }
    Ok(out)
}

/// `ftyp` + the combined `moov` for all tracks (track IDs 1, 2, …).
fn header(inits: &[InitInfo]) -> Result<Vec<u8>> {
    let first = &inits[0];
    let d = &first.data;
    let movie_ts = first.movie_timescale;
    let mut out = match top(d, b"ftyp") {
        Some(f) => d[f.start..f.end].to_vec(),
        None => wrap(b"ftyp", b"iso6\0\0\0\0iso6mp41"),
    };
    let mut moov = Vec::new();
    for b in boxes(d, first.moov.body, first.moov.end)? {
        match &b.kind {
            b"mvhd" => {
                let mut m = d[b.start..b.end].to_vec();
                let n = m.len();
                if n < b.body - b.start + 4 {
                    return Err(invalid("mvhd too short"));
                }
                put32(&mut m, n - 4, inits.len() as u32 + 1); // next_track_ID
                moov.extend(m);
            }
            b"trak" | b"mvex" | b"pssh" => {}
            _ => moov.extend_from_slice(&d[b.start..b.end]),
        }
    }
    let mut mvex = Vec::new();
    if let Some(mehd) = path(d, first.moov, &[b"mvex", b"mehd"]) {
        mvex.extend_from_slice(&d[mehd.start..mehd.end]);
    }
    for (k, init) in inits.iter().enumerate() {
        let id = k as u32 + 1;
        moov.extend(patched_trak(init, id, movie_ts)?);
        let trex = match init.trex {
            Some(t) => {
                let mut t2 = init.data[t.start..t.end].to_vec();
                let end = t2.len();
                put_in(&mut t2, t.body + 4 - t.start, end, &id.to_be_bytes())?;
                t2
            }
            None => {
                // Defaults: sample description 1, everything else per fragment.
                let mut body = vec![0u8; 24];
                put32(&mut body, 4, id);
                put32(&mut body, 8, 1);
                wrap(b"trex", &body)
            }
        };
        mvex.extend(trex);
    }
    moov.extend(wrap(b"mvex", &mvex));
    out.extend(wrap(b"moov", &moov));
    Ok(out)
}

// ------------------------------------------------------------------ fragments

/// A `moof` and the boxes after it, up to the end of its last `mdat`.
#[derive(Debug, Clone)]
struct Fragment {
    file: usize,
    moof: (u64, u64),
    /// End of the last `mdat` that follows the `moof`.
    end: u64,
    /// A trailing `mdat` with size 0 ("to the end of the file"): its offset and real size.
    open_mdat: Option<(u64, u64)>,
    /// Decode time in the track's timescale.
    time: u64,
}

struct MoofInfo {
    time: Option<u64>,
    duration: u64,
}

/// Decode time (`tfdt`) and duration (`trun`) of a `moof` of the given track.
fn moof_info(moof: &[u8], track_id: u32, default_duration: u32) -> Result<MoofInfo> {
    let root = BoxAt { kind: *b"moof", start: 0, body: 8, end: moof.len() };
    let mut info = MoofInfo { time: None, duration: 0 };
    for traf in boxes(moof, root.body, root.end)?.into_iter().filter(|b| &b.kind == b"traf") {
        let tfhd = child(moof, traf, b"tfhd").ok_or_else(|| invalid("traf without tfhd"))?;
        let flags = be32(moof, tfhd.body).ok_or_else(|| invalid("bad tfhd"))? & 0xff_ffff;
        if be32(moof, tfhd.body + 4) != Some(track_id) {
            return Err(MuxError::Unsupported("fragment of another track".into()));
        }
        if flags & 0x1 != 0 {
            // Absolute offsets into the original file: cannot be moved safely.
            return Err(MuxError::Unsupported("fragments with absolute data offsets".into()));
        }
        let mut i = tfhd.body + 8;
        if flags & 0x2 != 0 {
            i += 4;
        }
        let default_dur = if flags & 0x8 != 0 { be32(moof, i).ok_or_else(|| invalid("bad tfhd"))? } else { default_duration };
        if let Some(tfdt) = child(moof, traf, b"tfdt") {
            let t = if fullbox_version(moof, tfdt) == 1 { be64(moof, tfdt.body + 4) } else { be32(moof, tfdt.body + 4).map(u64::from) };
            info.time = info.time.or(t);
        }
        for trun in boxes(moof, traf.body, traf.end)?.into_iter().filter(|b| &b.kind == b"trun") {
            let tflags = be32(moof, trun.body).unwrap_or(0) & 0xff_ffff;
            let count = be32(moof, trun.body + 4).ok_or_else(|| invalid("bad trun"))? as u64;
            // Untrusted counts and durations: the sum saturates instead of wrapping.
            if tflags & 0x100 == 0 {
                info.duration = info.duration.saturating_add(count * default_dur as u64);
                continue;
            }
            let mut j = trun.body + 8 + if tflags & 0x1 != 0 { 4 } else { 0 } + if tflags & 0x4 != 0 { 4 } else { 0 };
            let per = 4 * [0x100, 0x200, 0x400, 0x800].iter().filter(|f| tflags & **f != 0).count();
            for _ in 0..count {
                info.duration = info.duration.saturating_add(be32(moof, j).ok_or_else(|| invalid("truncated trun"))? as u64);
                j += per;
            }
        }
    }
    Ok(info)
}

fn read_header(f: &mut File, at: u64, file_len: u64) -> Result<Option<([u8; 4], u64, u64)>> {
    if at + 8 > file_len {
        return Ok(None);
    }
    f.seek(SeekFrom::Start(at))?;
    let mut h = [0u8; 16];
    f.read_exact(&mut h[..8])?;
    let kind: [u8; 4] = h[4..8].try_into().unwrap();
    let (size, hdr) = match u32::from_be_bytes(h[..4].try_into().unwrap()) {
        0 => (file_len - at, 0),
        1 => {
            f.read_exact(&mut h[8..16])?;
            (u64::from_be_bytes(h[8..16].try_into().unwrap()), 16)
        }
        s => (s as u64, 8),
    };
    // A box must cover at least its header (a size-0 box runs to the end, which is at
    // least 8 bytes away) and end inside the file; `checked_add` stops a 64-bit size
    // from wrapping around (which would loop forever).
    if size < hdr.max(8) || at.checked_add(size).is_none_or(|end| end > file_len) {
        return Err(invalid(format!("bad size of box {}", String::from_utf8_lossy(&kind))));
    }
    // `hdr == 0` marks a size-0 box.
    Ok(Some((kind, size, hdr)))
}

/// The fragments of one track, in file order.
fn scan(files: &[PathBuf], init: &InitInfo) -> Result<Vec<Fragment>> {
    let mut out: Vec<Fragment> = Vec::new();
    let mut clock = 0u64;
    for (fi, p) in files.iter().enumerate() {
        let mut f = File::open(p)?;
        let len = f.metadata()?.len();
        let mut at = 0u64;
        let mut cur: Option<Fragment> = None;
        while let Some((kind, size, hdr)) = read_header(&mut f, at, len)? {
            match &kind {
                b"moof" => {
                    if let Some(c) = cur.take() {
                        out.push(c);
                    }
                    if size > 64 << 20 {
                        return Err(invalid("moof too large"));
                    }
                    let mut moof = vec![0u8; size as usize];
                    f.seek(SeekFrom::Start(at))?;
                    f.read_exact(&mut moof)?;
                    let info = moof_info(&moof, init.track_id, init.default_duration)?;
                    let time = info.time.unwrap_or(clock);
                    clock = time.saturating_add(info.duration);
                    cur = Some(Fragment { file: fi, moof: (at, size), end: at + size, open_mdat: None, time });
                }
                b"mdat" => {
                    let Some(c) = cur.as_mut() else { return Err(invalid("mdat before any moof")) };
                    c.end = at + size;
                    if hdr == 0 {
                        c.open_mdat = Some((at, size));
                    }
                }
                // Anything else between fragments (sidx, styp, emsg, prft, mfra, free) is
                // dropped unless an mdat of the current fragment still follows.
                _ => {}
            }
            at += size;
        }
        if at != len {
            return Err(invalid("trailing bytes after the last box"));
        }
        if let Some(c) = cur.take() {
            if c.end == c.moof.0 + c.moof.1 {
                return Err(invalid("moof without mdat"));
            }
            out.push(c);
        }
    }
    if out.is_empty() {
        return Err(invalid("no fragments"));
    }
    Ok(out)
}

fn copy_range(f: &mut File, from: u64, to: u64, out: &mut impl Write) -> Result<()> {
    f.seek(SeekFrom::Start(from))?;
    let n = std::io::copy(&mut Read::by_ref(f).take(to - from), out)?;
    if n != to - from {
        return Err(invalid("segment file shrank while joining"));
    }
    Ok(())
}

/// Join one or more fragmented MP4 tracks into `out` (overwritten).
pub fn join(tracks: &[TrackInput], out: &Path) -> Result<JoinStats> {
    if tracks.is_empty() {
        return Err(invalid("nothing to join"));
    }
    let inits: Vec<InitInfo> = tracks.iter().map(|t| read_init(&t.init)).collect::<Result<_>>()?;
    if inits.iter().any(|i| is_encrypted(&i.data)) {
        return Err(MuxError::Unsupported("encrypted tracks".into()));
    }
    let frags: Vec<Vec<Fragment>> = tracks.iter().zip(&inits).map(|(t, i)| scan(&t.segments, i)).collect::<Result<_>>()?;
    let head = header(&inits)?;

    let mut w = BufWriter::with_capacity(1 << 20, File::create(out)?);
    w.write_all(&head)?;
    let mut next = vec![0usize; tracks.len()];
    let mut open: Vec<Option<(usize, File)>> = (0..tracks.len()).map(|_| None).collect();
    let mut seq = 0u32;
    let mut moof = Vec::new();
    loop {
        // The track whose next fragment starts first (ties: track order).
        let pick = (0..tracks.len())
            .filter(|&k| next[k] < frags[k].len())
            .min_by(|&a, &b| {
                let ta = frags[a][next[a]].time as f64 / inits[a].media_timescale as f64;
                let tb = frags[b][next[b]].time as f64 / inits[b].media_timescale as f64;
                ta.total_cmp(&tb)
            });
        let Some(k) = pick else { break };
        let fr = frags[k][next[k]].clone();
        next[k] += 1;
        seq += 1;
        if open[k].as_ref().is_none_or(|(fi, _)| *fi != fr.file) {
            open[k] = Some((fr.file, File::open(&tracks[k].segments[fr.file])?));
        }
        let f = &mut open[k].as_mut().unwrap().1;
        // Patch the moof: sequence number and track ID.
        moof.resize(fr.moof.1 as usize, 0);
        f.seek(SeekFrom::Start(fr.moof.0))?;
        f.read_exact(&mut moof)?;
        let root = BoxAt { kind: *b"moof", start: 0, body: 8, end: moof.len() };
        for b in boxes(&moof, root.body, root.end)? {
            match &b.kind {
                b"mfhd" => put_in(&mut moof, b.body + 4, b.end, &seq.to_be_bytes())?,
                b"traf" => {
                    if let Some(tfhd) = child(&moof, b, b"tfhd") {
                        put_in(&mut moof, tfhd.body + 4, tfhd.end, &(k as u32 + 1).to_be_bytes())?;
                    }
                }
                _ => {}
            }
        }
        w.write_all(&moof)?;
        let from = fr.moof.0 + fr.moof.1;
        match fr.open_mdat {
            Some((at, size)) => {
                let size = u32::try_from(size).map_err(|_| MuxError::Unsupported("open-ended mdat over 4 GB".into()))?;
                copy_range(f, from, at, &mut w)?;
                w.write_all(&size.to_be_bytes())?;
                copy_range(f, at + 4, fr.end, &mut w)?;
            }
            None => copy_range(f, from, fr.end, &mut w)?,
        }
    }
    let file = w.into_inner().map_err(|e| e.into_error())?;
    file.sync_all()?;
    let size = file.metadata()?.len();
    Ok(JoinStats { tracks: tracks.len(), fragments: seq as usize, size })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fullbox(kind: &[u8; 4], version: u8, flags: u32, body: &[u8]) -> Vec<u8> {
        let mut b = ((version as u32) << 24 | flags).to_be_bytes().to_vec();
        b.extend_from_slice(body);
        wrap(kind, &b)
    }

    #[test]
    fn sidx_v0_and_v1() {
        let mut body = Vec::new();
        body.extend(1u32.to_be_bytes()); // reference_ID
        body.extend(1000u32.to_be_bytes()); // timescale
        body.extend(0u32.to_be_bytes()); // earliest
        body.extend(16u32.to_be_bytes()); // first_offset
        body.extend([0, 0, 0, 2]); // reserved, count
        for (size, dur) in [(5000u32, 2000u32), (6000, 1500)] {
            body.extend(size.to_be_bytes());
            body.extend(dur.to_be_bytes());
            body.extend(0x9000_0000u32.to_be_bytes());
        }
        let b = fullbox(b"sidx", 0, 0, &body);
        let s = parse_sidx(&b).unwrap();
        assert_eq!(s.timescale, 1000);
        assert_eq!(s.first_offset, 16);
        assert_eq!(s.box_size, b.len() as u64);
        assert_eq!(s.refs, [SidxRef { is_index: false, size: 5000, duration: 2000 }, SidxRef { is_index: false, size: 6000, duration: 1500 }]);
        // Version 1, followed by a partial box (the fetched range ran on).
        let mut body1 = Vec::new();
        body1.extend(1u32.to_be_bytes());
        body1.extend(90000u32.to_be_bytes());
        body1.extend(7u64.to_be_bytes());
        body1.extend(0u64.to_be_bytes());
        body1.extend([0, 0, 0, 1]);
        body1.extend((0x8000_0000u32 | 77).to_be_bytes());
        body1.extend(3u32.to_be_bytes());
        body1.extend(0u32.to_be_bytes());
        let mut b1 = fullbox(b"sidx", 1, 0, &body1);
        b1.extend([0, 0, 0, 100, b'm', b'o']);
        let s1 = parse_sidx(&b1).unwrap();
        assert_eq!((s1.earliest, s1.refs[0].is_index, s1.refs[0].size), (7, true, 77));
        assert!(parse_sidx(b"garbage!").is_err());
    }

    #[test]
    fn trun_durations_and_tfdt() {
        // tfhd with default duration 512, trun with 3 samples (no per-sample durations).
        let mut tfhd = 7u32.to_be_bytes().to_vec();
        tfhd.extend(512u32.to_be_bytes());
        let mut trun = 3u32.to_be_bytes().to_vec();
        trun.extend(0u32.to_be_bytes()); // data offset
        let traf = wrap(b"traf", &[fullbox(b"tfhd", 0, 0x8, &tfhd), fullbox(b"tfdt", 1, 0, &9000u64.to_be_bytes()), fullbox(b"trun", 0, 0x1, &trun)].concat());
        let moof = wrap(b"moof", &[fullbox(b"mfhd", 0, 0, &1u32.to_be_bytes()), traf].concat());
        let i = moof_info(&moof, 7, 0).unwrap();
        assert_eq!((i.time, i.duration), (Some(9000), 1536));
        assert!(matches!(moof_info(&moof, 8, 0), Err(MuxError::Unsupported(_))));
    }

    /// Damaged init segments, `moof`s and segment indexes: errors, never a panic or an
    /// overflow, in the box walker, the sidx / trun readers and the `moov` rewriting.
    #[test]
    fn box_readers_never_panic() {
        use crate::testutil::{Rng, mutate_bytes, no_panic};
        let fx = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/dash");
        let inits = [std::fs::read(fx.join("init-0.m4s")).unwrap(), std::fs::read(fx.join("init-1.m4s")).unwrap()];
        let segs: Vec<Vec<u8>> = ["chunk-0-001.m4s", "chunk-1-002.m4s", "chunk-1-004.m4s"].iter().map(|n| std::fs::read(fx.join(n)).unwrap()).collect();
        let good: Vec<InitInfo> = inits.iter().map(|d| init_info(d.clone()).unwrap()).collect();
        let mut rng = Rng::new(0x5eed_0007);
        for i in 0..3000 {
            let init = mutate_bytes(&mut rng, &inits[i % 2]);
            no_panic("init segment", &init, |d| {
                let _ = is_encrypted(d);
                let _ = parse_sidx(d);
                if let Ok(info) = init_info(d.clone()) {
                    let _ = patched_trak(&info, 7, 1);
                    let _ = patched_trak(&info, 1, u32::MAX);
                    let id = info.track_id;
                    let _ = header(&[info]);
                    let other = InitInfo { data: inits[(i + 1) % 2].clone(), ..init_info(inits[(i + 1) % 2].clone()).unwrap() };
                    let _ = header(&[other, init_info(d.clone()).unwrap()]);
                    let _ = id;
                }
            });
            let seg = mutate_bytes(&mut rng, &segs[i % segs.len()]);
            no_panic("media segment", &seg, |d| {
                let _ = parse_sidx(d);
                let tops = boxes(d, 0, d.len()).unwrap_or_default();
                for b in tops.iter().filter(|b| &b.kind == b"moof") {
                    for g in &good {
                        let _ = moof_info(&d[b.start..b.end], g.track_id, g.default_duration);
                        let _ = moof_info(&d[b.start..b.end], g.track_id, u32::MAX);
                    }
                }
                // A moof at the start even when the rest does not parse.
                if let Some(n) = be32(d, 0).map(|n| (n as usize).clamp(8, d.len().max(8))).filter(|n| *n <= d.len()) {
                    let _ = moof_info(&d[..n], good[0].track_id, 1024);
                }
            });
        }
        // Several truns of 2^32 - 1 samples × the largest default duration: the sum
        // saturates instead of overflowing.
        let mut tfhd = 1u32.to_be_bytes().to_vec();
        tfhd.extend(u32::MAX.to_be_bytes());
        let trun = fullbox(b"trun", 0, 0, &u32::MAX.to_be_bytes());
        let traf = wrap(b"traf", &[fullbox(b"tfhd", 0, 0x8, &tfhd), fullbox(b"tfdt", 1, 0, &(u64::MAX - 1).to_be_bytes()), trun.clone(), trun.clone(), trun].concat());
        let moof = wrap(b"moof", &[fullbox(b"mfhd", 0, 0, &1u32.to_be_bytes()), traf].concat());
        let i = moof_info(&moof, 1, 0).unwrap();
        assert_eq!((i.time, i.duration), (Some(u64::MAX - 1), u64::MAX));
    }

    #[test]
    fn wrapping_64_bit_box_size_is_refused() {
        let d = tempfile::tempdir().unwrap();
        let p = d.path().join("seg.m4s");
        // A small box, then one whose 64-bit size wraps `at + size` around to 0.
        let mut data = wrap(b"free", &[]);
        data.extend(1u32.to_be_bytes());
        data.extend(b"mdat");
        data.extend((u64::MAX - 7).to_be_bytes());
        data.extend([0u8; 8]);
        std::fs::write(&p, &data).unwrap();
        let mut f = File::open(&p).unwrap();
        let len = data.len() as u64;
        assert!(read_header(&mut f, 0, len).unwrap().is_some());
        assert!(read_header(&mut f, 8, len).is_err());
        // A 64-bit size smaller than its own header.
        let mut short = 1u32.to_be_bytes().to_vec();
        short.extend(b"mdat");
        short.extend(4u64.to_be_bytes());
        std::fs::write(&p, &short).unwrap();
        assert!(read_header(&mut File::open(&p).unwrap(), 0, short.len() as u64).is_err());
    }

    #[test]
    fn short_boxes_are_errors_not_panics() {
        // A tkhd with no room for its fields, followed by unrelated bytes.
        let trak = wrap(b"trak", &fullbox(b"tkhd", 0, 0, &[]));
        let trak_len = trak.len();
        let mut data = trak;
        data.extend([0u8; 64]);
        let none = BoxAt { kind: *b"none", start: 0, body: 0, end: 0 };
        let init = InitInfo {
            data,
            moov: none,
            trak: BoxAt { kind: *b"trak", start: 0, body: 8, end: trak_len },
            trex: None,
            track_id: 1,
            movie_timescale: 1000,
            media_timescale: 1000,
            default_duration: 0,
        };
        assert!(patched_trak(&init, 1, 1000).is_err());

        // A real init segment with a fragment whose mfhd is an empty box at the end of the moof.
        let fx = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/dash/init-0.m4s");
        let id = read_init(&fx).unwrap().track_id;
        let mut tfhd = id.to_be_bytes().to_vec();
        tfhd.extend(512u32.to_be_bytes());
        let mut trun = 1u32.to_be_bytes().to_vec();
        trun.extend(0u32.to_be_bytes());
        let traf = wrap(b"traf", &[fullbox(b"tfhd", 0, 0x8, &tfhd), fullbox(b"trun", 0, 0x1, &trun)].concat());
        let moof = wrap(b"moof", &[traf, wrap(b"mfhd", &[])].concat());
        let d = tempfile::tempdir().unwrap();
        let seg = d.path().join("seg.m4s");
        std::fs::write(&seg, [moof, wrap(b"mdat", &[0u8; 16])].concat()).unwrap();
        let r = join(&[TrackInput { init: fx, segments: vec![seg] }], &d.path().join("out.mp4"));
        assert!(matches!(r, Err(MuxError::Invalid(_))), "{r:?}");
    }
}
