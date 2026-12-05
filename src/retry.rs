//! The retry window shared by read-only service requests in a scheduled sync.

use std::time::SystemTime;

use chrono::{DateTime, TimeDelta, Utc};
use reqwest::header::{HeaderMap, RETRY_AFTER};
use tokio::time::{Instant, sleep_until};

const SYNC_WINDOW: TimeDelta = TimeDelta::hours(5);

/// A single monotonic deadline leaves time for the runner to save its state.
#[derive(Clone, Copy, Debug)]
pub struct RetryWindow {
    pub deadline: Instant,
    first_delay: TimeDelta,
}

impl RetryWindow {
    /// Use the deadline set at job startup, or five hours for a local sync.
    pub fn new(job_deadline: Option<DateTime<Utc>>) -> Self {
        let now = Utc::now();
        let remaining = (job_deadline.unwrap_or(now + SYNC_WINDOW) - now).min(SYNC_WINDOW);
        Self {
            deadline: Instant::now() + remaining.to_std().unwrap_or_default(),
            first_delay: TimeDelta::minutes(1),
        }
    }

    /// Start an independent backoff sequence for this operation.
    pub fn backoff(self) -> Backoff {
        Backoff(self.first_delay)
    }

    /// Wait if the next attempt fits in this job. A later deadline belongs to a future run.
    pub async fn wait_until(self, retry_at: DateTime<Utc>) -> bool {
        let delay = (retry_at - Utc::now()).to_std().unwrap_or_default();
        let now = Instant::now();
        if delay >= self.deadline.saturating_duration_since(now) {
            return false;
        }
        sleep_until(now + delay).await;
        Instant::now() < self.deadline
    }

    #[cfg(test)]
    pub fn for_test(window: std::time::Duration) -> Self {
        Self {
            deadline: Instant::now() + window,
            first_delay: TimeDelta::milliseconds(2),
        }
    }
}

/// Double the delay on each failure, up to 30 minutes, honoring longer server cooldowns.
pub struct Backoff(TimeDelta);

impl Backoff {
    pub fn next_attempt(&mut self, server_time: Option<DateTime<Utc>>) -> DateTime<Utc> {
        let next = Utc::now() + self.0;
        self.0 = (self.0 * 2).min(TimeDelta::minutes(30));
        server_time.unwrap_or(next).max(next)
    }
}

/// Accept either HTTP representation of Retry-After and preserve it across restarts.
pub fn retry_after(headers: &HeaderMap, now: SystemTime) -> Option<DateTime<Utc>> {
    let value = headers.get(RETRY_AFTER)?.to_str().ok()?.trim();
    if let Ok(seconds) = value.parse::<u64>() {
        return DateTime::<Utc>::from(now)
            .checked_add_signed(TimeDelta::try_seconds(i64::try_from(seconds).ok()?)?);
    }
    httpdate::parse_http_date(value).ok().map(DateTime::from)
}
