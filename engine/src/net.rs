//! Is the internet there? A download whose connections fail while the machine is offline waits here
//! for the connection to come back instead of burning its retries and ending as Failed.

use std::sync::atomic::{AtomicU8, Ordering};
use std::time::Duration;
use tokio::net::TcpStream;
use tokio_util::sync::CancellationToken;

/// 0 = real check, 1 = pretend offline, 2 = pretend online (tests).
static FORCE: AtomicU8 = AtomicU8::new(0);

/// Tests only: `Some(false)` makes every check say offline until `force(None)`.
pub fn force(online: Option<bool>) {
    FORCE.store(
        match online {
            None => 0,
            Some(false) => 1,
            Some(true) => 2,
        },
        Ordering::SeqCst,
    );
}

/// Big anycast resolvers on 443: at least one answers on any working connection.
const PROBES: [&str; 4] = ["1.1.1.1:443", "8.8.8.8:443", "9.9.9.9:443", "208.67.222.222:443"];

/// True when the download's own server or any public probe accepts a TCP connection within 4 s.
/// `host` is "name:port" (IPv6 in brackets), as `url::Url` gives it.
pub async fn online(host: Option<String>) -> bool {
    match FORCE.load(Ordering::SeqCst) {
        1 => return false,
        2 => return true,
        _ => {}
    }
    let mut set = tokio::task::JoinSet::new();
    for t in PROBES.iter().map(|s| s.to_string()).chain(host) {
        set.spawn(async move { matches!(tokio::time::timeout(Duration::from_secs(4), TcpStream::connect(t)).await, Ok(Ok(_))) });
    }
    while let Some(r) = set.join_next().await {
        if r.unwrap_or(false) {
            return true;
        }
    }
    false
}

/// "host:port" of a URL, for `online`.
pub fn host_of(url: &url::Url) -> Option<String> {
    Some(format!("{}:{}", url.host_str()?, url.port_or_known_default()?))
}

/// Wait until `online` says yes. False when cancelled first.
pub async fn wait_online(host: Option<String>, cancel: &CancellationToken) -> bool {
    let gap = if FORCE.load(Ordering::SeqCst) == 0 { Duration::from_secs(3) } else { Duration::from_millis(100) };
    loop {
        if online(host.clone()).await {
            return true;
        }
        tokio::select! {
            _ = tokio::time::sleep(gap) => {}
            _ = cancel.cancelled() => return false,
        }
    }
}
