//! Segment table and the adaptive work-splitting algorithm.
//!
//! Each segment covers `[start, end)` of the file. A worker that owns a segment
//! streams bytes into it: `received` counts bytes accepted from the network
//! (buffered or written) and `written` counts bytes handed to the filesystem.
//! Invariant: `start <= written <= received <= end`.
//!
//! Splitting (the core of SDM's speed): when a worker frees up, it steals the tail of the
//! segment with the **largest predicted time remaining** (not the largest size, as IDM
//! does), cutting it at a **speed-weighted point** so the victim and the thief are
//! predicted to finish at the same moment. This removes the classic "last 1% crawl".

use serde::{Deserialize, Serialize};
use std::time::Instant;
use tokio_util::sync::CancellationToken;

/// Below this, splitting costs more (new request, TLS handshake) than it saves.
pub const MIN_CHUNK: u64 = 64 * 1024;
/// Estimated cost of starting a new ranged request, in seconds.
const SETUP_SECS: f64 = 0.3;
/// A slow segment with more than this many seconds left may be split below `min_split`.
const ENDGAME_SECS: f64 = 3.0;

#[derive(Debug)]
pub struct Segment {
    pub start: u64,
    pub end: u64,
    pub received: u64,
    pub written: u64,
    pub owner: Option<Owner>,
    /// Smoothed throughput in bytes/s while owned.
    pub speed: f64,
    pub last_received: u64,
    pub last_progress: Instant,
    pub slow_strikes: u8,
    /// Waiting for a speed limiter: not stalled, just held back.
    pub throttled: bool,
}

#[derive(Debug)]
pub struct Owner {
    pub worker: u32,
    pub since: Instant,
    /// Cancelled by the coordinator to evict a slow/stalled connection.
    pub evict: CancellationToken,
}

impl Segment {
    pub fn new(start: u64, end: u64, written: u64) -> Self {
        Self {
            start,
            end,
            received: written,
            written,
            owner: None,
            speed: 0.0,
            last_received: written,
            last_progress: Instant::now(),
            slow_strikes: 0,
            throttled: false,
        }
    }

    pub fn remaining(&self) -> u64 {
        self.end.saturating_sub(self.received)
    }

    pub fn is_done(&self) -> bool {
        self.written >= self.end
    }
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
pub struct SegmentView {
    pub start: u64,
    pub end: u64,
    pub done: u64,
    pub active: bool,
}

#[derive(Debug)]
pub struct Table {
    pub segs: Vec<Segment>,
    /// Whether the server supports ranged requests (and so splitting).
    pub splittable: bool,
    pub min_split: u64,
    /// "Watch while downloading": fill the file from the start (plus its tail, where many
    /// MP4s keep their index) instead of spreading connections over the whole file.
    pub sequential: bool,
}

pub struct Assignment {
    pub index: usize,
    pub from: u64,
    pub to: u64, // exclusive; u64::MAX = unknown length
    pub evict: CancellationToken,
}

impl Table {
    pub fn new(segs: Vec<Segment>, splittable: bool, min_split: u64) -> Self {
        Self { segs, splittable, min_split: min_split.max(MIN_CHUNK), sequential: false }
    }

    /// Switch to filling the file in order. A fresh single-segment file also gets its
    /// last few MB as a separate piece, so a player can read an index kept at the end.
    pub fn make_sequential(&mut self) {
        self.sequential = true;
        if self.splittable && self.segs.len() == 1 && self.segs[0].owner.is_none() {
            let s = &self.segs[0];
            if s.end != u64::MAX && s.written == s.start {
                let tail = ((s.end - s.start) / 20).clamp(MIN_CHUNK, 2 << 20);
                if s.end - s.start >= 8 << 20 {
                    let cut = s.end - tail;
                    let end = s.end;
                    self.segs[0].end = cut;
                    self.segs.push(Segment::new(cut, end, cut));
                }
            }
        }
    }

    /// The segments in file order (they never overlap).
    fn by_start(&self) -> Vec<&Segment> {
        let mut v: Vec<&Segment> = self.segs.iter().collect();
        v.sort_by_key(|s| s.start);
        v
    }

    /// Start of the part at the end of the file that is complete (the file's end if none).
    pub fn complete_tail_from(&self) -> u64 {
        Self::tail_of(&self.by_start())
    }

