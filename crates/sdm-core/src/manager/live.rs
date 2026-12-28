//! Live data for the details pane (UI redesign R4): a speed chart per download and for all
//! of them, the connection table, the request/response headers and a short event log.
//!
//! Everything is in memory and bounded. The only standing cost is one pass over the
//! running downloads per second to take a speed sample; connection rates, headers and the
//! rest are worked out only when a client asks.

use super::{DownloadId, Entry, Manager, ManagerError, Result, host_of, now_ms};
use parking_lot::Mutex;
use sdm_proto::Segment;
use sdm_proto::live::{
    ConnState, Connection, HeadersInfo, LOG_ENTRIES, LogEntry, LogKind, SPEED_SAMPLES, SpeedHistory, TOTAL_SPEED_SAMPLES,
};
use std::collections::{HashMap, VecDeque};
use std::path::Path;
use std::time::{Duration, Instant};

/// One speed sample per second.
const INTERVAL_MS: i64 = 1000;
/// Rates over a shorter span than this are mostly noise: reuse the previous ones.
const MIN_RATE_SPAN: Duration = Duration::from_millis(250);
/// Forget a download's connection snapshot once nobody has asked for this long.
const SNAPSHOT_TTL: Duration = Duration::from_secs(30);

/// A bounded first-in, first-out buffer: pushing onto a full ring drops the oldest item.
/// Allocates nothing until the first push.
#[derive(Debug, Clone)]
pub(super) struct Ring<T> {
    items: VecDeque<T>,
    cap: usize,
}

impl<T> Ring<T> {
    pub(super) fn new(cap: usize) -> Self {
        Self { items: VecDeque::new(), cap: cap.max(1) }
    }

    pub(super) fn push(&mut self, v: T) {
        if self.items.len() == self.cap {
            self.items.pop_front();
        }
        self.items.push_back(v);
    }

    pub(super) fn len(&self) -> usize {
        self.items.len()
    }

    pub(super) fn is_empty(&self) -> bool {
        self.items.is_empty()
    }

    pub(super) fn iter(&self) -> impl Iterator<Item = &T> {
        self.items.iter()
    }

    /// Empty it and give the memory back.
    pub(super) fn clear(&mut self) {
        self.items = VecDeque::new();
    }
}

/// Bytes/s once per second (u32 saturates at 4 GB/s, half the memory of u64).
#[derive(Debug, Clone)]
pub(super) struct SpeedRing {
    samples: Ring<u32>,
    /// Unix ms of the last sample.
    last_ms: Option<i64>,
}

impl SpeedRing {
    pub(super) fn new(cap: usize) -> Self {
        Self { samples: Ring::new(cap), last_ms: None }
    }

    fn cap(&self) -> i64 {
        self.samples.cap as i64
    }

    /// Record `bps` at `now`. Whole seconds missed since the last sample (the download was
    /// stopped) become zeros, so the chart keeps a true time axis.
    pub(super) fn push(&mut self, now: i64, bps: f64) {
        if let Some(last) = self.last_ms {
            let missed = ((now - last) / INTERVAL_MS - 1).clamp(0, self.cap());
            for _ in 0..missed {
                self.samples.push(0);
            }
        }
        self.samples.push(bps.clamp(0.0, f64::from(u32::MAX)) as u32);
        self.last_ms = Some(now);
    }

    /// The chart as of `now`: the time since the last sample reads as zeros.
    pub(super) fn history(&self, now: i64) -> SpeedHistory {
        let Some(last) = self.last_ms else {
            return SpeedHistory { interval_ms: INTERVAL_MS as u32, end_ms: now, samples: Vec::new() };
        };
        let idle = ((now - last) / INTERVAL_MS).clamp(0, self.cap()) as usize;
        let keep = self.samples.cap - idle;
        let skip = self.samples.len().saturating_sub(keep);
        let samples = self.samples.iter().skip(skip).map(|&s| u64::from(s)).chain(std::iter::repeat_n(0, idle)).collect();
        SpeedHistory { interval_ms: INTERVAL_MS as u32, end_ms: last + idle as i64 * INTERVAL_MS, samples }
    }

