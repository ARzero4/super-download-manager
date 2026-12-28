//! Built-in MPEG-TS → MP4 remuxer, so HLS downloads become `.mp4` without ffmpeg.
//!
//! Supports H.264 and H.265 video and AAC (ADTS) audio, from one TS stream or from a
//! TS video stream plus a separate audio rendition (TS or packed ADTS with ID3
//! timestamps). Anything else returns [`MuxError::Unsupported`] so the caller can fall
//! back to ffmpeg or keep the `.ts`.
//!
//! Two passes over the input keep memory flat for any file size: the first collects
//! the sample tables, then `ftyp` + `moov` are written up front (fast start) and the
//! second pass streams the samples into `mdat` at their final offsets.
//!
//! [`fmp4`] joins fragmented MP4 tracks (DASH video + audio) without re-encoding.

pub mod codec;
pub mod fmp4;
#[cfg(test)]
mod fuzz_tests;
pub mod mp4;
pub mod ts;

use codec::{AdtsHeader, Param};
use mp4::{SampleEntry, TrackBox};
use std::io::{Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use ts::{Demux, Pes, VideoCodec};

#[derive(Debug)]
pub enum MuxError {
    /// A codec or stream layout the built-in remuxer cannot carry (use ffmpeg).
    Unsupported(String),
    /// The input is not usable MPEG-TS.
    Invalid(String),
    Io(std::io::Error),
}

impl std::fmt::Display for MuxError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            MuxError::Unsupported(s) => write!(f, "unsupported codec: {s}"),
            MuxError::Invalid(s) => write!(f, "cannot remux: {s}"),
            MuxError::Io(e) => write!(f, "remux I/O error: {e}"),
        }
    }
}

impl std::error::Error for MuxError {}

impl From<std::io::Error> for MuxError {
    fn from(e: std::io::Error) -> Self {
        MuxError::Io(e)
    }
}

type Result<T> = std::result::Result<T, MuxError>;

#[derive(Debug, Clone, PartialEq)]
pub struct MuxStats {
    pub video: Option<&'static str>,
    pub audio: bool,
    pub duration_secs: f64,
    pub size: u64,
}

const TICKS: i64 = 90_000;
const WRAP: i64 = 1 << 33;
/// Jumps beyond these (90 kHz) between consecutive timestamps are discontinuities.
const MAX_FORWARD: i64 = 10 * TICKS;
const MAX_BACKWARD: i64 = TICKS;
const AAC_FRAME: i64 = 1024;
/// Target chunk length for interleaving.
const CHUNK_SECS: f64 = 0.5;

// ------------------------------------------------------------------ timestamps

/// Turns 33-bit timestamps from all tracks into one continuous 64-bit timeline:
/// unwraps the 33-bit counter and splices discontinuities (encoder restarts, ad breaks)
/// so each new period continues where the previous one ended. Tracks share periods,
/// so audio and video stay aligned across a splice.
#[derive(Default)]
struct Clock {
    /// `(raw start, offset)` of each period.
    epochs: Vec<(i64, i64)>,
}

#[derive(Default, Clone)]
struct TrackClock {
    last: Option<i64>,
    epoch: usize,
}

fn unwrap33(reference: i64, raw: u64) -> i64 {
    let r = (raw as i64) & (WRAP - 1);
    let base = reference.div_euclid(WRAP) * WRAP;
    [base - WRAP + r, base + r, base + WRAP + r].into_iter().min_by_key(|c| (c - reference).abs()).unwrap()
}

