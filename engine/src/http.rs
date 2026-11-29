//! Segmented HTTP download: many connections write straight into their place in one preallocated file,
//! so there is no merge step. Servers without range support get one plain stream.

use crate::limiter::Limiter;
use crate::plan::Plan;
use crate::probe::RemoteInfo;
use crate::retry::RetryPolicy;
use crate::state::{self, Sidecar};
use crate::{DownloadId, EngineError, Event, JobState};
use futures_util::StreamExt;
use reqwest::header::{self, HeaderMap};
use sha2::Digest;
use std::fs::{File, OpenOptions};
use std::io::{Read, Write};
use std::os::windows::fs::FileExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU16, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;
use url::Url;

pub const MIN_SEG: u64 = 1 << 20;
const PIECE: usize = 256 * 1024;
const GIB4: u64 = 4 * (1 << 30);

#[derive(Debug, Clone, PartialEq)]
pub enum HashKind {
    Sha256,
}

#[derive(Debug, Clone)]
pub struct Job {
    pub id: DownloadId,
    pub url: Url,
    pub headers: HeaderMap,
    pub path: PathBuf,
    pub conns: u16,
    pub expect_hash: Option<(HashKind, String)>,
    pub retry: RetryPolicy,
}

impl Job {
    pub fn new(id: DownloadId, url: Url, path: PathBuf) -> Job {
        Job { id, url, headers: HeaderMap::new(), path, conns: 16, expect_hash: None, retry: RetryPolicy::default() }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub enum Outcome {
    Done,
    Cancelled,
}

/// Where the bytes go until the download is complete.
pub fn part_path(path: &Path) -> PathBuf {
    let mut s = path.as_os_str().to_owned();
    s.push(".part");
    PathBuf::from(s)
}

/// Refuse before downloading anything: FAT32 cannot hold 4 GiB files; keep 64 MiB of headroom.
pub fn check_space(size: u64, free: u64, fs: &str) -> Result<(), EngineError> {
    if fs.eq_ignore_ascii_case("FAT32") || fs.eq_ignore_ascii_case("FAT") {
        if size >= GIB4 {
            return Err(EngineError::Fat32TooBig);
        }
    }
    let need = size + (64 << 20);
    if free < need {
        return Err(EngineError::NoSpace { need: size, free });
    }
    Ok(())
}

fn wide(p: &Path) -> Vec<u16> {
    use std::os::windows::ffi::OsStrExt;
    p.as_os_str().encode_wide().chain(Some(0)).collect()
}

/// Free bytes for this user and the file system name ("NTFS", "FAT32", "exFAT") of the drive holding `dir`.
pub fn disk_info(dir: &Path) -> std::io::Result<(u64, String)> {
    use windows::core::PCWSTR;
    use windows::Win32::Storage::FileSystem::{GetDiskFreeSpaceExW, GetVolumeInformationW, GetVolumePathNameW};
    let w = wide(dir);
    let mut free = 0u64;
    let mut root = [0u16; 300];
    let mut fs = [0u16; 64];
    unsafe {
        GetDiskFreeSpaceExW(PCWSTR(w.as_ptr()), Some(&mut free), None, None).map_err(std::io::Error::other)?;
        GetVolumePathNameW(PCWSTR(w.as_ptr()), &mut root).map_err(std::io::Error::other)?;
        GetVolumeInformationW(PCWSTR(root.as_ptr()), None, None, None, None, Some(&mut fs))
            .map_err(std::io::Error::other)?;
    }
    let n = fs.iter().position(|&c| c == 0).unwrap_or(fs.len());
    Ok((free, String::from_utf16_lossy(&fs[..n])))
}

/// Sparse files skip NTFS zero-filling when a far segment is written first. Best effort.
fn set_sparse(f: &File) {
    use std::os::windows::io::AsRawHandle;
    use windows::Win32::Foundation::HANDLE;
    use windows::Win32::System::IO::DeviceIoControl;
    use windows::Win32::System::Ioctl::FSCTL_SET_SPARSE;
    let mut ret = 0u32;
    unsafe {
        let _ = DeviceIoControl(HANDLE(f.as_raw_handle()), FSCTL_SET_SPARSE, None, 0, None, 0, Some(&mut ret), None);
    }
}

/// Why one attempt stopped.
enum Fail {
    /// Try again after the backoff.
    Retry(String),
    /// 429/503: the server wants fewer connections.
    Busy,
    /// Stop the whole download.
    Fatal(EngineError),
}

fn classify(status: u16) -> Fail {
    match status {
        401 | 403 | 410 => Fail::Fatal(EngineError::LinkExpired),
        429 | 503 => Fail::Busy,
        500..=599 => Fail::Retry(format!("server error {status}")),
        s => Fail::Fatal(EngineError::Status(s)),
    }
}

fn client() -> Result<reqwest::Client, EngineError> {
    // HTTP/1.1 only: over HTTP/2 all "connections" would share one TCP stream and gain nothing.
    Ok(reqwest::Client::builder().http1_only().connect_timeout(Duration::from_secs(20)).build()?)
}

async fn sleep_or_cancel(d: Duration, cancel: &CancellationToken) -> bool {
    tokio::select! { _ = tokio::time::sleep(d) => true, _ = cancel.cancelled() => false }
}

pub async fn run(
    job: Job,
    info: RemoteInfo,
    limiter: Arc<Limiter>,
    events: mpsc::Sender<Event>,
    cancel: CancellationToken,
) -> Result<Outcome, EngineError> {
    let dir = job.path.parent().map(Path::to_path_buf).unwrap_or_else(|| PathBuf::from("."));
    std::fs::create_dir_all(&dir)?;
    if let Ok((free, fs)) = disk_info(&dir) {
        check_space(info.size.unwrap_or(0), free, &fs)?;
    }
    let _ = events.try_send(Event::State { id: job.id, state: JobState::Running });
    let part = part_path(&job.path);
    let out = match (info.ranges, info.size) {
        (true, Some(size)) if size > 0 => {
            let plan = match state::load(&job.path) {
                Some(sc) if part.exists() && state::can_replace_url(&sc, &info) => {
                    Plan { size, segs: sc.segs, min_seg: MIN_SEG }
                }
                _ => {
                    let _ = std::fs::remove_file(&part);
                    Plan::new(size, job.conns, MIN_SEG)
                }
            };
            let meta = Sidecar::new(&job.url, &info, Vec::new());
            parallel(&job, plan, &part, Some(meta), limiter, &events, &cancel).await?
        }
        _ => {
            state::remove(&job.path);
            single(&job, info.size, &part, limiter, &events, &cancel).await?
        }
    };
    if out == Outcome::Cancelled {
        return Ok(out);
    }
    finish(&job, &part, &events)?;
    state::remove(&job.path);
    Ok(Outcome::Done)
}

/// Verify the checksum if one was given, then move `.part` into place.
pub(crate) fn finish(job: &Job, part: &Path, events: &mpsc::Sender<Event>) -> Result<(), EngineError> {
    if let Some((HashKind::Sha256, want)) = &job.expect_hash {
        let _ = events.try_send(Event::State { id: job.id, state: JobState::Verifying });
        let mut f = File::open(part)?;
        let mut h = sha2::Sha256::new();
        let mut buf = vec![0u8; 1 << 20];
        loop {
            let n = f.read(&mut buf)?;
            if n == 0 {
                break;
            }
            h.update(&buf[..n]);
        }
        let got: String = h.finalize().iter().map(|b| format!("{b:02x}")).collect();
        if !got.eq_ignore_ascii_case(want.trim()) {
            return Err(EngineError::HashMismatch);
        }
    }
    std::fs::rename(part, &job.path)?;
    let _ = events.try_send(Event::State { id: job.id, state: JobState::Done });
    Ok(())
}

struct Shared {
    plan: Plan,
    busy: Vec<bool>,
}

struct Ctx {
    job: Job,
    meta: Option<Sidecar>,
    client: reqwest::Client,
    file: File,
    shared: Mutex<Shared>,
    limiter: Arc<Limiter>,
    active: AtomicU16,
    bytes: AtomicU64,
    cancel: CancellationToken,
}

/// Run until every segment is written. `plan` may come from a resume sidecar.
pub(crate) async fn parallel(
    job: &Job,
    plan: Plan,
    part: &Path,
    meta: Option<Sidecar>,
    limiter: Arc<Limiter>,
    events: &mpsc::Sender<Event>,
    cancel: &CancellationToken,
) -> Result<Outcome, EngineError> {
    let file = OpenOptions::new().create(true).read(true).write(true).truncate(false).open(part)?;
    set_sparse(&file);
    if file.metadata()?.len() != plan.size {
        file.set_len(plan.size)?;
    }
    let n = plan.segs.len();
    let ctx = Arc::new(Ctx {
        job: job.clone(),
        meta,
        client: client()?,
        file,
        shared: Mutex::new(Shared { plan, busy: vec![false; n] }),
        limiter,
        active: AtomicU16::new(0),
        bytes: AtomicU64::new(0),
        cancel: cancel.child_token(),
    });
    let ticker = tokio::spawn(tick(ctx.clone(), events.clone()));
    let mut set = tokio::task::JoinSet::new();
    for _ in 0..job.conns.max(1) {
        set.spawn(worker(ctx.clone()));
    }
    let mut errors = Vec::new();
    while let Some(r) = set.join_next().await {
        if let Ok(Err(e)) = r {
            ctx.cancel.cancel(); // one fatal error stops the rest
            errors.push(e);
        }
    }
    ticker.abort();
    let _ = ticker.await; // it holds the file open until it is really gone
    send_progress(&ctx, events, 0);
    save_sidecar(&ctx);
    if cancel.is_cancelled() {
        return Ok(Outcome::Cancelled);
    }
    if let Some(i) = errors.iter().position(|e| matches!(e, EngineError::LinkExpired)) {
        return Err(errors.swap_remove(i));
    }
    if let Some(e) = errors.into_iter().next() {
        return Err(e);
    }
    if !ctx.shared.lock().unwrap().plan.done() {
        return Err(EngineError::Other("some parts could not be downloaded".into()));
    }
    Ok(Outcome::Done)
}

pub(crate) fn snapshot(ctx_plan: &Plan) -> Vec<(u64, u64, u64)> {
    ctx_plan.segs.iter().map(|s| (s.start, s.end, s.pos)).collect()
}

fn send_progress(ctx: &Ctx, events: &mpsc::Sender<Event>, speed: u64) {
    let (done, size, segs) = {
        let s = ctx.shared.lock().unwrap();
        (s.plan.size - s.plan.remaining(), s.plan.size, snapshot(&s.plan))
    };
    let id = ctx.job.id;
    let _ = events.try_send(Event::Progress { id, done, size: Some(size), speed, conns: ctx.active.load(Ordering::Relaxed) });
    let _ = events.try_send(Event::Segments { id, segs });
}

async fn tick(ctx: Arc<Ctx>, events: mpsc::Sender<Event>) {
    let mut last = ctx.bytes.load(Ordering::Relaxed);
    let mut ema = 0f64;
    let mut n = 0u32;
    loop {
        tokio::time::sleep(Duration::from_millis(250)).await;
        let now = ctx.bytes.load(Ordering::Relaxed);
        let inst = (now - last) as f64 * 4.0;
        last = now;
        ema = if ema == 0.0 { inst } else { ema * 0.7 + inst * 0.3 };
        n += 1;
        if n % 4 == 0 {
            send_progress(&ctx, &events, ema as u64);
            save_sidecar(&ctx);
        } else {
            let (done, size) = {
                let s = ctx.shared.lock().unwrap();
                (s.plan.size - s.plan.remaining(), s.plan.size)
            };
            let conns = ctx.active.load(Ordering::Relaxed);
            let _ = events.try_send(Event::Progress { id: ctx.job.id, done, size: Some(size), speed: ema as u64, conns });
        }
    }
}

fn save_sidecar(ctx: &Ctx) {
    let Some(meta) = &ctx.meta else { return };
    let segs = ctx.shared.lock().unwrap().plan.segs.clone();
    let _ = state::save(&ctx.job.path, &Sidecar { segs, ..meta.clone() });
}

/// Take a free segment, or steal half of the biggest one.
fn claim(ctx: &Ctx) -> Option<usize> {
    let mut s = ctx.shared.lock().unwrap();
    let Shared { plan, busy } = &mut *s;
    if let Some(i) = (0..plan.segs.len()).find(|&i| !busy[i] && plan.segs[i].remaining() > 0) {
        busy[i] = true;
        return Some(i);
    }
    let i = plan.steal()?;
    busy.push(true);
    Some(i)
}

async fn worker(ctx: Arc<Ctx>) -> Result<(), EngineError> {
    while let Some(i) = claim(&ctx) {
        ctx.active.fetch_add(1, Ordering::Relaxed);
        let r = segment(&ctx, i).await;
        ctx.active.fetch_sub(1, Ordering::Relaxed);
        ctx.shared.lock().unwrap().busy[i] = false;
        match r {
            Ok(()) => {}
            Err(None) => return Ok(()), // gave the slot up (busy server or cancelled)
            Err(Some(e)) => return Err(e),
        }
    }
    Ok(())
}

/// Download one segment with retries. `Err(None)` = this worker should stop quietly.
async fn segment(ctx: &Ctx, i: usize) -> Result<(), Option<EngineError>> {
    let mut attempt = 0;
    loop {
        if ctx.cancel.is_cancelled() {
            return Err(None);
        }
        let before = ctx.shared.lock().unwrap().plan.segs[i].pos;
        let fail = match fetch(ctx, i).await {
            Ok(()) => return Ok(()),
            Err(f) => f,
        };
        if ctx.shared.lock().unwrap().plan.segs[i].pos > before {
            attempt = 0; // progress was made, so the connection is fine
        }
        match fail {
            Fail::Fatal(e) => return Err(Some(e)),
            // Another connection keeps the download alive: this one leaves, so the server gets fewer.
            Fail::Busy if ctx.active.load(Ordering::Relaxed) > 1 => return Err(None),
            Fail::Busy | Fail::Retry(_) => {
                let Some(d) = ctx.job.retry.delay(attempt) else {
                    let why = if let Fail::Retry(w) = fail { w } else { "server busy".into() };
                    return Err(Some(EngineError::Other(why)));
                };
                attempt += 1;
                if !sleep_or_cancel(d, &ctx.cancel).await {
                    return Err(None);
                }
            }
        }
    }
}

async fn fetch(ctx: &Ctx, i: usize) -> Result<(), Fail> {
    let (pos, end) = {
        let s = ctx.shared.lock().unwrap();
        (s.plan.segs[i].pos, s.plan.segs[i].end)
    };
    if pos >= end {
        return Ok(());
    }
    let req = ctx.client.get(ctx.job.url.clone()).headers(ctx.job.headers.clone()).header(header::RANGE, format!("bytes={pos}-{}", end - 1));
    let resp = tokio::select! {
        r = req.send() => r.map_err(|e| Fail::Retry(e.to_string()))?,
        _ = ctx.cancel.cancelled() => return Err(Fail::Retry("cancelled".into())),
    };
    let status = resp.status().as_u16();
    if status == 200 {
        return Err(Fail::Fatal(EngineError::Other("the server stopped honouring ranges".into())));
    }
    if status != 206 {
        return Err(classify(status));
    }
    let starts_ok = resp
        .headers()
        .get(header::CONTENT_RANGE)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.strip_prefix("bytes "))
        .and_then(|v| v.split('-').next())
        .and_then(|v| v.parse::<u64>().ok())
        == Some(pos);
    if !starts_ok {
        return Err(Fail::Fatal(EngineError::Other("the server sent the wrong part".into())));
    }
    let mut stream = resp.bytes_stream();
    loop {
        let chunk = tokio::select! {
            c = stream.next() => c,
            _ = ctx.cancel.cancelled() => return Err(Fail::Retry("cancelled".into())),
        };
        let Some(chunk) = chunk else { break };
        let chunk = chunk.map_err(|e| Fail::Retry(e.to_string()))?;
        for piece in chunk.chunks(PIECE) {
            tokio::select! {
                _ = ctx.limiter.take(piece.len()) => {}
                _ = ctx.cancel.cancelled() => return Err(Fail::Retry("cancelled".into())),
            }
            let (pos, end) = {
                let s = ctx.shared.lock().unwrap();
                (s.plan.segs[i].pos, s.plan.segs[i].end)
            };
            let n = (piece.len() as u64).min(end.saturating_sub(pos)) as usize;
            write_at(&ctx.file, &piece[..n], pos).map_err(|e| Fail::Fatal(e.into()))?;
            let mut s = ctx.shared.lock().unwrap();
            let seg = &mut s.plan.segs[i];
            seg.pos = (seg.pos + n as u64).min(seg.end);
            ctx.bytes.fetch_add(n as u64, Ordering::Relaxed);
            if seg.pos >= seg.end {
                return Ok(()); // our end may have moved closer after a steal
            }
        }
    }
    Err(Fail::Retry("connection closed early".into()))
}

fn write_at(f: &File, mut buf: &[u8], mut off: u64) -> std::io::Result<()> {
    while !buf.is_empty() {
        let n = f.seek_write(buf, off)?;
        buf = &buf[n..];
        off += n as u64;
    }
    Ok(())
}

/// One plain stream for servers that cannot do ranges. A broken stream starts over from zero.
async fn single(
    job: &Job,
    size: Option<u64>,
    part: &Path,
    limiter: Arc<Limiter>,
    events: &mpsc::Sender<Event>,
    cancel: &CancellationToken,
) -> Result<Outcome, EngineError> {
    let client = client()?;
    let mut attempt = 0;
    loop {
        let mut file = File::create(part)?;
        let mut done = 0u64;
        let r: Result<(), Fail> = async {
            let resp = tokio::select! {
                r = client.get(job.url.clone()).headers(job.headers.clone()).send() => r.map_err(|e| Fail::Retry(e.to_string()))?,
                _ = cancel.cancelled() => return Ok(()),
            };
            let st = resp.status().as_u16();
            if !(200..300).contains(&st) {
                return Err(classify(st));
            }
            let mut stream = resp.bytes_stream();
            let mut last = std::time::Instant::now();
            let mut last_done = 0u64;
            loop {
                let c = tokio::select! { c = stream.next() => c, _ = cancel.cancelled() => return Ok(()) };
                let Some(c) = c else { break };
                let c = c.map_err(|e| Fail::Retry(e.to_string()))?;
                limiter.take(c.len()).await;
                file.write_all(&c).map_err(|e| Fail::Fatal(e.into()))?;
                done += c.len() as u64;
                if last.elapsed() >= Duration::from_millis(250) {
                    let speed = ((done - last_done) as f64 / last.elapsed().as_secs_f64()) as u64;
                    let _ = events.try_send(Event::Progress { id: job.id, done, size, speed, conns: 1 });
                    last = std::time::Instant::now();
                    last_done = done;
                }
            }
            if size.is_some_and(|s| done < s) {
                return Err(Fail::Retry("connection closed early".into()));
            }
            Ok(())
        }
        .await;
        if cancel.is_cancelled() {
            return Ok(Outcome::Cancelled);
        }
        match r {
            Ok(()) => {
                file.flush()?;
                let _ = events.try_send(Event::Progress { id: job.id, done, size: size.or(Some(done)), speed: 0, conns: 0 });
                return Ok(Outcome::Done);
            }
            Err(Fail::Fatal(e)) => return Err(e),
            Err(Fail::Busy) | Err(Fail::Retry(_)) => {
                let Some(d) = job.retry.delay(attempt) else {
                    return Err(EngineError::Other("download kept failing".into()));
                };
                attempt += 1;
                if !sleep_or_cancel(d, cancel).await {
                    return Ok(Outcome::Cancelled);
                }
            }
        }
    }
}