    /// Every sample is older than the window: nothing left worth keeping.
    pub(super) fn stale(&self, now: i64) -> bool {
        self.last_ms.is_none_or(|l| now - l >= self.cap() * INTERVAL_MS)
    }

    pub(super) fn is_empty(&self) -> bool {
        self.samples.is_empty()
    }

    pub(super) fn clear(&mut self) {
        self.samples.clear();
        self.last_ms = None;
    }
}

/// A download's chart and log.
#[derive(Debug)]
pub(super) struct EntryLive {
    pub(super) speed: SpeedRing,
    pub(super) log: Ring<LogEntry>,
    /// "Connected" is logged once per run.
    pub(super) connected: bool,
    /// Unix ms this run started.
    pub(super) started_at: i64,
    /// Connection retries already logged this run, and when the last line was written
    /// (retries are summed into one line every 15 s at most, so they can't flood the log).
    pub(super) retries_logged: u64,
    pub(super) retry_logged_at: Option<std::time::Instant>,
}

impl Default for EntryLive {
    fn default() -> Self {
        Self {
            speed: SpeedRing::new(SPEED_SAMPLES),
            log: Ring::new(LOG_ENTRIES),
            connected: false,
            started_at: 0,
            retries_logged: 0,
            retry_logged_at: None,
        }
    }
}

/// The log line for connection errors the download recovered from since the last one,
/// or `None` while it's too soon (one line per 15 s at most) or there is nothing new.
pub(super) fn retry_note(live: &mut EntryLive, retries: u64, last_error: Option<&str>, now: std::time::Instant) -> Option<String> {
    let new = retries.saturating_sub(live.retries_logged);
    if new == 0 || live.retry_logged_at.is_some_and(|t| now.duration_since(t) < std::time::Duration::from_secs(15)) {
        return None;
    }
    live.retries_logged = retries;
    live.retry_logged_at = Some(now);
    let why = last_error.unwrap_or("connection error");
    Some(if new == 1 {
        format!("A connection failed and was retried: {why}")
    } else {
        format!("{new} connection errors, retried (last: {why})")
    })
}

/// When a download's connections were last read, and (start, done, rate) of each.
type Snapshot = (Instant, Vec<(u64, u64, u64)>);

/// Manager-wide live state.
pub(super) struct LiveState {
    /// Unix ms of the last sampling pass.
    last_sample: Mutex<i64>,
    total: Mutex<SpeedRing>,
    /// Per download: when its connections were last read, and what they were.
    snapshots: Mutex<HashMap<DownloadId, Snapshot>>,
    /// Free space of the download folder for the status bar: (when, folder, bytes).
    pub(super) free_space: Mutex<Option<(Instant, String, Option<u64>)>>,
    /// What the alternative-speed schedule wanted at the last check (None: schedule off).
    pub(super) alt_scheduled: Mutex<Option<bool>>,
}

impl Default for LiveState {
    fn default() -> Self {
        Self {
            last_sample: Mutex::new(0),
            total: Mutex::new(SpeedRing::new(TOTAL_SPEED_SAMPLES)),
            snapshots: Mutex::new(HashMap::new()),
            free_space: Mutex::new(None),
            alt_scheduled: Mutex::new(None),
        }
    }
}

impl Entry {
    /// Add a line to this download's log.
    pub(super) fn note(&mut self, kind: LogKind, message: impl Into<String>, error: bool) {
        self.live.log.push(LogEntry { at: now_ms(), kind, message: message.into(), error });
    }
}