impl Clock {
    /// Map a raw timestamp; `next` is where this track expects its next sample
    /// (mapped), used to detect a jump and to place a new period.
    fn map(&mut self, tc: &mut TrackClock, raw: u64, next: Option<i64>) -> i64 {
        let reference = tc.last.or(self.epochs.first().map(|e| e.0)).unwrap_or(raw as i64);
        let ext = unwrap33(reference, raw);
        if self.epochs.is_empty() {
            self.epochs.push((ext, 0));
        }
        if let Some(last) = tc.last {
            // Compare with where the track expected to be (robust to long packed-audio
            // segments), else with its previous timestamp.
            let d = ext - next.map_or(last, |n| n - self.epochs[tc.epoch].1);
            if !(-MAX_BACKWARD..=MAX_FORWARD).contains(&d) {
                let known = (tc.epoch + 1..self.epochs.len()).find(|&i| (self.epochs[i].0 - ext).abs() < MAX_FORWARD);
                tc.epoch = known.unwrap_or_else(|| {
                    let cur = last + self.epochs[tc.epoch].1;
                    let target = next.unwrap_or(cur + TICKS / 30).max(cur + 1);
                    self.epochs.push((ext, target - ext));
                    self.epochs.len() - 1
                });
            }
        }
        tc.last = Some(ext);
        ext + self.epochs[tc.epoch].1
    }

    fn origin(&self) -> i64 {
        self.epochs.first().map_or(0, |e| e.0)
    }
}

// ------------------------------------------------------------------ framing

enum Frame {
    Video { data: Vec<u8>, dts: i64, pts: i64, key: bool },
    Audio { data: Vec<u8>, hint: Option<i64>, hdr: AdtsHeader },
}

struct PendingAu {
    data: Vec<u8>,
    dts: i64,
    pts: i64,
    key: bool,
}

/// Turns PES packets into MP4 samples: Annex-B → length-prefixed access units,
/// ADTS → raw AAC frames. Deterministic, so both passes see identical samples.
#[derive(Default)]
struct Framer {
    clock: Clock,
    vclock: TrackClock,
    aclock: TrackClock,
    codec: Option<VideoCodec>,
    pending: Option<PendingAu>,
    last_dts: [Option<i64>; 2],
    /// Parameter sets from the first access unit carrying an SPS.
    vps: Vec<Vec<u8>>,
    sps: Vec<Vec<u8>>,
    pps: Vec<Vec<u8>>,
    carry: Vec<u8>,
    /// Expected 90 kHz time of the next audio frame.
    audio_next: Option<i64>,
    audio_rate: Option<u32>,
}

type Sink<'a> = &'a mut dyn FnMut(Frame) -> Result<()>;

impl Framer {
    fn video(&mut self, codec: VideoCodec, pes: Pes, out: Sink) -> Result<()> {
        self.codec = Some(codec);
        let Some(pts_raw) = pes.pts else {
            // A continuation of the previous access unit.
            if let Some(mut p) = self.pending.take() {
                let (_, key) = self.convert(codec, &pes.data, &mut p.data);
                p.key |= key;
                self.pending = Some(p);
            }
            return Ok(());
        };
        self.flush_video(out)?;
        let dts_raw = pes.dts.unwrap_or(pts_raw);
        let next = match self.last_dts {
            [Some(a), Some(b)] => Some(b + (b - a).clamp(1, TICKS)),
            [_, Some(b)] => Some(b + TICKS / 30),
            _ => None,
        };
        let dts = self.clock.map(&mut self.vclock, dts_raw, next);
        let pts = dts + (unwrap33(dts_raw as i64, pts_raw) - dts_raw as i64);
        self.last_dts = [self.last_dts[1], Some(dts)];
        let mut data = Vec::with_capacity(pes.data.len() + 16);
        let (_, key) = self.convert(codec, &pes.data, &mut data);
        self.pending = Some(PendingAu { data, dts, pts, key });
        Ok(())
    }

