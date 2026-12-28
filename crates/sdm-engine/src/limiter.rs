//! Token-bucket bandwidth limiter. Limiters can be stacked (global + per-download):
//! a worker acquires from each limiter in its chain.

use parking_lot::Mutex;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

#[derive(Debug)]
pub struct Limiter {
    /// Bytes per second; 0 = unlimited.
    rate: AtomicU64,
    state: Mutex<Bucket>,
    /// Bumped by `set_rate`: waits under the old rate end at once.
    generation: AtomicU64,
}

#[derive(Debug)]
struct Bucket {
    tokens: f64,
    last: Instant,
}

/// Maximum burst, as a fraction of one second of rate.
const BURST_SECS: f64 = 0.25;

impl Limiter {
    pub fn new(bytes_per_sec: u64) -> Self {
        Self {
            rate: AtomicU64::new(bytes_per_sec),
            state: Mutex::new(Bucket { tokens: 0.0, last: Instant::now() }),
            generation: AtomicU64::new(0),
        }
    }

    pub fn unlimited() -> Self {
        Self::new(0)
    }

    /// A new rate takes effect at once: the debt run up under the old one is forgiven and
    /// connections sleeping it off wake within 100 ms (lifting a 64 KB/s limit with 10
    /// connections used to leave one asleep for 10 s or more).
    /// The same rate again (any settings save, every launch) changes nothing.
    pub fn set_rate(&self, bytes_per_sec: u64) {
        if self.rate.swap(bytes_per_sec, Ordering::Relaxed) == bytes_per_sec {
            return;
        }
        {
            let mut b = self.state.lock();
            b.tokens = 0.0;
            b.last = Instant::now();
        }
        self.generation.fetch_add(1, Ordering::SeqCst);
    }

    pub fn rate(&self) -> u64 {
        self.rate.load(Ordering::Relaxed)
    }

    /// Account for `n` bytes, sleeping as long as needed to respect the rate.
    /// Uses a debt model: the bucket may go negative and the caller sleeps it off,
    /// which keeps throughput smooth even with large chunks.
    pub async fn acquire(&self, n: usize) {
        let generation = self.generation.load(Ordering::SeqCst);
        let Some(mut left) = self.reserve(n, Instant::now()) else { return };
        // In steps, so a rate change (see `set_rate`) ends the wait.
        const STEP: Duration = Duration::from_millis(100);
        while !left.is_zero() {
            let d = left.min(STEP);
            tokio::time::sleep(d).await;
            left -= d;
            if self.generation.load(Ordering::SeqCst) != generation {
                return;
            }
        }
    }

    fn reserve(&self, n: usize, now: Instant) -> Option<Duration> {
        let rate = self.rate.load(Ordering::Relaxed);
        if rate == 0 {
            return None;
        }
        let rate = rate as f64;
        let mut b = self.state.lock();
        let elapsed = now.saturating_duration_since(b.last).as_secs_f64();
        b.last = now;
        b.tokens = (b.tokens + elapsed * rate).min(rate * BURST_SECS);
        b.tokens -= n as f64;
        if b.tokens >= 0.0 {
            None
        } else {
            Some(Duration::from_secs_f64(-b.tokens / rate))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unlimited_never_waits() {
        let l = Limiter::unlimited();
        assert!(l.reserve(10_000_000, Instant::now()).is_none());
    }

    #[test]
    fn debt_produces_proportional_wait() {
        let l = Limiter::new(1000);
        let t0 = Instant::now();
        // Empty bucket, 500 bytes => 0.5 s of debt.
        let w = l.reserve(500, t0).unwrap();
        assert!((w.as_secs_f64() - 0.5).abs() < 0.01, "{w:?}");
        // One second later the debt is repaid and burst capped at 250.
        let w = l.reserve(250, t0 + Duration::from_secs(1));
        assert!(w.is_none());
    }

    #[tokio::test]
    async fn a_new_rate_ends_waits_under_the_old_one() {
        let l = std::sync::Arc::new(Limiter::new(64 * 1024));
        // Ten connections' worth of debt: the last one would sleep ~10 s.
        for _ in 0..9 {
            l.reserve(64 * 1024, Instant::now());
        }
        let waiter = {
            let l = l.clone();
            tokio::spawn(async move {
                let t = Instant::now();
                l.acquire(64 * 1024).await;
                t.elapsed()
            })
        };
        tokio::time::sleep(Duration::from_millis(300)).await;
        l.set_rate(0);
        let waited = waiter.await.unwrap();
        assert!(waited < Duration::from_millis(1000), "{waited:?}");
        assert!(l.reserve(10_000_000, Instant::now()).is_none(), "unlimited now");
        // Setting the same rate again doesn't end waits.
        let l = Limiter::new(1000);
        let g = l.generation.load(Ordering::SeqCst);
        l.set_rate(1000);
        assert_eq!(l.generation.load(Ordering::SeqCst), g);
    }

    #[tokio::test]
    async fn throughput_is_limited() {
        let l = Limiter::new(200_000);
        let t = Instant::now();
        for _ in 0..20 {
            l.acquire(10_000).await;
        }
        let secs = t.elapsed().as_secs_f64();
        // 200 KB at 200 KB/s ≈ 1 s, minus the initial burst allowance.
        assert!(secs > 0.6 && secs < 1.5, "{secs}");
    }
}
