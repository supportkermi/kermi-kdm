//! Minimal HTTP/1.1 test server with controllable range behaviour.
#![allow(dead_code)]

use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::Arc;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};

#[derive(Clone, Copy, PartialEq, Debug)]
pub enum RangeMode {
    /// Honours `Range` with 206.
    Real,
    /// Ignores `Range`, no `Accept-Ranges`.
    None,
    /// Advertises `Accept-Ranges: bytes` but answers 200 with the full body.
    Fake,
}

#[derive(Clone)]
pub struct ServeOpts {
    pub body: Arc<Vec<u8>>,
    pub ranges: RangeMode,
    pub chunked: bool,
    /// Drop ONE connection after it has written this many bytes of body (once per server).
    pub fail_after: Option<u64>,
    /// After this many body bytes in total, every new request gets this status.
    pub status_after: Option<(u64, u16)>,
    pub content_disposition: Option<String>,
    pub etag: Option<String>,
    pub last_modified: Option<String>,
    /// Requests without this exact cookie header value get 403.
    pub require_cookie: Option<String>,
    /// Max simultaneous connections the server serves; extra ones get 503.
    pub max_conns: Option<usize>,
    /// Served as text/html for paths ending in `.html` (a page with download links).
    pub html: Option<String>,
    /// Signed-link mode: `status_after` only hits requests carrying the first `token=` ever seen.
    pub expire_first_token: bool,
}

impl ServeOpts {
    pub fn new(body: Vec<u8>) -> Self {
        Self {
            body: Arc::new(body),
            ranges: RangeMode::Real,
            chunked: false,
            fail_after: None,
            status_after: None,
            content_disposition: None,
            etag: Some("\"v1\"".into()),
            last_modified: None,
            require_cookie: None,
            max_conns: None,
            html: None,
            expire_first_token: false,
        }
    }
}

#[derive(Default)]
pub struct Stats {
    pub requests: AtomicUsize,
    pub active: AtomicUsize,
    pub max_active: AtomicUsize,
    pub body_bytes: AtomicU64,
    pub failed_once: AtomicBool,
    pub first_token: std::sync::Mutex<Option<String>>,
}

pub struct TestServer {
    pub stats: Arc<Stats>,
    pub opts: Arc<std::sync::Mutex<ServeOpts>>,
    task: tokio::task::JoinHandle<()>,
}

impl Drop for TestServer {
    fn drop(&mut self) {
        self.task.abort();
    }
}

pub fn random_body(len: usize, seed: u64) -> Vec<u8> {
    let mut x = seed.wrapping_mul(0x9E3779B97F4A7C15) | 1;
    (0..len)
        .map(|_| {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            x as u8
        })
        .collect()
}

impl TestServer {
    pub async fn start(opts: ServeOpts) -> (TestServer, url::Url) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let stats = Arc::new(Stats::default());
        let opts = Arc::new(std::sync::Mutex::new(opts));
        let (s2, o2) = (stats.clone(), opts.clone());
        let task = tokio::spawn(async move {
            loop {
                let Ok((sock, _)) = listener.accept().await else { break };
                let (s3, o3) = (s2.clone(), o2.clone());
                tokio::spawn(async move {
                    let _ = handle(sock, s3, o3).await;
                });
            }
        });
        let url = url::Url::parse(&format!("http://{addr}/files/test.bin")).unwrap();
        (TestServer { stats, opts, task }, url)
    }

    pub fn set(&self, f: impl FnOnce(&mut ServeOpts)) {
        f(&mut self.opts.lock().unwrap());
    }
}

struct ActiveGuard(Arc<Stats>);
impl Drop for ActiveGuard {
    fn drop(&mut self) {
        self.0.active.fetch_sub(1, Ordering::SeqCst);
    }
}