    fn tail_of(by_start: &[&Segment]) -> u64 {
        // Backwards from the last segment (in start order is in end order: no overlaps).
        let mut known = by_start.iter().rev().filter(|s| s.end != u64::MAX).peekable();
        let Some(end) = known.peek().map(|s| s.end) else { return 0 };
        let mut from = end;
        for s in known {
            if s.end != from || s.written < s.end {
                break;
            }
            from = s.start;
        }
        from
    }

    /// Bytes downloaded contiguously from the start of the file.
    pub fn contiguous_prefix(&self) -> u64 {
        Self::prefix_of(&self.by_start())
    }

    fn prefix_of(by_start: &[&Segment]) -> u64 {
        let mut upto = by_start.first().map_or(0, |s| s.start);
        for s in by_start {
            if s.start > upto {
                break;
            }
            upto = upto.max(s.written);
            if s.written < s.end {
                break;
            }
        }
        upto
    }

    /// `contiguous_prefix`, `complete_tail_from` and `views` with one sort (once per tick).
    pub fn summary(&self) -> (u64, u64, Vec<SegmentView>) {
        let by_start = self.by_start();
        (Self::prefix_of(&by_start), Self::tail_of(&by_start), Self::views_of(&by_start))
    }

    pub fn total_written(&self) -> u64 {
        self.segs.iter().map(|s| s.written - s.start).sum()
    }

    pub fn total_received(&self) -> u64 {
        self.segs.iter().map(|s| s.received - s.start).sum()
    }

    pub fn is_complete(&self) -> bool {
        self.segs.iter().all(Segment::is_done)
    }

    pub fn active_count(&self) -> usize {
        self.segs.iter().filter(|s| s.owner.is_some()).count()
    }

    pub fn views(&self) -> Vec<SegmentView> {
        Self::views_of(&self.by_start())
    }

    fn views_of(by_start: &[&Segment]) -> Vec<SegmentView> {
        by_start
            .iter()
            .map(|s| SegmentView { start: s.start, end: s.end, done: s.received, active: s.owner.is_some() })
            .collect()
    }

    /// Claim an existing segment for `worker` (used for the probe connection).
    pub fn claim(&mut self, index: usize, worker: u32, parent: &CancellationToken) -> Assignment {
        let s = &mut self.segs[index];
        let evict = parent.child_token();
        s.received = s.written;
        s.owner = Some(Owner { worker, since: Instant::now(), evict: evict.clone() });
        s.speed = 0.0;
        s.slow_strikes = 0;
        s.throttled = false;
        s.last_progress = Instant::now();
        Assignment { index, from: s.written, to: s.end, evict }
    }

    /// Find work for a free worker: an orphaned segment first, otherwise split the
    /// segment that will take the longest to finish.
    pub fn assign(&mut self, worker: u32, parent: &CancellationToken) -> Option<Assignment> {
        let orphan = self
            .segs
            .iter()
            .enumerate()
            .filter(|(_, s)| s.owner.is_none() && !s.is_done())
            // In order: the earliest piece first.
            .min_by_key(|(i, s)| if self.sequential { (s.start, *i) } else { (0, *i) })
            .map(|(i, _)| i);
        if let Some(i) = orphan {
            return Some(self.claim(i, worker, parent));
        }
        if !self.splittable {
            return None;
        }
        let (i, cut) = if self.sequential {
            // Take over right behind the earliest connection, which keeps a short stretch.
            let i = self
                .segs
                .iter()
                .enumerate()
                .filter(|(_, s)| s.owner.is_some() && s.end != u64::MAX && s.remaining() >= 2 * self.min_split)
                .min_by_key(|(_, s)| s.start)
                .map(|(i, _)| i)?;
            (i, self.segs[i].received + self.min_split)
        } else {
            let i = self.pick_victim()?;
            (i, self.split_point(i)?)
        };
        let old_end = self.segs[i].end;
        self.segs[i].end = cut;
        self.segs.push(Segment::new(cut, old_end, cut));
        let idx = self.segs.len() - 1;
        Some(self.claim(idx, worker, parent))
    }

