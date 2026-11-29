mod common;
use common::server::*;
use engine::http::{part_path, run, Job, Outcome};
use engine::limiter::Limiter;
use engine::probe::{probe, RemoteInfo};
use engine::retry::RetryPolicy;
use engine::state::{can_replace_url, load, sidecar_path};
use engine::{EngineError, Event};
use reqwest::header::HeaderMap;
use std::path::PathBuf;
use std::sync::atomic::Ordering;
use std::sync::Arc;
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

const MIB: usize = 1 << 20;

fn tmp(name: &str) -> PathBuf {
    let d = std::env::temp_dir().join(format!("kdm-res-{}-{name}", std::process::id()));
    let _ = std::fs::remove_dir_all(&d);
    std::fs::create_dir_all(&d).unwrap();
    d.join("out.bin")
}

fn job(url: &url::Url, path: &PathBuf) -> Job {
    let mut j = Job::new(1, url.clone(), path.clone());
    j.retry = RetryPolicy::fast();
    j
}

async fn info(url: &url::Url) -> RemoteInfo {
    probe(&reqwest::Client::new(), url, &HeaderMap::new()).await.unwrap()
}

/// Run with a speed limit and cancel once at least `frac` of the file is written.
async fn run_until(url: &url::Url, path: &PathBuf, frac: f64, size: usize) -> Result<Outcome, EngineError> {
    let (tx, mut rx) = mpsc::channel(10_000);
    let cancel = CancellationToken::new();
    let c2 = cancel.clone();
    let watch = tokio::spawn(async move {
        while let Some(e) = rx.recv().await {
            if let Event::Progress { done, .. } = e {
                if done as f64 >= frac * size as f64 {
                    c2.cancel();
                }
            }
        }
    });
    let r = run(job(url, path), info(url).await, Arc::new(Limiter::new(Some(16 * MIB as u64))), tx, cancel).await;
    watch.abort();
    r
}

async fn run_full(url: &url::Url, path: &PathBuf) -> Result<Outcome, EngineError> {
    let (tx, _rx) = mpsc::channel(10_000);
    run(job(url, path), info(url).await, Arc::new(Limiter::new(None)), tx, CancellationToken::new()).await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn resume_after_cancel_downloads_only_rest() {
    let body = random_body(32 * MIB, 20);
    let (s, url) = TestServer::start(ServeOpts::new(body.clone())).await;
    let path = tmp("resume");
    assert_eq!(run_until(&url, &path, 0.5, body.len()).await.unwrap(), Outcome::Cancelled);
    let sc = load(&path).expect("sidecar written on cancel");
    assert!(sc.segs.iter().map(|s| s.pos - s.start).sum::<u64>() >= (body.len() / 2) as u64);
    let first = s.stats.body_bytes.load(Ordering::SeqCst);
    assert_eq!(run_full(&url, &path).await.unwrap(), Outcome::Done);
    let second = s.stats.body_bytes.load(Ordering::SeqCst) - first;
    assert!((second as f64) < 0.6 * body.len() as f64, "second run fetched {second}");
    assert_eq!(std::fs::read(&path).unwrap(), body);
    assert!(!sidecar_path(&path).exists());
    assert!(!part_path(&path).exists());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn resume_etag_changed_restarts() {
    let body = random_body(16 * MIB, 21);
    let (s, url) = TestServer::start(ServeOpts::new(body.clone())).await;
    let path = tmp("etag");
    assert_eq!(run_until(&url, &path, 0.4, body.len()).await.unwrap(), Outcome::Cancelled);
    let body2 = random_body(16 * MIB, 22);
    s.set(|o| {
        o.body = Arc::new(body2.clone());
        o.etag = Some("\"v2\"".into());
    });
    assert_eq!(run_full(&url, &path).await.unwrap(), Outcome::Done);
    assert_eq!(std::fs::read(&path).unwrap(), body2);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn expired_link_pauses() {
    let body = random_body(24 * MIB, 23);
    let mut o = ServeOpts::new(body.clone());
    o.status_after = Some((10 * MIB as u64, 403));
    let (_s, url) = TestServer::start(o).await;
    let path = tmp("expired");
    let r = run_full(&url, &path).await;
    assert!(matches!(r, Err(EngineError::LinkExpired)), "{r:?}");
    let sc = load(&path).expect("sidecar kept");
    assert!(sc.segs.iter().map(|s| s.pos - s.start).sum::<u64>() > 0);
    assert!(part_path(&path).exists());

    // a fresh link for the same file finishes the job
    let (s2, url2) = TestServer::start(ServeOpts::new(body.clone())).await;
    let new = info(&url2).await;
    assert!(can_replace_url(&sc, &new));
    assert_eq!(run_full(&url2, &path).await.unwrap(), Outcome::Done);
    assert_eq!(std::fs::read(&path).unwrap(), body);
    assert!(s2.stats.body_bytes.load(Ordering::SeqCst) < body.len() as u64);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn replace_url_rejects_different_size() {
    let body = random_body(8 * MIB, 24);
    let mut o = ServeOpts::new(body);
    o.status_after = Some((3 * MIB as u64, 403));
    let (_s, url) = TestServer::start(o).await;
    let path = tmp("reject");
    let _ = run_full(&url, &path).await;
    let sc = load(&path).unwrap();
    let (_s2, url2) = TestServer::start(ServeOpts::new(random_body(9 * MIB, 25))).await;
    assert!(!can_replace_url(&sc, &info(&url2).await));
    let mut o3 = ServeOpts::new(random_body(8 * MIB, 26));
    o3.etag = Some("\"other\"".into());
    let (_s3, url3) = TestServer::start(o3).await;
    assert!(!can_replace_url(&sc, &info(&url3).await));
}

#[test]
fn corrupt_sidecar_is_ignored() {
    let path = tmp("corrupt");
    std::fs::write(sidecar_path(&path), b"{not json").unwrap();
    assert!(load(&path).is_none());
}
