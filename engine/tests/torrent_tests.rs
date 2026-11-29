mod common;
use common::server::random_body;
use engine::queue::{AddRequest, Command, Engine, Item, Settings};
use engine::torrent::{should_stop_seeding, TorrentAdd, TorrentSource};
use engine::{Event, JobState};
use librqbit::{AddTorrent, AddTorrentOptions, CreateTorrentOptions, ListenerOptions, Session, SessionOptions};
use std::net::{Ipv4Addr, SocketAddr};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

const MIB: usize = 1 << 20;

fn root(name: &str) -> PathBuf {
    let d = std::env::temp_dir().join(format!("kdm-t-{}-{name}", std::process::id()));
    let _ = std::fs::remove_dir_all(&d);
    std::fs::create_dir_all(&d).unwrap();
    d
}

/// A seeding session on 127.0.0.1 for `content` (a file or a folder). Returns (session, addr, .torrent bytes).
async fn seeder(content: &Path) -> (Arc<Session>, SocketAddr, Vec<u8>) {
    let spawner = librqbit::spawn_utils::BlockingSpawner::new(1);
    let t = librqbit::create_torrent(content, CreateTorrentOptions { piece_length: Some(64 * 1024), ..Default::default() }, &spawner)
        .await
        .unwrap();
    let bytes = t.as_bytes().unwrap().to_vec();
    let session = Session::new_with_opts(
        content.parent().unwrap().join("seed-state"),
        SessionOptions {
            dht: None,
            listen: Some(ListenerOptions { listen_addr: (Ipv4Addr::LOCALHOST, 0).into(), ..Default::default() }),
            disable_local_service_discovery: true,
            ..Default::default()
        },
    )
    .await
    .unwrap();
    let out = if content.is_dir() { content.to_path_buf() } else { content.parent().unwrap().to_path_buf() };
    let h = session
        .add_torrent(
            AddTorrent::from_bytes(bytes.clone()),
            Some(AddTorrentOptions { overwrite: true, output_folder: Some(out.to_string_lossy().into_owned()), ..Default::default() }),
        )
        .await
        .unwrap()
        .into_handle()
        .unwrap();
    for _ in 0..200 {
        if h.stats().finished {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert!(h.stats().finished, "seeder never verified its data");
    let addr = session.listen_addr().unwrap();
    (session, addr, bytes)
}

fn settings(dl: &Path, ratio: f32) -> Settings {
    Settings { download_dir: dl.to_path_buf(), fast_retry: true, torrent_dht: false, listen_port: None, seed_ratio: ratio, ..Settings::default() }
}

async fn wait_for(engine: &Engine, what: &str, f: impl Fn(&[Item]) -> bool) {
    for _ in 0..600 {
        if f(&engine.items()) {
            return;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    panic!("timed out waiting for {what}: {:#?}", engine.items().iter().map(|i| (i.id, i.state.clone(), i.done)).collect::<Vec<_>>());
}

fn add(bytes: &[u8], peer: SocketAddr, only: Option<Vec<usize>>) -> Command {
    Command::Add(AddRequest::Torrent(TorrentAdd {
        source: TorrentSource::Bytes(bytes.to_vec()),
        peers: vec![peer],
        only_files: only,
        ..TorrentAdd::default()
    }))
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn local_swarm_downloads() {
    let r = root("swarm");
    std::fs::create_dir_all(r.join("src")).unwrap();
    let body = random_body(4 * MIB, 40);
    std::fs::write(r.join("src").join("movie.bin"), &body).unwrap();
    let (_seed, addr, bytes) = seeder(&r.join("src").join("movie.bin")).await;
    let dl = r.join("dl");
    let (engine, mut rx) = Engine::start(r.join("data"), settings(&dl, 0.0));
    engine.send(add(&bytes, addr, None));
    wait_for(&engine, "torrent done", |it| it.first().is_some_and(|i| i.state == JobState::Done)).await;
    let it = engine.items()[0].clone();
    assert_eq!(it.name, "movie.bin");
    assert_eq!(std::fs::read(dl.join("movie.bin")).unwrap(), body);
    let mut ev = Vec::new();
    while let Ok(e) = rx.try_recv() {
        ev.push(e);
    }
    assert!(ev.iter().any(|e| matches!(e, Event::TorrentMeta { files, .. } if files.len() == 1 && files[0].size == body.len() as u64)));
    engine.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn select_files_skips_others() {
    let r = root("select");
    let src = r.join("src").join("pack");
    std::fs::create_dir_all(&src).unwrap();
    let a = random_body(2 * MIB, 41);
    let b = random_body(2 * MIB, 42);
    std::fs::write(src.join("a.bin"), &a).unwrap();
    std::fs::write(src.join("b.bin"), &b).unwrap();
    let (_seed, addr, bytes) = seeder(&src).await;
    let dl = r.join("dl");
    let (engine, _rx) = Engine::start(r.join("data"), settings(&dl, 0.0));
    engine.send(add(&bytes, addr, Some(vec![0])));
    wait_for(&engine, "torrent done", |it| it.first().is_some_and(|i| i.state == JobState::Done)).await;
    let got_a = std::fs::read(dl.join("pack").join("a.bin")).unwrap();
    assert_eq!(got_a, a);
    let got_b = std::fs::read(dl.join("pack").join("b.bin")).unwrap_or_default();
    assert_ne!(got_b, b, "b.bin should not have been downloaded");
    engine.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn stops_seeding_at_ratio() {
    let r = root("ratio");
    std::fs::create_dir_all(r.join("src")).unwrap();
    std::fs::write(r.join("src").join("x.bin"), random_body(MIB, 43)).unwrap();
    let (_seed, addr, bytes) = seeder(&r.join("src").join("x.bin")).await;
    let (engine, _rx) = Engine::start(r.join("data"), settings(&r.join("dl"), 0.0));
    engine.send(add(&bytes, addr, None));
    wait_for(&engine, "torrent done", |it| it.first().is_some_and(|i| i.state == JobState::Done)).await;
    let id = engine.items()[0].id;
    for _ in 0..100 {
        if !engine.items()[0].seeding {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert!(!engine.items()[0].seeding, "should have stopped seeding at ratio 0");
    engine.send(Command::Remove { id, delete_file: true });
    engine.shutdown().await;
}

#[test]
fn seeding_ratio_rule() {
    assert!(should_stop_seeding(0, 100, 0.0));
    assert!(!should_stop_seeding(50, 100, 1.0));
    assert!(should_stop_seeding(100, 100, 1.0));
    assert!(should_stop_seeding(0, 0, 1.0));
}
