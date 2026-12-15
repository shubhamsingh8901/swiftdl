//! Speed limits for downloads.
//!
//! A token bucket that may go into debt: a caller takes the bytes it just
//! received and sleeps off any deficit. That keeps the hot path to one short
//! mutex hold and works for any number of concurrent connections.
//!
//! A limiter may have a parent. One download's limiter takes from its own
//! bucket first and then from the shared app-wide bucket, so both its own
//! cap and the global cap are enforced at once.

use std::sync::{Arc, Mutex};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

pub struct SpeedLimiter {
    /// Bytes per second; 0 means unlimited.
    rate: AtomicU64,
    bucket: Mutex<(f64, Instant)>,
    /// The app-wide limiter, when this is one download's own limiter.
    parent: Option<Arc<SpeedLimiter>>,
}

impl SpeedLimiter {
    pub fn new(bytes_per_sec: u64) -> Self {
        Self { rate: AtomicU64::new(bytes_per_sec), bucket: Mutex::new((0.0, Instant::now())), parent: None }
    }

    /// One download's own limit, on top of the shared app-wide limit.
    pub fn for_download(bytes_per_sec: u64, global: Arc<SpeedLimiter>) -> Self {
        Self { rate: AtomicU64::new(bytes_per_sec), bucket: Mutex::new((0.0, Instant::now())), parent: Some(global) }
    }

    pub fn set_rate(&self, bytes_per_sec: u64) {
        self.rate.store(bytes_per_sec, Ordering::Relaxed);
    }

    pub async fn take(&self, bytes: usize) {
        self.take_own(bytes).await;
        if let Some(parent) = &self.parent {
            parent.take_own(bytes).await;
        }
    }

    async fn take_own(&self, bytes: usize) {
        let rate = self.rate.load(Ordering::Relaxed);
        if rate == 0 {
            return;
        }
        let wait = {
            let mut b = self.bucket.lock().unwrap();
            let now = Instant::now();
            let refill = now.duration_since(b.1).as_secs_f64() * rate as f64;
            // Allow at most one second of burst.
            b.0 = (b.0 + refill).min(rate as f64) - bytes as f64;
            b.1 = now;
            if b.0 < 0.0 { Duration::from_secs_f64(-b.0 / rate as f64) } else { Duration::ZERO }
        };
        if !wait.is_zero() {
            tokio::time::sleep(wait).await;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn a_downloads_own_limit_and_the_global_limit_both_apply() {
        // The global cap applies even when the download's own cap is off.
        let global = Arc::new(SpeedLimiter::new(4_000));
        let child = SpeedLimiter::for_download(0, global);
        let start = std::time::Instant::now();
        child.take(100).await;
        assert!(start.elapsed() >= std::time::Duration::from_millis(10), "global cap was not applied to the download");

        // The download's own cap applies even when the global cap is off.
        let global = Arc::new(SpeedLimiter::new(0));
        let child = SpeedLimiter::for_download(4_000, global);
        let start = std::time::Instant::now();
        child.take(100).await;
        assert!(start.elapsed() >= std::time::Duration::from_millis(10), "per-download cap was not applied");
    }
}