/// "12.4 MB" (1024-based, like the rest of SDM).
pub(super) fn size_text(b: u64) -> String {
    const UNITS: [&str; 5] = ["bytes", "KB", "MB", "GB", "TB"];
    let mut v = b as f64;
    let mut u = 0;
    while v >= 1024.0 && u < UNITS.len() - 1 {
        v /= 1024.0;
        u += 1;
    }
    if u == 0 { format!("{b} bytes") } else { format!("{v:.1} {}", UNITS[u]) }
}

/// The log line for the first progress of a run: what the server said.
pub(super) fn connected_text(info: &sdm_proto::DownloadInfo, p: &sdm_engine::Progress) -> String {
    let size = p.total.map(size_text).unwrap_or_else(|| "size unknown".into());
    match info.kind.as_str() {
        "torrent" => format!("Downloading from the swarm: {size}"),
        "http" => {
            let resume = if p.resumable { "can resume" } else { "can't resume" };
            format!("Connected to {}: {size}, {resume}", host_of(&info.url))
        }
        _ => format!("Downloading: {size}"),
    }
}

/// "3:07" or "1:02:03".
pub(super) fn duration_text(ms: i64) -> String {
    let s = (ms / 1000).max(0);
    if s >= 3600 { format!("{}:{:02}:{:02}", s / 3600, s / 60 % 60, s % 60) } else { format!("{}:{:02}", s / 60, s % 60) }
}

/// Bytes/s of each segment since `prev` (start, done, rate) was taken `secs` ago, matched
/// by start offset: a split keeps the start of the part it was cut from. A new segment
/// reads 0 until the next call. Over a very short span the previous rates are kept.
fn segment_rates(prev: &[(u64, u64, u64)], segs: &[Segment], secs: f64, fresh: bool) -> Vec<u64> {
    segs.iter()
        .map(|s| {
            let Some(&(_, done, rate)) = prev.iter().find(|p| p.0 == s.start) else { return 0 };
            if !fresh {
                rate
            } else if s.done >= done && secs > 0.0 {
                ((s.done - done) as f64 / secs).round() as u64
            } else {
                0
            }
        })
        .collect()
}

fn conn_state(s: &Segment) -> ConnState {
    if s.done >= s.end {
        ConnState::Done
    } else if s.active {
        ConnState::Active
    } else {
        ConnState::Waiting
    }
}

/// What the server said, as kept in a resume state file.
fn response_headers(s: &sdm_engine::SavedState) -> Vec<(String, String)> {
    let mut h = Vec::new();
    let mut put = |k: &str, v: Option<String>| {
        if let Some(v) = v.filter(|v| !v.is_empty()) {
            h.push((k.to_string(), v));
        }
    };
    put("Content-Length", s.total.map(|t| t.to_string()));
    put("Content-Type", s.content_type.clone());
    put("Accept-Ranges", Some(if s.splittable { "bytes" } else { "none" }.to_string()));
    put("ETag", s.etag.clone());
    put("Last-Modified", s.last_modified.clone());
    put("Repr-Digest", s.digest.clone());
    h
}

impl Manager {
    /// Called by the progress ticker: once a second, sample every running download's speed
    /// and the total; free the charts of downloads that have been stopped for the whole window.
    pub(super) fn sample_speeds(&self) {
        let now = now_ms();
        {
            let mut last = self.live.last_sample.lock();
            if now - *last < INTERVAL_MS {
                return;
            }
            *last = now;
        }
        let mut total = 0.0;
        for e in self.entries.lock().values_mut() {
            if e.run.is_some() {
                total += e.rec.info.speed;
                e.live.speed.push(now, e.rec.info.speed);
            } else if !e.live.speed.is_empty() && e.live.speed.stale(now) {
                e.live.speed.clear();
            }
        }
        self.live.total.lock().push(now, total);
    }