    /// Append the NAL units of `annexb` to `out` with 4-byte length prefixes.
    /// Access-unit delimiters are dropped. The parameter sets of the first access unit
    /// that has an SPS go into the sample description; H.264 keeps them in-band too
    /// (as ffmpeg does), H.265 (`hvc1`) drops in-band copies identical to them.
    /// Changed parameter sets always stay in-band. Returns (bytes added, keyframe).
    fn convert(&mut self, codec: VideoCodec, annexb: &[u8], out: &mut Vec<u8>) -> (usize, bool) {
        let before = out.len();
        let mut key = false;
        let nals = codec::nal_units(annexb);
        let collect = self.sps.is_empty() && nals.iter().any(|n| codec::param_kind(codec, codec::nal_type(codec, n)) == Some(Param::Sps));
        for nal in nals {
            let t = codec::nal_type(codec, nal);
            if codec::is_aud(codec, t) {
                continue;
            }
            if let Some(kind) = codec::param_kind(codec, t) {
                let list = match kind {
                    Param::Vps => &mut self.vps,
                    Param::Sps => &mut self.sps,
                    Param::Pps => &mut self.pps,
                };
                let known = list.iter().any(|x| x == nal);
                if collect && !known {
                    list.push(nal.to_vec());
                }
                if codec == VideoCodec::H265 && (known || collect) {
                    continue;
                }
            }
            key |= codec::is_key_nal(codec, nal);
            out.extend((nal.len() as u32).to_be_bytes());
            out.extend_from_slice(nal);
        }
        (out.len() - before, key)
    }

    fn flush_video(&mut self, out: Sink) -> Result<()> {
        if let Some(p) = self.pending.take()
            && !p.data.is_empty()
        {
            out(Frame::Video { data: p.data, dts: p.dts, pts: p.pts, key: p.key })?;
        }
        Ok(())
    }

    /// ADTS bytes from a PES packet (or a packed-audio segment); `pts` is the time of
    /// the first frame that starts in `data`.
    fn audio(&mut self, pts: Option<u64>, data: &[u8], out: Sink) -> Result<()> {
        let hint = pts.map(|p| self.clock.map(&mut self.aclock, p, self.audio_next));
        let start = self.carry.len();
        self.carry.extend_from_slice(data);
        let mut i = 0;
        let mut hint_used = false;
        while self.carry.len() - i >= 7 {
            let Some(h) = codec::parse_adts(&self.carry[i..]) else {
                i += 1;
                continue;
            };
            if self.carry.len() - i < h.frame_len {
                break;
            }
            if h.raw_blocks != 0 {
                return Err(MuxError::Unsupported("AAC with several raw blocks per ADTS frame".into()));
            }
            if h.channels == 0 {
                return Err(MuxError::Unsupported("AAC with an in-band channel layout (PCE)".into()));
            }
            if *self.audio_rate.get_or_insert(h.sample_rate()) != h.sample_rate() {
                return Err(MuxError::Unsupported("AAC sample rate changes mid-stream".into()));
            }
            let frame_hint = if !hint_used && i >= start {
                hint_used = true;
                hint
            } else {
                None
            };
            let ticks = AAC_FRAME * TICKS / h.sample_rate() as i64;
            let at = frame_hint.or(self.audio_next).unwrap_or_else(|| self.clock.origin());
            self.audio_next = Some(at + ticks);
            let body = self.carry[i + h.header_len..i + h.frame_len].to_vec();
            out(Frame::Audio { data: body, hint: frame_hint, hdr: h })?;
            i += h.frame_len;
        }
        self.carry.drain(..i);
        Ok(())
    }
}

// ------------------------------------------------------------------ inputs

#[derive(Clone, Copy, PartialEq, Eq)]
enum AudioFormat {
    Ts,
    Packed,
}

fn audio_format(first: &Path) -> Result<AudioFormat> {
    let mut head = [0u8; 16];
    let n = std::io::Read::read(&mut std::fs::File::open(first)?, &mut head)?;
    let head = &head[..n];
    if head.first() == Some(&0x47) {
        Ok(AudioFormat::Ts)
    } else if head.starts_with(b"ID3") || codec::parse_adts(head).is_some() {
        Ok(AudioFormat::Packed)
    } else {
        Err(MuxError::Unsupported("audio rendition is neither MPEG-TS nor ADTS".into()))
    }
}

struct Inputs<'a> {
    video: &'a [PathBuf],
    audio: Option<(&'a [PathBuf], AudioFormat)>,
}

