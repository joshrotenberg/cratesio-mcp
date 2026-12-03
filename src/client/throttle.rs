//! Minimum-interval pacing for outbound requests to one upstream host.

use std::sync::Arc;
use std::time::Duration;

use tokio::sync::Mutex;
use tokio::time::Instant;

/// Default minimum interval between docs.rs requests.
///
/// Each distinct crate and version is a full rustdoc JSON download, so this is
/// the most expensive upstream call the server makes.
pub const DEFAULT_DOCS_RS_INTERVAL: Duration = Duration::from_millis(500);

/// Default minimum interval between OSV.dev requests.
pub const DEFAULT_OSV_INTERVAL: Duration = Duration::from_millis(100);

/// Default minimum interval between raw.githubusercontent.com requests made
/// while looking for a changelog.
pub const DEFAULT_GITHUB_RAW_INTERVAL: Duration = Duration::from_millis(100);

/// Spaces requests to one upstream host at least `interval` apart.
///
/// Clones share the same clock, so every caller holding a clone (every MCP
/// session on a shared server) is paced together. An interval of zero
/// disables pacing.
#[derive(Debug, Clone)]
pub struct Throttle {
    interval: Duration,
    last: Arc<Mutex<Option<Instant>>>,
}

impl Throttle {
    /// Create a throttle that allows one request per `interval`.
    pub fn new(interval: Duration) -> Self {
        Self {
            interval,
            last: Arc::new(Mutex::new(None)),
        }
    }

    /// The minimum interval between requests.
    pub fn interval(&self) -> Duration {
        self.interval
    }

    /// Wait until at least `interval` has passed since the previous call
    /// returned, then record this call.
    ///
    /// The lock is held while sleeping, so concurrent callers queue up and
    /// leave one at a time.
    pub async fn wait(&self) {
        if self.interval.is_zero() {
            return;
        }
        let mut last = self.last.lock().await;
        if let Some(last_time) = *last {
            let elapsed = last_time.elapsed();
            if elapsed < self.interval {
                tokio::time::sleep(self.interval - elapsed).await;
            }
        }
        *last = Some(Instant::now());
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const STEP: Duration = Duration::from_millis(40);

    #[tokio::test]
    async fn first_call_does_not_wait() {
        let throttle = Throttle::new(Duration::from_secs(60));
        let start = Instant::now();
        throttle.wait().await;
        assert!(start.elapsed() < Duration::from_secs(1));
    }

    #[tokio::test]
    async fn back_to_back_calls_are_spaced_by_the_interval() {
        let throttle = Throttle::new(STEP);
        let start = Instant::now();
        throttle.wait().await;
        throttle.wait().await;
        throttle.wait().await;
        assert!(start.elapsed() >= STEP * 2);
    }

    #[tokio::test]
    async fn clones_share_one_clock() {
        let throttle = Throttle::new(STEP);
        let other = throttle.clone();
        let start = Instant::now();
        throttle.wait().await;
        other.wait().await;
        assert!(start.elapsed() >= STEP);
    }

    #[tokio::test]
    async fn zero_interval_never_waits() {
        let throttle = Throttle::new(Duration::ZERO);
        let start = Instant::now();
        for _ in 0..1000 {
            throttle.wait().await;
        }
        assert!(start.elapsed() < Duration::from_secs(1));
    }
}