    /// Whether a new worker would find something to do.
    pub fn has_work_for_new_worker(&self) -> bool {
        self.segs.iter().any(|s| s.owner.is_none() && !s.is_done())
            || (self.splittable
                && if self.sequential {
                    self.segs.iter().any(|s| s.owner.is_some() && s.end != u64::MAX && s.remaining() >= 2 * self.min_split)
                } else {
                    self.pick_victim().is_some()
                })
    }

    fn time_left(s: &Segment) -> f64 {
        s.remaining() as f64 / s.speed.max(1024.0)
    }

    fn pick_victim(&self) -> Option<usize> {
        let min_split = self.min_split;
        self.segs
            .iter()
            .enumerate()
            .filter(|(_, s)| s.owner.is_some() && s.end != u64::MAX)
            .filter(|(_, s)| {
                let r = s.remaining();
                r >= 2 * min_split || (r >= 2 * MIN_CHUNK && Self::time_left(s) > ENDGAME_SECS)
            })
            .max_by(|a, b| Self::time_left(a.1).total_cmp(&Self::time_left(b.1)))
            .map(|(i, _)| i)
    }

    /// Speed-weighted cut: victim keeps `p` bytes, the thief takes `R - p`, chosen so both
    /// finish together given the thief must first pay `SETUP_SECS` of latency.
    ///   p / v_victim = SETUP + (R - p) / v_new  =>  p = (SETUP·v_new + R)·v_victim / (v_victim + v_new)
    fn split_point(&self, i: usize) -> Option<u64> {
        let s = &self.segs[i];
        let r = s.remaining();
        let v_victim = s.speed;
        let v_new = self.median_speed().unwrap_or(v_victim);
        let keep = if v_victim > 0.0 && v_new > 0.0 {
            ((SETUP_SECS * v_new + r as f64) * v_victim / (v_victim + v_new)) as u64
        } else {
            r / 2
        };
        let floor = if r >= 2 * self.min_split { self.min_split } else { MIN_CHUNK };
        let keep = keep.clamp(floor, r.saturating_sub(floor));
        if keep == 0 || keep >= r {
            return None;
        }
        Some(s.received + keep)
    }

    pub fn median_speed(&self) -> Option<f64> {
        let mut v: Vec<f64> = self
            .segs
            .iter()
            .filter(|s| s.owner.is_some() && s.speed > 0.0)
            .map(|s| s.speed)
            .collect();
        if v.is_empty() {
            return None;
        }
        v.sort_by(f64::total_cmp);
        Some(v[v.len() / 2])
    }

    /// Release a segment after its worker stops (finished, failed or evicted).
    /// Bytes that were received but never written are given back.
    pub fn release(&mut self, index: usize, worker: u32) {
        let s = &mut self.segs[index];
        if s.owner.as_ref().is_some_and(|o| o.worker == worker) {
            s.owner = None;
            s.received = s.written;
            s.speed = 0.0;
            s.throttled = false;
        }
    }

    /// Update per-segment speed estimates; called by the coordinator on a fixed tick.
    /// Returns the number of bytes received since the previous tick.
    pub fn tick(&mut self, dt: f64, now: Instant) -> u64 {
        let mut delta_total = 0;
        for s in &mut self.segs {
            let delta = s.received.saturating_sub(s.last_received);
            s.last_received = s.received;
            delta_total += delta;
            if delta > 0 {
                s.last_progress = now;
            }
            if s.owner.is_some() && dt > 0.0 {
                let inst = delta as f64 / dt;
                s.speed = if s.speed == 0.0 { inst } else { s.speed * 0.7 + inst * 0.3 };
            }
        }
        delta_total
    }

