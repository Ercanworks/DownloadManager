//! Speed limiters (IDM's "Speed Limiter"): the global one, one budget shared by every
//! connection, and one per download that is chained to it, so both limits hold.

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use tokio_util::sync::CancellationToken;

use crate::download::lock;

pub struct Limiter {
    /// Bytes per second; 0 = unlimited.
    rate: AtomicU64,
    /// Bytes that may still be received now (negative = owed), and when it was refilled.
    state: Mutex<(f64, Instant)>,
    /// The global limiter a download's own limiter passes its bytes on to.
    next: Option<Arc<Limiter>>,
}

impl Default for Limiter {
    fn default() -> Self {
        Limiter { rate: AtomicU64::new(0), state: Mutex::new((0.0, Instant::now())), next: None }
    }
}

impl Limiter {
    /// A download's own limiter (`bytes_per_sec` 0 = none) that also obeys `global`.
    pub fn chained(global: Arc<Limiter>, bytes_per_sec: u64) -> Limiter {
        let l = Limiter { next: Some(global), ..Default::default() };
        l.set(bytes_per_sec);
        l
    }

    pub fn set(&self, bytes_per_sec: u64) {
        self.rate.store(bytes_per_sec, Ordering::Relaxed);
        *lock(&self.state) = (0.0, Instant::now());
    }

    /// The lowest limit that applies (0 = unlimited).
    pub fn rate(&self) -> u64 {
        let own = self.rate.load(Ordering::Relaxed);
        let next = self.next.as_ref().map_or(0, |n| n.rate.load(Ordering::Relaxed));
        match (own, next) {
            (0, r) | (r, 0) => r,
            (a, b) => a.min(b),
        }
    }

    /// Accounts for `n` received bytes and waits as long as a budget is overdrawn.
    /// Returns false if cancelled while waiting.
    pub async fn take(&self, n: usize, cancel: &CancellationToken) -> bool {
        if !self.take_own(n, cancel).await {
            return false;
        }
        match &self.next {
            Some(next) => next.take_own(n, cancel).await,
            None => true,
        }
    }

    async fn take_own(&self, n: usize, cancel: &CancellationToken) -> bool {
        let rate = self.rate.load(Ordering::Relaxed);
        if rate == 0 {
            return true;
        }
        let wait = {
            let mut s = lock(&self.state);
            let now = Instant::now();
            let refill = now.duration_since(s.1).as_secs_f64() * rate as f64;
            // At most a quarter second of burst, so the limit holds from the first second.
            s.0 = (s.0 + refill).min(rate as f64 / 4.0) - n as f64;
            s.1 = now;
            (s.0 < 0.0).then(|| Duration::from_secs_f64(-s.0 / rate as f64))
        };
        match wait {
            None => true,
            Some(w) => tokio::select! {
                _ = cancel.cancelled() => false,
                _ = tokio::time::sleep(w) => true,
            },
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn holds_the_rate() {
        let l = Limiter::default();
        l.set(200_000);
        let token = CancellationToken::new();
        let start = Instant::now();
        for _ in 0..40 {
            l.take(10_000, &token).await; // 400 KB at 200 KB/s
        }
        let secs = start.elapsed().as_secs_f64();
        assert!((1.6..2.6).contains(&secs), "took {secs}s");
    }

    #[tokio::test]
    async fn own_limit_and_global_limit_both_hold() {
        let global = Arc::new(Limiter::default());
        let own = Limiter::chained(global.clone(), 200_000);
        assert_eq!(own.rate(), 200_000);
        global.set(400_000);
        assert_eq!(own.rate(), 200_000);
        global.set(100_000);
        assert_eq!(own.rate(), 100_000);
        global.set(0);
        let token = CancellationToken::new();
        let start = Instant::now();
        for _ in 0..40 {
            own.take(10_000, &token).await; // 400 KB at the own 200 KB/s
        }
        let secs = start.elapsed().as_secs_f64();
        assert!((1.6..2.6).contains(&secs), "took {secs}s");
    }
}
