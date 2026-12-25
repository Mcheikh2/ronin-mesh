//! Token bucket for upload limits, one per peer.
//!
//! The core is pure (time is passed in) so it can be tested exactly. A send of `n` bytes always
//! proceeds; if the bucket goes into debt the sender sleeps until the debt is repaid, which keeps the
//! long-run rate at the limit even for frames larger than the burst size.

use std::{
    sync::Mutex,
    time::{Duration, Instant},
};

/// Smallest burst allowed, so one full Noise frame always fits.
pub const MIN_BURST: f64 = 64.0 * 1024.0;

#[derive(Debug, Clone)]
pub struct BucketCore {
    /// Bytes per second; 0 means unlimited.
    rate: u64,
    capacity: f64,
    tokens: f64,
    last: Instant,
}

impl BucketCore {
    pub fn new(rate: u64, now: Instant) -> Self {
        let capacity = Self::capacity_for(rate);
        BucketCore {
            rate,
            capacity,
            tokens: capacity,
            last: now,
        }
    }

    fn capacity_for(rate: u64) -> f64 {
        (rate as f64 * 0.1).max(MIN_BURST)
    }

    pub fn rate(&self) -> u64 {
        self.rate
    }

    pub fn set_rate(&mut self, rate: u64, now: Instant) {
        self.refill(now);
        let was_unlimited = self.rate == 0;
        self.rate = rate;
        self.capacity = Self::capacity_for(rate);
        // Leaving or entering "unlimited" starts from a full bucket: no debt survives.
        self.tokens = if was_unlimited || rate == 0 {
            self.capacity
        } else {
            self.tokens.min(self.capacity)
        };
    }

    fn refill(&mut self, now: Instant) {
        let elapsed = now.saturating_duration_since(self.last).as_secs_f64();
        self.last = now;
        if self.rate > 0 {
            self.tokens = (self.tokens + elapsed * self.rate as f64).min(self.capacity);
        }
    }

    /// Takes `n` bytes and returns how long the caller must wait before sending them.
    pub fn take(&mut self, n: u64, now: Instant) -> Duration {
        if self.rate == 0 {
            self.last = now;
            return Duration::ZERO;
        }
        self.refill(now);
        self.tokens -= n as f64;
        if self.tokens >= 0.0 {
            Duration::ZERO
        } else {
            Duration::from_secs_f64(-self.tokens / self.rate as f64)
        }
    }
}

/// Thread-safe token bucket with an async `take`.
#[derive(Debug)]
pub struct TokenBucket {
    core: Mutex<BucketCore>,
}

impl TokenBucket {
    pub fn new(rate: u64) -> Self {
        TokenBucket {
            core: Mutex::new(BucketCore::new(rate, Instant::now())),
        }
    }

    pub fn rate(&self) -> u64 {
        self.core.lock().expect("bucket lock").rate()
    }

    pub fn set_rate(&self, rate: u64) {
        self.core.lock().expect("bucket lock").set_rate(rate, Instant::now());
    }

    /// Waits until `n` bytes may be sent.
    pub async fn take(&self, n: u64) {
        let wait = self.core.lock().expect("bucket lock").take(n, Instant::now());
        if !wait.is_zero() {
            tokio::time::sleep(wait).await;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Sends `total` bytes in `frame`-sized pieces with a simulated clock and returns the seconds taken.
    fn simulate(rate: u64, total: u64, frame: u64) -> f64 {
        let start = Instant::now();
        let mut now = start;
        let mut b = BucketCore::new(rate, now);
        let mut sent = 0;
        while sent < total {
            let n = frame.min(total - sent);
            now += b.take(n, now);
            sent += n;
        }
        (now - start).as_secs_f64()
    }

    #[test]
    fn unlimited_never_waits() {
        assert_eq!(simulate(0, 100_000_000, 65_535), 0.0);
    }

    #[test]
    fn long_run_rate_matches_the_limit() {
        for (rate, frame) in [
            (1_000_000u64, 65_535u64),
            (100_000, 65_535),
            (10_000_000, 16_384),
            (50_000, 200_000),
        ] {
            let total = rate * 20;
            let secs = simulate(rate, total, frame);
            // The first burst is free, so the time is (total - burst) / rate.
            let burst = BucketCore::capacity_for(rate);
            let expected = (total as f64 - burst) / rate as f64;
            assert!(
                (secs - expected).abs() < 0.01 * expected,
                "rate {rate} frame {frame}: {secs} s vs {expected} s"
            );
        }
    }

    #[test]
    fn idle_time_refills_only_up_to_the_burst() {
        let t0 = Instant::now();
        let mut b = BucketCore::new(1_000_000, t0);
        assert_eq!(b.take(100_000, t0), Duration::ZERO, "within the burst");
        let wait = b.take(100_000, t0);
        assert!(wait > Duration::ZERO);
        // After a long idle period the bucket is full again, but not fuller than its capacity.
        let later = t0 + Duration::from_secs(3600);
        assert_eq!(b.take(100_000, later), Duration::ZERO);
        let wait = b.take(100_000, later);
        assert!((wait.as_secs_f64() - 0.1).abs() < 1e-6, "{wait:?}");
    }

    #[test]
    fn rate_changes_apply_immediately() {
        let t0 = Instant::now();
        let mut b = BucketCore::new(1_000_000, t0);
        b.take(1_000_000, t0);
        b.set_rate(0, t0);
        assert_eq!(b.take(10_000_000, t0), Duration::ZERO);
        b.set_rate(500_000, t0);
        let wait = b.take(500_000, t0);
        assert!(wait.as_secs_f64() > 0.8, "{wait:?}");
    }
}