    /// Evict connections that are stalled or far slower than their peers, so their
    /// remaining range is retried on a fresh connection. Returns how many were evicted.
    ///
    /// Time spent waiting for a speed limiter is not a stall. A download that can't resume
    /// mid-file is never evicted: a fresh connection would start it over from byte 0 (a
    /// dead connection still ends with the client's read timeout).
    pub fn evict_slow(&mut self, now: Instant, stall_secs: f64) -> usize {
        let median = self.median_speed();
        let active = self.active_count();
        let min_split = self.min_split;
        let splittable = self.splittable;
        let mut evicted = 0;
        for s in &mut self.segs {
            let Some(owner) = &s.owner else { continue };
            if !splittable || s.throttled {
                continue;
            }
            let age = now.saturating_duration_since(owner.since).as_secs_f64();
            let stalled = now.saturating_duration_since(s.last_progress).as_secs_f64() > stall_secs;
            let mut evict = stalled && age > stall_secs;
            if !evict && active >= 3 && age > 3.0 && s.remaining() > 2 * min_split
                && let Some(m) = median {
                    if s.speed < m * 0.12 {
                        s.slow_strikes += 1;
                    } else {
                        s.slow_strikes = 0;
                    }
                    evict = s.slow_strikes >= 8; // ~2 s of consistently poor speed
                }
            if evict {
                owner.evict.cancel();
                s.slow_strikes = 0;
                evicted += 1;
            }
        }
        evicted
    }

    /// Ask the `n` slowest active connections to stop (used when shrinking the connection
    /// count). Returns how many were signalled.
    pub fn evict_slowest(&mut self, n: usize) -> usize {
        let mut active: Vec<(f64, usize)> = self
            .segs
            .iter()
            .enumerate()
            .filter(|(_, s)| s.owner.as_ref().is_some_and(|o| !o.evict.is_cancelled()))
            .map(|(i, s)| (s.speed, i))
            .collect();
        active.sort_by(|a, b| a.0.total_cmp(&b.0));
        let mut done = 0;
        for (_, i) in active.into_iter().take(n) {
            if let Some(o) = &self.segs[i].owner {
                o.evict.cancel();
                done += 1;
            }
        }
        done
    }

    /// Ranges still to download, for persistence: `(start, written, end)`.
    pub fn persistable(&self) -> Vec<(u64, u64, u64)> {
        self.by_start().iter().map(|s| (s.start, s.written, s.end)).collect()
    }
}

/// Wait for the speed limiters before accepting `n` more bytes of segment `idx`. The wait
/// marks the segment as held back, so it doesn't count as a stall.
pub(crate) async fn throttle(table: &parking_lot::Mutex<Table>, idx: usize, limiters: &[std::sync::Arc<crate::Limiter>], n: usize) {
    if limiters.iter().all(|l| l.rate() == 0) {
        return;
    }
    table.lock().segs[idx].throttled = true;
    for l in limiters {
        l.acquire(n).await;
    }
    let mut t = table.lock();
    let s = &mut t.segs[idx];
    s.throttled = false;
    s.last_progress = Instant::now();
}

#[cfg(test)]
mod tests {
    use super::*;

    const MB: u64 = 1024 * 1024;

    fn table(total: u64) -> (Table, CancellationToken) {
        (Table::new(vec![Segment::new(0, total, 0)], true, MB), CancellationToken::new())
    }

    #[test]
    fn sequential_fills_the_start_first_and_fetches_the_tail_early() {
        let (mut t, c) = table(100 * MB);
        t.make_sequential();
        assert_eq!(t.segs.len(), 2, "the tail is its own piece");
        assert_eq!(t.segs[1].start, 98 * MB);
        let a = t.assign(0, &c).unwrap();
        assert_eq!((a.from, a.to), (0, 98 * MB), "first connection: the start");
        let b = t.assign(1, &c).unwrap();
        assert_eq!(b.from, 98 * MB, "second: the tail");
        let d = t.assign(2, &c).unwrap();
        assert_eq!(d.from, MB, "third: right behind the first, not in the middle");
        assert_eq!(t.segs[0].end, MB);
        let e = t.assign(3, &c).unwrap();
        assert_eq!(e.from, 2 * MB);
        // A small file isn't cut.
        let (mut small, _) = table(MB);
        small.make_sequential();
        assert_eq!(small.segs.len(), 1);
    }

    #[test]
    fn contiguous_prefix_stops_at_the_first_gap() {
        let (mut t, _) = table(10 * MB);
        t.segs = vec![Segment::new(0, 2 * MB, 2 * MB), Segment::new(2 * MB, 4 * MB, 3 * MB), Segment::new(4 * MB, 10 * MB, 10 * MB)];
        assert_eq!(t.contiguous_prefix(), 3 * MB);
        assert_eq!(t.complete_tail_from(), 4 * MB);
        assert_eq!(t.summary(), (3 * MB, 4 * MB, t.views()));
        t.segs[1].written = 4 * MB;
        assert_eq!(t.contiguous_prefix(), 10 * MB);
        assert_eq!(t.complete_tail_from(), 0);
    }