fn ts_pass(files: &[PathBuf], d: &mut Demux, on_pes: &mut dyn FnMut(Pes) -> Result<()>) -> Result<()> {
    for f in files {
        ts::for_each_packet(f, &mut |p| d.packet(p, on_pes))?;
    }
    d.finish(on_pes)
}

/// One full demux pass over all inputs. Returns the framer (parameter sets, codec).
fn demux(inputs: &Inputs, out: Sink) -> Result<Framer> {
    let mut fr = Framer::default();
    let mut d = Demux::new(inputs.audio.is_none());
    ts_pass(inputs.video, &mut d, &mut |pes| {
        if pes.audio {
            fr.audio(pes.pts, &pes.data, out)
        } else if let Some(c) = pes.codec {
            fr.video(c, pes, out)
        } else {
            Ok(())
        }
    })?;
    fr.flush_video(out)?;
    if d.cc_errors > 0 {
        tracing::debug!(errors = d.cc_errors, "MPEG-TS continuity errors while remuxing");
    }

    if let Some((files, format)) = inputs.audio {
        fr.carry.clear();
        match format {
            AudioFormat::Ts => {
                let mut d = Demux::new(true);
                ts_pass(files, &mut d, &mut |pes| if pes.audio { fr.audio(pes.pts, &pes.data, out) } else { Ok(()) })?;
            }
            AudioFormat::Packed => {
                for f in files {
                    let data = std::fs::read(f)?;
                    let mut body = &data[..];
                    let mut pts = None;
                    while let Some(n) = codec::id3_len(body) {
                        pts = pts.or_else(|| codec::id3_timestamp(&body[..n.min(body.len())]));
                        body = body.get(n..).unwrap_or(&[]);
                    }
                    fr.audio(pts, body, out)?;
                }
            }
        }
    }
    Ok(fr)
}

// ------------------------------------------------------------------ pass 1: tables

/// `v * num / den`, rounded to nearest.
fn rescale(v: i64, num: i64, den: i64) -> i64 {
    let x = v as i128 * num as i128;
    let d = den as i128;
    (x + d / 2).div_euclid(d) as i64
}

#[derive(Default)]
struct VideoTable {
    dts: Vec<i64>,
    pts: Vec<i64>,
    sizes: Vec<u32>,
    keys: Vec<bool>,
}

#[derive(Default)]
struct AudioTable {
    hdr: Option<AdtsHeader>,
    /// Per raw frame: kept or dropped (overlapping a splice).
    kept: Vec<bool>,
    sizes: Vec<u32>,
    durations: Vec<u32>,
    /// 90 kHz time of the first kept frame.
    start: i64,
    expected: Option<i64>,
    prev_src: Option<i64>,
}

impl AudioTable {
    /// Place a frame on the audio timeline (in samples), snapping jitter, filling gaps
    /// by stretching the previous frame and dropping overlapped frames.
    fn push(&mut self, hint: Option<i64>, hdr: AdtsHeader, size: u32, origin: i64) {
        let rate = hdr.sample_rate() as i64;
        self.hdr.get_or_insert(hdr);
        let src = match (hint, self.prev_src) {
            (Some(h), _) => rescale(h, rate, TICKS),
            (None, Some(p)) => p + AAC_FRAME,
            (None, None) => rescale(origin, rate, TICKS),
        };
        self.prev_src = Some(src);
        let expected = match self.expected {
            None => {
                self.start = rescale(src, TICKS, rate);
                src
            }
            Some(e) if src < e - AAC_FRAME / 2 => {
                self.kept.push(false);
                return;
            }
            Some(e) if src > e + AAC_FRAME / 2 => {
                if let Some(d) = self.durations.last_mut() {
                    *d = (*d as i64 + src - e).min(u32::MAX as i64) as u32;
                }
                src
            }
            Some(e) => e,
        };
        self.kept.push(true);
        self.sizes.push(size);
        self.durations.push(AAC_FRAME as u32);
        self.expected = Some(expected + AAC_FRAME);
    }
}

