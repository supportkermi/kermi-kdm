mod common;
use common::server::*;
use engine::http::{check_space, disk_info, run, HashKind, Job, Outcome};
use engine::limiter::Limiter;
use engine::probe::probe;
use engine::retry::RetryPolicy;
use engine::{EngineError, Event};
use reqwest::header::HeaderMap;
use std::path::PathBuf;
use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

const MIB: usize = 1 << 20;

fn tmp(name: &str) -> PathBuf {
    let d = std::env::temp_dir().join(format!("kdm-http-{}-{name}", std::process::id()));
    let _ = std::fs::remove_dir_all(&d);
    std::fs::create_dir_all(&d).unwrap();
    d.join("out.bin")
}

fn fast_job(url: &url::Url, path: &PathBuf) -> Job {
    let mut j = Job::new(1, url.clone(), path.clone());
    j.retry = RetryPolicy::fast();
    j
}

async fn go(job: Job, limiter: Option<u64>) -> (Result<Outcome, EngineError>, Vec<Event>) {
    let client = reqwest::Client::new();
    let info = probe(&client, &job.url, &HeaderMap::new()).await.unwrap();
    let (tx, mut rx) = mpsc::channel(10_000);
    let r = run(job, info, Arc::new(Limiter::new(limiter)), tx, CancellationToken::new()).await;
    let mut ev = Vec::new();
    while let Ok(e) = rx.try_recv() {
        ev.push(e);
    }
    (r, ev)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn parallel_matches_body() {
    let body = random_body(32 * MIB, 10);
    let (s, url) = TestServer::start(ServeOpts::new(body.clone())).await;
    let path = tmp("par");
    let (r, ev) = go(fast_job(&url, &path), None).await;
    assert!(matches!(r, Ok(Outcome::Done)), "{r:?}");
    assert_eq!(std::fs::read(&path).unwrap(), body);
    assert!(s.stats.max_active.load(Ordering::SeqCst) >= 8, "max active {}", s.stats.max_active.load(Ordering::SeqCst));
    assert!(!path.with_extension("bin.part").exists());
    assert!(ev.iter().any(|e| matches!(e, Event::Progress { .. })));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn fake_range_falls_back_single() {
    let body = random_body(6 * MIB, 11);
    let mut o = ServeOpts::new(body.clone());
    o.ranges = RangeMode::Fake;
    let (s, url) = TestServer::start(o).await;
    let path = tmp("fake");
    let (r, _) = go(fast_job(&url, &path), None).await;
    assert!(matches!(r, Ok(Outcome::Done)), "{r:?}");
    assert_eq!(std::fs::read(&path).unwrap(), body);
    assert_eq!(s.stats.max_active.load(Ordering::SeqCst), 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn chunked_single_stream() {
    let body = random_body(3 * MIB + 77, 12);
    let mut o = ServeOpts::new(body.clone());
    o.ranges = RangeMode::None;
    o.chunked = true;
    let (_s, url) = TestServer::start(o).await;
    let path = tmp("chunk");
    let (r, _) = go(fast_job(&url, &path), None).await;
    assert!(matches!(r, Ok(Outcome::Done)), "{r:?}");
    assert_eq!(std::fs::read(&path).unwrap(), body);
}

#[test]
fn no_space_fails_upfront() {
    let r = check_space(10_000_000_000, 5_000_000_000, "NTFS");
    assert!(matches!(r, Err(EngineError::NoSpace { .. })), "{r:?}");
    assert!(check_space(1_000, 5_000_000_000, "NTFS").is_ok());
}

#[test]
fn fat32_over_4g_fails_upfront() {
    let r = check_space(5 * (1 << 30), 100 * (1 << 30), "FAT32");
    assert!(matches!(r, Err(EngineError::Fat32TooBig)), "{r:?}");
    assert!(check_space(3 * (1 << 30), 100 * (1 << 30), "FAT32").is_ok());
    assert!(check_space(5 * (1 << 30), 100 * (1 << 30), "exFAT").is_ok());
}

#[test]
fn disk_info_reads_real_drive() {
    let d = std::env::temp_dir();
    let (free, fs) = disk_info(&d).unwrap();
    assert!(free > 0);
    assert!(!fs.is_empty());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn retry_recovers_from_drop() {
    let body = random_body(24 * MIB, 13);
    let mut o = ServeOpts::new(body.clone());
    o.fail_after = Some(MIB as u64);
    let (s, url) = TestServer::start(o).await;
    let path = tmp("drop");
    let (r, _) = go(fast_job(&url, &path), None).await;
    assert!(matches!(r, Ok(Outcome::Done)), "{r:?}");
    assert!(s.stats.failed_once.load(Ordering::SeqCst), "server never dropped a connection");
    assert_eq!(std::fs::read(&path).unwrap(), body);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn busy_server_still_finishes_with_fewer_conns() {
    let body = random_body(16 * MIB, 14);
    let mut o = ServeOpts::new(body.clone());
    o.max_conns = Some(4);
    let (_s, url) = TestServer::start(o).await;
    let path = tmp("busy");
    let (r, _) = go(fast_job(&url, &path), None).await;
    assert!(matches!(r, Ok(Outcome::Done)), "{r:?}");
    assert_eq!(std::fs::read(&path).unwrap(), body);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn hash_mismatch_reports() {
    let body = random_body(2 * MIB, 15);
    let (_s, url) = TestServer::start(ServeOpts::new(body)).await;
    let path = tmp("hash");
    let mut j = fast_job(&url, &path);
    j.expect_hash = Some((HashKind::Sha256, "00".repeat(32)));
    let (r, _) = go(j, None).await;
    assert!(matches!(r, Err(EngineError::HashMismatch)), "{r:?}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn hash_match_passes() {
    use sha2::Digest;
    let body = random_body(2 * MIB, 16);
    let hex: String = sha2::Sha256::digest(&body).iter().map(|b| format!("{b:02x}")).collect();
    let (_s, url) = TestServer::start(ServeOpts::new(body)).await;
    let path = tmp("hashok");
    let mut j = fast_job(&url, &path);
    j.expect_hash = Some((HashKind::Sha256, hex.to_uppercase()));
    let (r, _) = go(j, None).await;
    assert!(matches!(r, Ok(Outcome::Done)), "{r:?}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn limiter_caps_speed() {
    let body = random_body(4 * MIB, 17);
    let (_s, url) = TestServer::start(ServeOpts::new(body.clone())).await;
    let path = tmp("limit");
    let t = Instant::now();
    let (r, _) = go(fast_job(&url, &path), Some(MIB as u64)).await;
    assert!(matches!(r, Ok(Outcome::Done)), "{r:?}");
    assert!(t.elapsed() >= Duration::from_millis(3500), "took {:?}", t.elapsed());
    assert_eq!(std::fs::read(&path).unwrap(), body);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn expired_link_is_reported() {
    let body = random_body(8 * MIB, 18);
    let mut o = ServeOpts::new(body);
    o.status_after = Some((2 * MIB as u64, 403));
    let (_s, url) = TestServer::start(o).await;
    let path = tmp("exp");
    let mut j = fast_job(&url, &path);
    j.conns = 2;
    let client = reqwest::Client::new();
    let info = probe(&client, &url, &HeaderMap::new()).await.unwrap();
    // make the first worker requests come in after the threshold by pre-spending it
    let _ = client.get(url.clone()).header("range", format!("bytes=0-{}", 2 * MIB)).send().await.unwrap().bytes().await;
    let (tx, _rx) = mpsc::channel(1000);
    let r = run(j, info, Arc::new(Limiter::new(None)), tx, CancellationToken::new()).await;
    assert!(matches!(r, Err(EngineError::LinkExpired)), "{r:?}");
}