    #[test]
    fn halves_when_speeds_unknown() {
        let (mut t, c) = table(100 * MB);
        t.claim(0, 0, &c);
        let a = t.assign(1, &c).unwrap();
        assert_eq!(a.from, 50 * MB);
        assert_eq!(t.segs[0].end, 50 * MB);
        assert_eq!(a.to, 100 * MB);
    }

    #[test]
    fn speed_weighted_cut_gives_fast_victim_more() {
        let (mut t, c) = table(100 * MB);
        t.claim(0, 0, &c);
        let _ = t.assign(1, &c).unwrap(); // [0,50) [50,100)
        t.segs[0].speed = 9.0 * MB as f64;
        t.segs[1].speed = 1.0 * MB as f64;
        // Victim = slow seg 1 (50 MB at 1 MB/s = 50 s). Thief speed ≈ median.
        let a = t.assign(2, &c).unwrap();
        assert_eq!(t.segs[1].start, 50 * MB);
        let kept = a.from - 50 * MB;
        // Slow victim should keep well under half.
        assert!(kept < 25 * MB, "kept {kept}");
    }

    #[test]
    fn orphans_first_and_no_split_when_unsplittable() {
        let c = CancellationToken::new();
        let mut t = Table::new(vec![Segment::new(0, 10 * MB, 0)], false, MB);
        let a = t.claim(0, 0, &c);
        assert_eq!(a.from, 0);
        assert!(t.assign(1, &c).is_none());
        t.segs[0].received = 4 * MB;
        t.segs[0].written = 3 * MB;
        t.release(0, 0);
        assert_eq!(t.segs[0].received, 3 * MB);
        let a = t.assign(1, &c).unwrap();
        assert_eq!((a.index, a.from), (0, 3 * MB));
    }

    #[test]
    fn small_tail_not_split_unless_slow() {
        let (mut t, c) = table(MB + 512 * 1024);
        t.claim(0, 0, &c);
        t.segs[0].speed = 50.0 * MB as f64; // fast: finishes quickly
        assert!(t.assign(1, &c).is_none());
        t.segs[0].speed = 50_000.0; // ~30 s left: endgame split allowed
        assert!(t.assign(1, &c).is_some());
    }

    #[test]
    fn eviction_of_stalled_owner() {
        let (mut t, c) = table(100 * MB);
        let a = t.claim(0, 0, &c);
        let later = Instant::now() + std::time::Duration::from_secs(20);
        t.segs[0].owner.as_mut().unwrap().since = Instant::now();
        assert_eq!(t.evict_slow(later, 10.0), 1);
        assert!(a.evict.is_cancelled());
    }

    #[test]
    fn no_stall_eviction_without_resume_or_while_throttled() {
        // Can't resume mid-file: a new connection would start over from byte 0.
        let c = CancellationToken::new();
        let mut t = Table::new(vec![Segment::new(0, 100 * MB, 0)], false, MB);
        let a = t.claim(0, 0, &c);
        let later = Instant::now() + std::time::Duration::from_secs(20);
        assert_eq!(t.evict_slow(later, 10.0), 0);
        assert!(!a.evict.is_cancelled());
        // Held back by the speed limiter: not a stall.
        let (mut t, c) = table(100 * MB);
        let a = t.claim(0, 0, &c);
        t.segs[0].throttled = true;
        assert_eq!(t.evict_slow(later, 10.0), 0);
        assert!(!a.evict.is_cancelled());
        t.release(0, 0);
        assert!(!t.segs[0].throttled);
    }

    #[test]
    fn coverage_is_preserved_across_splits() {
        let (mut t, c) = table(1000 * MB);
        t.claim(0, 0, &c);
        for w in 1..32 {
            let _ = t.assign(w, &c);
        }
        let mut v = t.persistable();
        v.sort();
        assert_eq!(v.first().unwrap().0, 0);
        for pair in v.windows(2) {
            assert_eq!(pair[0].2, pair[1].0, "gap or overlap");
        }
        assert_eq!(v.last().unwrap().2, 1000 * MB);
    }
}