struct Plan {
    tracks: Vec<TrackBox>,
    /// Kept flags of raw audio frames, for pass 2.
    audio_kept: Vec<bool>,
    /// Track index in `tracks` for video / audio.
    video_idx: Option<usize>,
    audio_idx: Option<usize>,
    head: Vec<u8>,
    payload: u64,
    duration_secs: f64,
    video_name: Option<&'static str>,
}

fn plan(inputs: &Inputs, force_64bit: bool) -> Result<Plan> {
    let mut v = VideoTable::default();
    let mut a = AudioTable::default();
    let mut origin = 0i64;
    let mut origin_set = false;
    let fr = demux(inputs, &mut |f| {
        match f {
            Frame::Video { data, dts, pts, key } => {
                if !origin_set {
                    origin = dts;
                    origin_set = true;
                }
                v.dts.push(dts);
                v.pts.push(pts);
                v.sizes.push(u32::try_from(data.len()).map_err(|_| MuxError::Invalid("oversized video frame".into()))?);
                v.keys.push(key);
            }
            Frame::Audio { data, hint, hdr } => a.push(hint, hdr, data.len() as u32, origin),
        }
        Ok(())
    })?;

    let mut tracks = Vec::new();
    let mut video_idx = None;
    let mut video_name = None;
    let mut starts: Vec<i64> = Vec::new();

    if !v.dts.is_empty() {
        let codec = fr.codec.ok_or_else(|| MuxError::Invalid("video without codec".into()))?;
        let sps = fr.sps.first().ok_or_else(|| MuxError::Invalid("no sequence parameter set in the video".into()))?;
        let bad_sps = || MuxError::Invalid("unreadable sequence parameter set".into());
        let (entry, name) = match codec {
            VideoCodec::H264 => {
                let info = codec::parse_h264_sps(sps).ok_or_else(bad_sps)?;
                if fr.pps.is_empty() {
                    return Err(MuxError::Invalid("no picture parameter set in the video".into()));
                }
                let config = codec::avcc(&fr.sps, &fr.pps, &info);
                (SampleEntry::Avc { config, width: info.width as u16, height: info.height as u16, sar: info.sar }, "h264")
            }
            VideoCodec::H265 => {
                let info = codec::parse_h265_sps(sps).ok_or_else(bad_sps)?;
                let config = codec::hvcc(&fr.vps, &fr.sps, &fr.pps, &info).ok_or_else(bad_sps)?;
                (SampleEntry::Hevc { config, width: info.width as u16, height: info.height as u16, sar: info.sar }, "hevc")
            }
        };
        // Strictly increasing decode times.
        for i in 1..v.dts.len() {
            if v.dts[i] <= v.dts[i - 1] {
                v.dts[i] = v.dts[i - 1] + 1;
            }
        }
        let n = v.dts.len();
        let mut durations: Vec<u32> = (0..n.saturating_sub(1)).map(|i| (v.dts[i + 1] - v.dts[i]).min(u32::MAX as i64) as u32).collect();
        // The last frame lasts as long as the one before it.
        durations.push(durations.last().copied().unwrap_or(3000));
        let cts: Vec<i32> = (0..n).map(|i| (v.pts[i] - v.dts[i]).clamp(i32::MIN as i64, i32::MAX as i64) as i32).collect();
        let min_pts = v.pts.iter().copied().min().unwrap();
        let end = (0..n).map(|i| v.dts[i] + cts[i] as i64 + durations[i] as i64).max().unwrap();
        let sync = if v.keys.iter().all(|k| *k) {
            None
        } else {
            Some(v.keys.iter().enumerate().filter(|(_, k)| **k).map(|(i, _)| i as u32 + 1).collect())
        };
        starts.push(min_pts);
        video_idx = Some(tracks.len());
        video_name = Some(name);
        tracks.push(TrackBox {
            id: 1,
            timescale: TICKS as u32,
            entry,
            durations,
            cts,
            sizes: v.sizes,
            sync,
            chunks: Vec::new(),
            chunk_offsets: Vec::new(),
            empty_edit: 0,
            media_time: (min_pts - v.dts[0]).max(0),
            presented: (end - min_pts).max(0) as u64,
        });
    }

    let mut audio_idx = None;
    if let Some(hdr) = a.hdr
        && !a.sizes.is_empty()
    {
        let rate = hdr.sample_rate();
        let total: u64 = a.sizes.iter().map(|s| *s as u64).sum();
        let dur: u64 = a.durations.iter().map(|d| *d as u64).sum();
        let avg = (total * 8 * rate as u64 / dur.max(1)) as u32;
        starts.push(a.start);
        audio_idx = Some(tracks.len());
        tracks.push(TrackBox {
            id: tracks.len() as u32 + 1,
            timescale: rate,
            entry: SampleEntry::Aac {
                asc: hdr.asc(),
                channels: hdr.channels as u16,
                sample_rate: rate,
                max_bitrate: avg,
                avg_bitrate: avg,
                buffer_size: a.sizes.iter().copied().max().unwrap_or(0),
            },
            presented: dur,
            durations: a.durations,
            cts: Vec::new(),
            sizes: a.sizes,
            sync: None,
            chunks: Vec::new(),
            chunk_offsets: Vec::new(),
            empty_edit: 0,
            media_time: 0,
        });
    }
    if tracks.is_empty() {
        return Err(MuxError::Invalid("no H.264/H.265 video or AAC audio found".into()));
    }

    // A/V alignment: whichever track presents later starts with an empty edit.
    let t0 = starts.iter().copied().min().unwrap();
    for (t, s) in tracks.iter_mut().zip(&starts) {
        t.empty_edit = rescale(s - t0, mp4::MOVIE_TIMESCALE as i64, TICKS) as u64;
    }

    // Interleave chunks of about CHUNK_SECS by start time.
    let mut order: Vec<(f64, usize, usize)> = Vec::new();
    for (ti, t) in tracks.iter_mut().enumerate() {
        let start_s = (starts[ti] - t0) as f64 / TICKS as f64;
        let limit = (CHUNK_SECS * t.timescale as f64) as u64;
        let (mut first, mut acc, mut at) = (0u32, 0u64, 0u64);
        for (i, d) in t.durations.iter().enumerate() {
            if acc >= limit && i as u32 > first {
                order.push((start_s + (at - acc) as f64 / t.timescale as f64, ti, t.chunks.len()));
                t.chunks.push((first, i as u32 - first));
                first = i as u32;
                acc = 0;
            }
            acc += *d as u64;
            at += *d as u64;
        }
        order.push((start_s + (at - acc) as f64 / t.timescale as f64, ti, t.chunks.len()));
        t.chunks.push((first, t.sizes.len() as u32 - first));
    }
    order.sort_by(|x, y| x.0.total_cmp(&y.0).then(x.1.cmp(&y.1)));

    let chunk_bytes = |t: &TrackBox, c: usize| -> u64 {
        let (f, n) = t.chunks[c];
        t.sizes[f as usize..(f + n) as usize].iter().map(|s| *s as u64).sum()
    };
    let payload: u64 = order.iter().map(|(_, ti, c)| chunk_bytes(&tracks[*ti], *c)).sum();
    for t in &mut tracks {
        t.chunk_offsets = vec![0; t.chunks.len()];
    }
    let ftyp = mp4::ftyp(video_idx.map(|i| &tracks[i].entry));
    let mdat = mp4::mdat_header(payload, force_64bit);
    let probe = mp4::moov(&tracks, false).len() as u64;
    let co64 = force_64bit || ftyp.len() as u64 + probe + mdat.len() as u64 + payload > u32::MAX as u64;
    let moov_len = mp4::moov(&tracks, co64).len() as u64;
    let mut off = ftyp.len() as u64 + moov_len + mdat.len() as u64;
    for (_, ti, c) in &order {
        let b = chunk_bytes(&tracks[*ti], *c);
        tracks[*ti].chunk_offsets[*c] = off;
        off += b;
    }
    let moov = mp4::moov(&tracks, co64);
    debug_assert_eq!(moov.len() as u64, moov_len);
    let duration_secs = tracks.iter().map(|t| t.movie_duration()).max().unwrap_or(0) as f64 / mp4::MOVIE_TIMESCALE as f64;
    let mut head = ftyp;
    head.extend(moov);
    head.extend(mdat);
    Ok(Plan { tracks, audio_kept: a.kept, video_idx, audio_idx, head, payload, duration_secs, video_name })
}

