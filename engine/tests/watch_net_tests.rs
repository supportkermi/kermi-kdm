//! 1.0.4: waiting out internet outages, and watching while downloading.
//! Own test binary: `net::force` is process-wide.
mod common;
use common::server::*;
use engine::http::{run, Job, Outcome};
use engine::limiter::Limiter;
use engine::probe::probe;
use engine::queue::{AddRequest, Command, Engine, Item, Settings, UrlAdd};
use engine::retry::RetryPolicy;
use engine::{net, Event, JobState};
use reqwest::header::HeaderMap;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

const MIB: usize = 1 << 20;

fn tmp(name: &str) -> PathBuf {
    let d = std::env::temp_dir().join(format!("kdm-wn-{}-{name}", std::process::id()));
    let _ = std::fs::remove_dir_all(&d);
    std::fs::create_dir_all(&d).unwrap();
    d
}

async fn wait_for(engine: &Engine, what: &str, secs: u64, f: impl Fn(&[Item]) -> bool) {
    let t = Instant::now();
    while t.elapsed() < Duration::from_secs(secs) {
        if f(&engine.items()) {
            return;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    panic!("timed out waiting for {what}: {:#?}", engine.items().iter().map(|i| (i.id, i.state.clone(), i.done)).collect::<Vec<_>>());
}

/// The one test that flips the process-wide offline switch; the others never fail a connection.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn offline_waits_then_finishes() {
    let body = random_body(24 * MIB, 41);
    let mut o = ServeOpts::new(body.clone());
    o.fail_after = Some(MIB as u64);
    let (_s, url) = TestServer::start(o).await;
    let path = tmp("offline").join("out.bin");
    let mut job = Job::new(901, url.clone(), path.clone());
    // one try only: without the offline wait the dropped connection would fail the download
    job.retry = RetryPolicy { delays: vec![] };
    let info = probe(&reqwest::Client::new(), &url, &HeaderMap::new()).await.unwrap();
    net::force(Some(false));
    tokio::spawn(async {
        tokio::time::sleep(Duration::from_millis(1500)).await;
        net::force(None);
    });
    let (tx, mut rx) = mpsc::channel(100_000);
    let r = run(job, info, Arc::new(Limiter::new(None)), tx, CancellationToken::new()).await;
    net::force(None);
    let mut ev = Vec::new();
    while let Ok(e) = rx.try_recv() {
        ev.push(e);
    }
    assert!(matches!(r, Ok(Outcome::Done)), "{r:?}");
    assert_eq!(std::fs::read(&path).unwrap(), body);
    let waited = ev.iter().position(|e| matches!(e, Event::State { state: JobState::WaitingNetwork, .. }));
    let back = ev.iter().rposition(|e| matches!(e, Event::State { state: JobState::Running, .. }));
    assert!(waited.is_some(), "never reported waiting for the network");
    assert!(back > waited, "never reported running again after the wait");
}

/// Fetch `range` of the stream and time it.
async fn fetch(url: &str, range: &str) -> (u16, Vec<u8>, Duration) {
    let t = Instant::now();
    let r = reqwest::Client::new().get(url).header("Range", range).send().await.unwrap();
    let st = r.status().as_u16();
    let b = r.bytes().await.unwrap().to_vec();
    (st, b, t.elapsed())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn watch_far_ahead_while_downloading() {
    let body = random_body(64 * MIB, 42);
    let (_s, url) = TestServer::start(ServeOpts::new(body.clone())).await;
    let d = tmp("watch");
    // 4 MB/s: the whole file needs ~16 s, so the tail only arrives early if the player's wait redirects connections
    let s = Settings { download_dir: d.join("dl"), fast_retry: true, speed_limit: Some(4 * MIB as u64), conns: 8, ..Settings::default() };
    let (engine, _rx) = Engine::start(d.join("data"), s);
    engine.send(Command::Add(AddRequest::Url(UrlAdd::new(url.join("movie.mp4").unwrap()))));
    wait_for(&engine, "running", 10, |it| it.first().is_some_and(|i| i.state == JobState::Running && i.size.is_some())).await;
    let id = engine.items()[0].id;
    let su = engine.stream_url(id, None).unwrap();
    assert!(su.starts_with("http://127.0.0.1:") && su.ends_with("/movie.mp4"), "{su}");

    // the head arrives first anyway
    let (st, b, _) = fetch(&su, "bytes=0-65535").await;
    assert_eq!(st, 206);
    assert_eq!(b, body[..65536]);

    // like VLC: one connection keeps playing from the start the whole time
    let su2 = su.clone();
    let player = tokio::spawn(async move {
        use futures_util::StreamExt;
        let mut s = reqwest::get(su2).await.unwrap().bytes_stream();
        let mut n = 0usize;
        while let Some(c) = s.next().await {
            n += c.unwrap().len();
        }
        n
    });

    // a seek to the middle once some of the file is in: every connection already has a segment there,
    // but at 1/8 of the bandwidth the one in place would take ~4 s for this 1 MiB alone
    wait_for(&engine, "30%", 30, |it| it[0].done >= 19 * MIB as u64).await;
    let mid = 46 * MIB; // 8 segments of 8 MiB: segment 5 is ~30% in (42.4 MiB), so 46 MiB is far ahead of it
    let before_mid = engine.items()[0].done;
    let (st, b, took) = fetch(&su, &format!("bytes={mid}-{}", mid + MIB - 1)).await;
    eprintln!("middle: {took:?} at {:.0}%", before_mid as f64 * 100.0 / body.len() as f64);
    assert_eq!(st, 206);
    assert!(b == body[mid..mid + MIB], "middle bytes differ");
    assert!(took < Duration::from_secs(4), "middle 1 MiB took {took:?} (about 9 s without moving connections)");

    // the last 2 MiB (MP4 players read the index there)
    let from = 62 * MIB;
    let (st, b, took) = fetch(&su, &format!("bytes={from}-")).await;
    assert_eq!(st, 206);
    assert_eq!(b.len(), 2 * MIB);
    assert!(b == body[from..], "tail bytes differ");
    eprintln!("tail: {took:?}");
    assert!(took < Duration::from_secs(8), "tail took {took:?}: connections were not moved to the player");
    let done = engine.items()[0].done;
    assert!(done < 60 * MIB as u64, "the whole file was already there ({done}), the test proved nothing");

    // a wrong token is refused
    let token = su.split('/').nth(3).unwrap();
    let r = reqwest::get(su.replace(token, "nope")).await.unwrap();
    assert_eq!(r.status().as_u16(), 404);

    // the finished file streams too, with the right size
    wait_for(&engine, "done", 60, |it| it[0].state == JobState::Done).await;
    assert_eq!(player.await.unwrap(), body.len(), "the playing connection got the whole file");
    let (st, b, _) = fetch(&su, "bytes=0-").await;
    assert_eq!(st, 206);
    assert!(b == body, "full file differs");
    engine.shutdown().await;
}