    /// A download's speed chart (`id`), or all downloads together (None). A History entry
    /// has an empty one.
    pub fn speed_history(&self, id: Option<DownloadId>) -> Result<SpeedHistory> {
        let now = now_ms();
        let Some(id) = id else { return Ok(self.live.total.lock().history(now)) };
        if let Some(h) = self.entries.lock().get(&id).filter(|e| !e.removed).map(|e| e.live.speed.history(now)) {
            return Ok(h);
        }
        self.get(id)?;
        Ok(SpeedHistory { interval_ms: INTERVAL_MS as u32, end_ms: now, samples: Vec::new() })
    }

    /// A download's log, oldest first (empty for History entries: it isn't kept on disk).
    pub fn log(&self, id: DownloadId) -> Result<Vec<LogEntry>> {
        if let Some(l) = self.entries.lock().get(&id).filter(|e| !e.removed).map(|e| e.live.log.iter().cloned().collect()) {
            return Ok(l);
        }
        self.get(id)?;
        Ok(Vec::new())
    }

    /// Add a line to a download's log.
    pub(super) fn note(&self, id: DownloadId, kind: LogKind, message: impl Into<String>, error: bool) {
        if let Some(e) = self.entries.lock().get_mut(&id) {
            e.note(kind, message, error);
        }
    }

    /// The connection table: one row per segment, with its rate since the previous call.
    /// Only running downloads have rates; a paused one shows where each part stopped.
    pub fn connections(&self, id: DownloadId) -> Result<Vec<Connection>> {
        let segs = self.segments(id)?;
        let (host, running) = {
            let entries = self.entries.lock();
            let e = entries.get(&id).ok_or(ManagerError::NotFound(id))?;
            (host_of(&e.rec.info.url), e.run.is_some())
        };
        let rates = if running { self.segment_rates(id, &segs) } else { vec![0; segs.len()] };
        Ok(segs
            .iter()
            .zip(rates)
            .enumerate()
            .map(|(i, (s, speed))| Connection {
                index: i as u32 + 1,
                host: host.clone(),
                start: s.start,
                end: s.end,
                done: s.done,
                speed,
                state: conn_state(s),
            })
            .collect())
    }

    /// Rates from the difference to the last snapshot of this download, which is then
    /// replaced (unless it is too recent to measure against).
    fn segment_rates(&self, id: DownloadId, segs: &[Segment]) -> Vec<u64> {
        let now = Instant::now();
        let mut snaps = self.live.snapshots.lock();
        snaps.retain(|_, (at, _)| now.duration_since(*at) < SNAPSHOT_TTL);
        let (prev_at, prev) = snaps.get(&id).map(|(at, p)| (Some(*at), p.as_slice())).unwrap_or((None, &[]));
        let span = prev_at.map(|at| now.duration_since(at));
        let fresh = span.is_none_or(|s| s >= MIN_RATE_SPAN);
        let rates = segment_rates(prev, segs, span.unwrap_or_default().as_secs_f64(), fresh);
        if fresh {
            let snap = segs.iter().zip(&rates).map(|(s, &r)| (s.start, s.done, r)).collect();
            snaps.insert(id, (now, snap));
        }
        rates
    }