// ------------------------------------------------------------------ pass 2: data

struct ChunkWriter {
    chunk: usize,
    left: u32,
    sample: usize,
    buf: Vec<u8>,
}

impl ChunkWriter {
    fn new(t: &TrackBox) -> Self {
        ChunkWriter { chunk: 0, left: t.chunks.first().map_or(0, |c| c.1), sample: 0, buf: Vec::new() }
    }

    fn push(&mut self, t: &TrackBox, data: &[u8], f: &mut std::fs::File) -> Result<()> {
        let mismatch = || MuxError::Invalid("input changed between remux passes".into());
        if self.sample >= t.sizes.len() || t.sizes[self.sample] as usize != data.len() {
            return Err(mismatch());
        }
        self.buf.extend_from_slice(data);
        self.sample += 1;
        self.left -= 1;
        while self.left == 0 && self.chunk < t.chunks.len() {
            f.seek(SeekFrom::Start(t.chunk_offsets[self.chunk]))?;
            f.write_all(&self.buf)?;
            self.buf.clear();
            self.chunk += 1;
            self.left = t.chunks.get(self.chunk).map_or(0, |c| c.1);
            if self.chunk == t.chunks.len() {
                break;
            }
        }
        Ok(())
    }

    fn done(&self, t: &TrackBox) -> bool {
        self.sample == t.sizes.len() && self.chunk == t.chunks.len()
    }
}

