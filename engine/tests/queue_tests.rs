mod common;
use common::server::*;
use engine::queue::{AddRequest, Command, Engine, Item, Settings, UrlAdd};
use engine::{Event, JobState};
use std::path::PathBuf;
use std::time::Duration;
use tokio::sync::mpsc;

const MIB: usize = 1 << 20;

fn dirs(name: &str) -> (PathBuf, PathBuf) {
    let d = std::env::temp_dir().join(format!("kdm-q-{}-{name}", std::process::id()));
    let _ = std::fs::remove_dir_all(&d);
    std::fs::create_dir_all(&d).unwrap();
    (d.join("data"), d.join("downloads"))
}

fn settings(dl: &PathBuf) -> Settings {
    Settings { download_dir: dl.clone(), fast_retry: true, ..Settings::default() }
}

fn add(url: &url::Url) -> Command {
    Command::Add(AddRequest::Url(UrlAdd::new(url.clone())))
}

async fn wait_for(engine: &Engine, what: &str, f: impl Fn(&[Item]) -> bool) {
    for _ in 0..400 {
        if f(&engine.items()) {
            return;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    panic!("timed out waiting for {what}: {:#?}", engine.items().iter().map(|i| (i.id, i.state.clone())).collect::<Vec<_>>());
}

fn count(items: &[Item], s: JobState) -> usize {
    items.iter().filter(|i| i.state == s).count()
}

fn drain(rx: &mut mpsc::Receiver<Event>) -> Vec<Event> {
    let mut v = Vec::new();
    while let Ok(e) = rx.try_recv() {
        v.push(e);
    }
    v
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn max_active_respected() {
    let (_s, url) = TestServer::start(ServeOpts::new(random_body(8 * MIB, 30))).await;
    let (data, dl) = dirs("max");
    let (engine, _rx) = Engine::start(data, Settings { max_active: 3, speed_limit: Some(512 * 1024), ..settings(&dl) });
    for i in 0..5 {
        engine.send(add(&url.join(&format!("f{i}.bin")).unwrap()));
    }
    wait_for(&engine, "3 running", |it| count(it, JobState::Running) == 3).await;
    tokio::time::sleep(Duration::from_millis(300)).await;
    let it = engine.items();
    assert_eq!(count(&it, JobState::Running), 3);
    assert_eq!(count(&it, JobState::Queued), 2);
    engine.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn pause_frees_slot() {
    let (_s, url) = TestServer::start(ServeOpts::new(random_body(8 * MIB, 31))).await;
    let (data, dl) = dirs("pause");
    let (engine, _rx) = Engine::start(data, Settings { max_active: 1, speed_limit: Some(512 * 1024), ..settings(&dl) });
    engine.send(add(&url.join("a.bin").unwrap()));
    engine.send(add(&url.join("b.bin").unwrap()));
    wait_for(&engine, "first running", |it| it.len() == 2 && it[0].state == JobState::Running).await;
    let first = engine.items()[0].id;
    engine.send(Command::Pause(first));
    wait_for(&engine, "second running, first paused", |it| it[0].state == JobState::Paused && it[1].state == JobState::Running).await;
    engine.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn restart_restores_queue() {
    let body = random_body(6 * MIB, 32);
    let (_s, url) = TestServer::start(ServeOpts::new(body.clone())).await;
    let (data, dl) = dirs("restart");
    let (engine, _rx) = Engine::start(data.clone(), Settings { max_active: 1, speed_limit: Some(1024 * 1024), ..settings(&dl) });
    engine.send(add(&url.join("one.bin").unwrap()));
    engine.send(add(&url.join("two.bin").unwrap()));
    wait_for(&engine, "running with progress", |it| it.len() == 2 && it[0].done > 0).await;
    let before: Vec<u64> = engine.items().iter().map(|i| i.id).collect();
    engine.shutdown().await;

    let (engine, _rx) = Engine::start(data, settings(&dl));
    let after: Vec<u64> = engine.items().iter().map(|i| i.id).collect();
    assert_eq!(before, after);
    wait_for(&engine, "both done", |it| count(it, JobState::Done) == 2).await;
    for it in engine.items() {
        assert_eq!(std::fs::read(&it.path).unwrap(), body, "{}", it.path.display());
    }
    engine.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn duplicate_detected() {
    let (_s, url) = TestServer::start(ServeOpts::new(random_body(MIB, 33))).await;
    let (data, dl) = dirs("dup");
    let (engine, mut rx) = Engine::start(data, settings(&dl));
    let u = url.join("same.bin").unwrap();
    engine.send(add(&u));
    wait_for(&engine, "first done", |it| count(it, JobState::Done) == 1).await;
    engine.send(add(&u));
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert_eq!(engine.items().len(), 1);
    let id = engine.items()[0].id;
    assert!(drain(&mut rx).iter().any(|e| matches!(e, Event::Duplicate { existing } if *existing == id)));
    engine.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn category_routes_by_extension() {
    let (_s, url) = TestServer::start(ServeOpts::new(random_body(MIB, 34))).await;
    let (data, dl) = dirs("cat");
    let (engine, _rx) = Engine::start(data, settings(&dl));
    engine.send(add(&url.join("clip.mp4").unwrap()));
    engine.send(add(&url.join("setup.exe").unwrap()));
    engine.send(add(&url.join("notes.xyz").unwrap()));
    wait_for(&engine, "all done", |it| count(it, JobState::Done) == 3).await;
    let paths: Vec<PathBuf> = engine.items().iter().map(|i| i.path.clone()).collect();
    assert_eq!(paths[0], dl.join("Videos").join("clip.mp4"));
    assert_eq!(paths[1], dl.join("Programs").join("setup.exe"));
    assert_eq!(paths[2], dl.join("notes.xyz"));
    assert_eq!(engine.items()[0].category, "Videos");
    engine.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn remove_with_file_deletes_everything() {
    let (_s, url) = TestServer::start(ServeOpts::new(random_body(8 * MIB, 35))).await;
    let (data, dl) = dirs("rm");
    let (engine, _rx) = Engine::start(data, Settings { speed_limit: Some(512 * 1024), ..settings(&dl) });
    engine.send(add(&url.join("gone.bin").unwrap()));
    wait_for(&engine, "running", |it| it.first().is_some_and(|i| i.done > 0)).await;
    let it = engine.items()[0].clone();
    engine.send(Command::Remove { id: it.id, delete_file: true });
    wait_for(&engine, "removed", |it| it.is_empty()).await;
    let dir = it.path.parent().unwrap().to_path_buf();
    let mut leftovers = Vec::new();
    for _ in 0..60 {
        leftovers = std::fs::read_dir(&dir).unwrap().map(|e| e.unwrap().path()).collect();
        if leftovers.is_empty() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert!(leftovers.is_empty(), "{leftovers:?}");
    engine.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn replace_url_resumes_expired() {
    let body = random_body(24 * MIB, 36);
    let mut o = ServeOpts::new(body.clone());
    o.status_after = Some((8 * MIB as u64, 403));
    let (_s, url) = TestServer::start(o).await;
    let (data, dl) = dirs("replace");
    let (engine, _rx) = Engine::start(data, settings(&dl));
    engine.send(add(&url.join("big.bin").unwrap()));
    wait_for(&engine, "expired", |it| it.first().is_some_and(|i| i.state == JobState::LinkExpired)).await;
    let (_s2, url2) = TestServer::start(ServeOpts::new(body.clone())).await;
    let id = engine.items()[0].id;
    engine.send(Command::ReplaceUrl { id, url: url2.join("big.bin").unwrap(), headers: vec![] });
    wait_for(&engine, "done", |it| it[0].state == JobState::Done).await;
    assert_eq!(std::fs::read(&engine.items()[0].path).unwrap(), body);
    engine.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn handle_sends_from_another_task() {
    let (_s, url) = TestServer::start(ServeOpts::new(random_body(MIB, 37))).await;
    let (data, dl) = dirs("handle");
    let (engine, _rx) = Engine::start(data, settings(&dl));
    let h = engine.handle();
    let u = url.join("via-handle.bin").unwrap();
    tokio::spawn(async move { h.send(add(&u)) }).await.unwrap();
    wait_for(&engine, "done via handle", |it| it.first().is_some_and(|i| i.state == JobState::Done)).await;
    assert_eq!(engine.handle().items().len(), 1);
    engine.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn dead_link_at_probe_is_link_expired() {
    let mut o = ServeOpts::new(random_body(MIB, 38));
    o.status_after = Some((0, 403));
    let (_s, url) = TestServer::start(o).await;
    let (data, dl) = dirs("dead");
    let (engine, _rx) = Engine::start(data, settings(&dl));
    engine.send(add(&url.join("gone.bin").unwrap()));
    wait_for(&engine, "expired", |it| it.first().is_some_and(|i| i.state == JobState::LinkExpired)).await;
    engine.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn saves_even_while_another_program_reads_the_file() {
    use std::os::windows::fs::OpenOptionsExt;
    let (_s, url) = TestServer::start(ServeOpts::new(random_body(MIB, 39))).await;
    let (data, dl) = dirs("locked");
    let (engine, _rx) = Engine::start(data.clone(), settings(&dl));
    engine.send(add(&url.join("a.bin").unwrap()));
    wait_for(&engine, "done", |it| it.first().is_some_and(|i| i.state == JobState::Done)).await;
    // like Node's readFileSync or an indexer: share read/write but NOT delete, so rename-over fails
    let _hold = std::fs::OpenOptions::new().read(true).share_mode(0x1 | 0x2).open(data.join("downloads.json")).unwrap();
    engine.send(add(&url.join("b.bin").unwrap()));
    wait_for(&engine, "second done", |it| it.len() == 2 && it[1].state == JobState::Done).await;
    tokio::time::sleep(Duration::from_millis(300)).await;
    let saved = std::fs::read_to_string(data.join("downloads.json")).unwrap();
    assert!(saved.contains("b.bin"), "downloads.json is stale");
    engine.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn resume_right_after_pause_keeps_downloading() {
    let body = random_body(4 * MIB, 50);
    let (_s, url) = TestServer::start(ServeOpts::new(body.clone())).await;
    let (data, dl) = dirs("pausequick");
    let (engine, _rx) = Engine::start(data, Settings { speed_limit: Some(1024 * 1024), ..settings(&dl) });
    engine.send(add(&url.join("q.bin").unwrap()));
    wait_for(&engine, "running", |it| it.first().is_some_and(|i| i.done > 0)).await;
    let id = engine.items()[0].id;
    engine.send(Command::Pause(id));
    engine.send(Command::Resume(id));
    wait_for(&engine, "done after quick resume", |it| it[0].state == JobState::Done).await;
    assert_eq!(std::fs::read(&engine.items()[0].path).unwrap(), body);
    engine.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn resume_after_pause_settles_keeps_downloading() {
    let body = random_body(4 * MIB, 51);
    let (_s, url) = TestServer::start(ServeOpts::new(body.clone())).await;
    let (data, dl) = dirs("pauseslow");
    let (engine, _rx) = Engine::start(data, Settings { speed_limit: Some(1024 * 1024), ..settings(&dl) });
    engine.send(add(&url.join("s.bin").unwrap()));
    wait_for(&engine, "running", |it| it.first().is_some_and(|i| i.done > 0)).await;
    let id = engine.items()[0].id;
    engine.send(Command::Pause(id));
    tokio::time::sleep(Duration::from_millis(800)).await;
    assert_eq!(engine.items()[0].state, JobState::Paused);
    engine.send(Command::Resume(id));
    wait_for(&engine, "done after resume", |it| it[0].state == JobState::Done).await;
    assert_eq!(std::fs::read(&engine.items()[0].path).unwrap(), body);
    engine.shutdown().await;
}
