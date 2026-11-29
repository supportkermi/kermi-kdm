//! Backoff between attempts of one segment.

use std::time::Duration;

#[derive(Debug, Clone)]
pub struct RetryPolicy {
    pub delays: Vec<Duration>,
}

impl Default for RetryPolicy {
    /// 1-2-4-8-16-30 s, then 30 s, 10 tries in all.
    fn default() -> Self {
        let s = [1u64, 2, 4, 8, 16, 30, 30, 30, 30, 30];
        Self { delays: s.iter().map(|&x| Duration::from_secs(x)).collect() }
    }
}

impl RetryPolicy {
    /// Same number of tries with 20 ms gaps, for tests.
    pub fn fast() -> Self {
        Self { delays: vec![Duration::from_millis(20); 10] }
    }

    /// Delay before retry number `attempt` (0-based), or `None` when out of tries.
    pub fn delay(&self, attempt: usize) -> Option<Duration> {
        self.delays.get(attempt).copied()
    }
}