async fn handle(mut sock: TcpStream, stats: Arc<Stats>, opts: Arc<std::sync::Mutex<ServeOpts>>) -> std::io::Result<()> {
    let mut buf = Vec::new();
    let mut tmp = [0u8; 4096];
    loop {
        let n = sock.read(&mut tmp).await?;
        if n == 0 {
            return Ok(());
        }
        buf.extend_from_slice(&tmp[..n]);
        if buf.windows(4).any(|w| w == b"\r\n\r\n") {
            break;
        }
    }
    let head = String::from_utf8_lossy(&buf).to_string();
    let mut lines = head.split("\r\n");
    let req_line = lines.next().unwrap_or("");
    let is_head = req_line.starts_with("HEAD");
    let target = req_line.split(' ').nth(1).unwrap_or("/").to_string();
    let token = target.split_once('?').and_then(|(_, q)| q.split('&').find_map(|kv| kv.strip_prefix("token="))).map(str::to_string);
    let mut range: Option<String> = None;
    let mut cookie: Option<String> = None;
    for l in lines {
        if let Some((k, v)) = l.split_once(':') {
            let k = k.trim().to_ascii_lowercase();
            if k == "range" {
                range = Some(v.trim().to_string());
            } else if k == "cookie" {
                cookie = Some(v.trim().to_string());
            }
        }
    }
    let o = opts.lock().unwrap().clone();
    if let Some(page) = &o.html {
        if target.split('?').next().unwrap_or("").ends_with(".html") {
            let b = page.as_bytes();
            sock.write_all(format!("HTTP/1.1 200 OK\r\ncontent-type: text/html; charset=utf-8\r\ncontent-length: {}\r\nconnection: close\r\n\r\n", b.len()).as_bytes()).await?;
            sock.write_all(b).await?;
            return Ok(());
        }
    }
    let signed_old = if o.expire_first_token {
        let mut ft = stats.first_token.lock().unwrap();
        if ft.is_none() {
            *ft = token.clone();
        }
        token.is_some() && *ft == token
    } else {
        true
    };
    stats.requests.fetch_add(1, Ordering::SeqCst);
    let now = stats.active.fetch_add(1, Ordering::SeqCst) + 1;
    let _g = ActiveGuard(stats.clone());
    stats.max_active.fetch_max(now, Ordering::SeqCst);

    let simple = |code: u16, text: &str| format!("HTTP/1.1 {code} {text}\r\ncontent-length: 0\r\nconnection: close\r\n\r\n");
    if let Some(max) = o.max_conns {
        if now > max {
            sock.write_all(simple(503, "Busy").as_bytes()).await?;
            return Ok(());
        }
    }
    if let Some(need) = &o.require_cookie {
        if cookie.as_deref() != Some(need.as_str()) {
            sock.write_all(simple(403, "Forbidden").as_bytes()).await?;
            return Ok(());
        }
    }
    if let Some((after, code)) = o.status_after {
        if signed_old && stats.body_bytes.load(Ordering::SeqCst) >= after {
            sock.write_all(simple(code, "Nope").as_bytes()).await?;
            return Ok(());
        }
    }

    let total = o.body.len() as u64;
    let (mut start, mut end) = (0u64, total); // end exclusive
    let mut partial = false;
    if o.ranges == RangeMode::Real {
        if let Some(r) = range.as_deref().and_then(|r| r.strip_prefix("bytes=")) {
            let (a, b) = r.split_once('-').unwrap_or((r, ""));
            start = a.parse().unwrap_or(0);
            end = if b.is_empty() { total } else { (b.parse::<u64>().unwrap_or(total - 1) + 1).min(total) };
            if start >= total {
                sock.write_all(format!("HTTP/1.1 416 Range Not Satisfiable\r\ncontent-range: bytes */{total}\r\ncontent-length: 0\r\nconnection: close\r\n\r\n").as_bytes()).await?;
                return Ok(());
            }
            partial = true;
        }
    }
    let mut h = String::new();
    if partial {
        h.push_str("HTTP/1.1 206 Partial Content\r\n");
        h.push_str(&format!("content-range: bytes {}-{}/{}\r\n", start, end - 1, total));
    } else {
        h.push_str("HTTP/1.1 200 OK\r\n");
    }
    if o.ranges != RangeMode::None {
        h.push_str("accept-ranges: bytes\r\n");
    }
    if let Some(cd) = &o.content_disposition {
        h.push_str(&format!("content-disposition: {cd}\r\n"));
    }
    if let Some(e) = &o.etag {
        h.push_str(&format!("etag: {e}\r\n"));
    }
    if let Some(lm) = &o.last_modified {
        h.push_str(&format!("last-modified: {lm}\r\n"));
    }
    h.push_str("content-type: application/octet-stream\r\nconnection: close\r\n");
    if o.chunked {
        h.push_str("transfer-encoding: chunked\r\n\r\n");
    } else {
        h.push_str(&format!("content-length: {}\r\n\r\n", end - start));
    }
    sock.write_all(h.as_bytes()).await?;
    if is_head {
        return Ok(());
    }
    let mut pos = start;
    let mut written_here = 0u64;
    while pos < end {
        let n = (end - pos).min(64 * 1024);
        if let Some(limit) = o.fail_after {
            if written_here + n > limit && !stats.failed_once.swap(true, Ordering::SeqCst) {
                return Ok(()); // drop connection mid-body
            }
        }
        if let Some((after, _)) = o.status_after {
            if signed_old && stats.body_bytes.load(Ordering::SeqCst) >= after {
                return Ok(()); // the link expired mid-transfer: drop, retries will see the status
            }
        }
        let chunk = &o.body[pos as usize..(pos + n) as usize];
        if o.chunked {
            sock.write_all(format!("{:x}\r\n", n).as_bytes()).await?;
            sock.write_all(chunk).await?;
            sock.write_all(b"\r\n").await?;
        } else {
            sock.write_all(chunk).await?;
        }
        pos += n;
        written_here += n;
        stats.body_bytes.fetch_add(n, Ordering::SeqCst);
        tokio::task::yield_now().await;
    }
    if o.chunked {
        sock.write_all(b"0\r\n\r\n").await?;
    }
    sock.flush().await?;
    Ok(())
}