/// Remux MPEG-TS `video` segments (in order), plus an optional separate audio
/// rendition (`audio` segments: MPEG-TS or packed ADTS), into a progressive MP4 at `out`.
/// `out` is removed again on failure.
pub fn remux(video: &[PathBuf], audio: Option<&[PathBuf]>, out: &Path) -> Result<MuxStats> {
    remux_with(video, audio, out, false)
}

/// [`remux`] with the > 4 GB layout (`co64`, 64-bit `mdat` size) forced on, so tests
/// can check it without writing 4 GB.
#[doc(hidden)]
pub fn remux_with(video: &[PathBuf], audio: Option<&[PathBuf]>, out: &Path, force_64bit: bool) -> Result<MuxStats> {
    let r = remux_inner(video, audio, out, force_64bit);
    if r.is_err() {
        let _ = std::fs::remove_file(out);
    }
    r
}

fn remux_inner(video: &[PathBuf], audio: Option<&[PathBuf]>, out: &Path, force_64bit: bool) -> Result<MuxStats> {
    let audio = match audio {
        Some(files) if !files.is_empty() => Some((files, audio_format(&files[0])?)),
        _ => None,
    };
    let inputs = Inputs { video, audio };
    let plan = plan(&inputs, force_64bit)?;

    let mut f = std::fs::File::create(out)?;
    f.write_all(&plan.head)?;
    f.set_len(plan.head.len() as u64 + plan.payload)?;
    let mut vw = plan.video_idx.map(|i| ChunkWriter::new(&plan.tracks[i]));
    let mut aw = plan.audio_idx.map(|i| ChunkWriter::new(&plan.tracks[i]));
    let mut raw_audio = 0usize;
    demux(&inputs, &mut |fr| {
        match fr {
            Frame::Video { data, .. } => {
                if let (Some(w), Some(i)) = (&mut vw, plan.video_idx) {
                    w.push(&plan.tracks[i], &data, &mut f)?;
                }
            }
            Frame::Audio { data, .. } => {
                let keep = plan.audio_kept.get(raw_audio).copied().unwrap_or(false);
                raw_audio += 1;
                if keep && let (Some(w), Some(i)) = (&mut aw, plan.audio_idx) {
                    w.push(&plan.tracks[i], &data, &mut f)?;
                }
            }
        }
        Ok(())
    })?;
    let complete = |w: &Option<ChunkWriter>, i: Option<usize>| match (w, i) {
        (Some(w), Some(i)) => w.done(&plan.tracks[i]),
        _ => true,
    };
    if !complete(&vw, plan.video_idx) || !complete(&aw, plan.audio_idx) {
        return Err(MuxError::Invalid("input changed between remux passes".into()));
    }
    f.sync_all()?;
    let size = f.metadata()?.len();
    Ok(MuxStats { video: plan.video_name, audio: plan.audio_idx.is_some(), duration_secs: plan.duration_secs, size })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unwrap_33_bit() {
        let near_end = WRAP - 1000;
        assert_eq!(unwrap33(near_end, 500), WRAP + 500);
        assert_eq!(unwrap33(WRAP + 500, (WRAP - 1000) as u64), WRAP - 1000);
        assert_eq!(unwrap33(0, 90_000), 90_000);
    }

    #[test]
    fn clock_wraps_and_splices() {
        let mut c = Clock::default();
        let (mut v, mut a) = (TrackClock::default(), TrackClock::default());
        let base = (WRAP - 3000) as u64;
        assert_eq!(c.map(&mut v, base, None), base as i64);
        assert_eq!(c.map(&mut a, base + 100, None), base as i64 + 100);
        // Wrap: continuous.
        assert_eq!(c.map(&mut v, 0, None), WRAP);
        assert_eq!(c.map(&mut v, 3000, None), WRAP + 3000);
        // A small step back is jitter, not a splice.
        assert_eq!(c.map(&mut a, 2900, None), WRAP + 2900);
        // Discontinuity: video jumps to 100 s, spliced at its expected next time.
        let s = c.map(&mut v, 100 * 90_000, Some(WRAP + 6000));
        assert_eq!(s, WRAP + 6000);
        // Audio joins the same period: same offset, alignment kept.
        assert_eq!(c.map(&mut a, 100 * 90_000 + 100, None), WRAP + 6100);
        assert_eq!(c.epochs.len(), 2);
        // 12 s between packed-audio segment timestamps is fine when it was expected.
        let mut p = TrackClock::default();
        let t = c.map(&mut p, 100 * 90_000 + 200, None);
        assert_eq!(c.map(&mut p, 112 * 90_000 + 200, Some(t + 12 * 90_000)), t + 12 * 90_000);
        assert_eq!(c.epochs.len(), 2);
    }

    #[test]
    fn audio_timeline_snaps_fills_and_drops() {
        let hdr = codec::parse_adts(&[0xff, 0xf1, 0x50, 0x80, 0x2e, 0x7f, 0xfc]).unwrap(); // 44.1 kHz
        let mut t = AudioTable::default();
        let tick = |samples: i64| samples * TICKS / 44100;
        t.push(Some(tick(44100)), hdr, 10, 0);
        t.push(None, hdr, 10, 0);
        t.push(Some(tick(44100 + 2048) + 3), hdr, 10, 0); // jitter: snapped
        t.push(Some(tick(44100 + 3072 + 4096)), hdr, 10, 0); // 4096-sample gap
        t.push(Some(tick(44100 + 3072 + 4096)), hdr, 10, 0); // overlap: dropped
        t.push(None, hdr, 10, 0); // follows the dropped one's source time, kept
        assert_eq!(t.kept, vec![true, true, true, true, false, true]);
        assert_eq!(t.durations, vec![1024, 1024, 1024 + 4096, 1024, 1024]);
        assert_eq!(t.start, TICKS);
    }
}