    /// Request headers sent, and the response headers kept in the resume state.
    pub fn headers(&self, id: DownloadId) -> Result<HeadersInfo> {
        let d = self.details(id)?;
        let mut out = HeadersInfo { request: d.headers, ..Default::default() };
        let state = d.state_path.filter(|p| !p.starts_with("torrent:")).and_then(|p| sdm_engine::SavedState::load(Path::new(&p)).ok());
        if let Some(s) = state {
            out.response = response_headers(&s);
            out.final_url = Some(s.final_url.clone()).filter(|u| !u.is_empty() && *u != s.url);
        }
        Ok(out)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ring_drops_the_oldest() {
        let mut r = Ring::new(3);
        assert!(r.is_empty());
        for i in 0..5 {
            r.push(i);
        }
        assert_eq!(r.iter().copied().collect::<Vec<_>>(), [2, 3, 4]);
        assert_eq!(r.len(), 3);
        r.clear();
        assert!(r.is_empty());
        // A zero capacity still keeps the newest item.
        let mut z = Ring::new(0);
        z.push(1);
        z.push(2);
        assert_eq!(z.iter().copied().collect::<Vec<_>>(), [2]);
    }

    #[test]
    fn speed_ring_keeps_a_time_axis() {
        let mut r = SpeedRing::new(5);
        assert_eq!(r.history(10_000).samples, Vec::<u64>::new());
        r.push(1_000, 100.0);
        r.push(2_000, 200.0);
        // Stopped for 2 s: two zeros, then the new sample.
        r.push(5_000, 300.0);
        assert_eq!(r.history(5_000).samples, [100, 200, 0, 0, 300]);
        assert_eq!(r.history(5_000).end_ms, 5_000);
        // Asked 2 s later without new samples: the chart runs on with zeros.
        let h = r.history(7_400);
        assert_eq!(h.samples, [0, 0, 300, 0, 0]);
        assert_eq!(h.end_ms, 7_000);
        // Long after: all zeros, and stale.
        assert_eq!(r.history(60_000).samples, [0; 5]);
        assert!(r.stale(60_000) && !r.stale(5_500));
        // Negative and huge speeds are clamped; a clock going back adds no gap.
        r.push(4_000, -5.0);
        r.push(4_500, 1e12);
        assert_eq!(r.history(4_500).samples[3..], [0, u64::from(u32::MAX)]);
        r.clear();
        assert!(r.is_empty() && r.stale(0));
    }

    #[test]
    fn segment_rates_follow_starts() {
        let seg = |start, end, done| Segment { start, end, done, active: true };
        let prev = [(0, 100, 7), (1000, 1500, 9)];
        // The part at 0 moved 200 bytes in 0.5 s, the one at 1000 didn't move, 2000 is new.
        let segs = [seg(0, 1000, 300), seg(1000, 2000, 1500), seg(2000, 3000, 2100)];
        assert_eq!(segment_rates(&prev, &segs, 0.5, true), [400, 0, 0]);
        // Too soon to measure: the previous rates stay.
        assert_eq!(segment_rates(&prev, &segs, 0.1, false), [7, 9, 0]);
        // A segment that went backwards (restarted) reads 0, never a huge number.
        assert_eq!(segment_rates(&prev, &[seg(0, 1000, 50)], 1.0, true), [0]);
        assert_eq!(conn_state(&Segment { start: 0, end: 10, done: 10, active: true }), ConnState::Done);
        assert_eq!(conn_state(&Segment { start: 0, end: 10, done: 5, active: false }), ConnState::Waiting);
    }

    #[test]
    fn texts() {
        assert_eq!(size_text(512), "512 bytes");
        assert_eq!(size_text(3 << 20), "3.0 MB");
        assert_eq!(duration_text(187_000), "3:07");
        assert_eq!(duration_text(3_723_000), "1:02:03");
    }

    #[test]
    fn retries_are_summed_into_one_line_every_15_s() {
        let mut live = EntryLive::default();
        let t0 = std::time::Instant::now();
        assert_eq!(retry_note(&mut live, 0, None, t0), None);
        let first = retry_note(&mut live, 1, Some("timed out"), t0).unwrap();
        assert!(first.contains("timed out"), "{first}");
        // More errors soon after: held back.
        assert_eq!(retry_note(&mut live, 5, Some("reset"), t0 + std::time::Duration::from_secs(3)), None);
        // Later: one line with the count since the last line.
        let later = retry_note(&mut live, 5, Some("reset"), t0 + std::time::Duration::from_secs(20)).unwrap();
        assert!(later.starts_with("4 connection errors"), "{later}");
        assert_eq!(retry_note(&mut live, 5, Some("reset"), t0 + std::time::Duration::from_secs(60)), None);
    }
}
