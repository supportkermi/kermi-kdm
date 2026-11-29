//! Token bucket shared by every connection of every download.

use std::sync::Mutex;
use std::time::{Duration, Instant};

pub struct Limiter {
    inner: Mutex<State>,
}

struct State {
    rate: Option<u64>,
    tokens: f64,
    last: Instant,
}

impl Limiter {
    /// `None` = unlimited. The bucket starts empty and holds at most one second of tokens.
    pub fn new(bytes_per_sec: Option<u64>) -> Self {
        Self { inner: Mutex::new(State { rate: bytes_per_sec, tokens: 0.0, last: Instant::now() }) }
    }

    pub fn set_rate(&self, bytes_per_sec: Option<u64>) {
        let mut s = self.inner.lock().unwrap();
        s.rate = bytes_per_sec;
        s.tokens = s.tokens.min(bytes_per_sec.unwrap_or(0) as f64);
        s.last = Instant::now();
    }

    pub fn rate(&self) -> Option<u64> {
        self.inner.lock().unwrap().rate
    }

    /// Spend `n` bytes; sleeps when the bucket is in debt.
    pub async fn take(&self, n: usize) {
        let wait = {
            let mut s = self.inner.lock().unwrap();
            let Some(rate) = s.rate.filter(|&r| r > 0) else { return };
            let now = Instant::now();
            let rate = rate as f64;
            s.tokens = (s.tokens + now.duration_since(s.last).as_secs_f64() * rate).min(rate);
            s.last = now;
            s.tokens -= n as f64;
            if s.tokens >= 0.0 { Duration::ZERO } else { Duration::from_secs_f64(-s.tokens / rate) }
        };
        if !wait.is_zero() {
            tokio::time::sleep(wait).await;
        }
    }
}
