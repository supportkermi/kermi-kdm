//! The engine's front door: a queue actor that owns every download, starts up to `max_active`,
//! persists `downloads.json`, and turns job results into item states.

use crate::filename::safe_file_name;
use crate::http::{self, part_path, Job, Outcome};
use crate::limiter::Limiter;
use crate::probe::probe;
use crate::retry::RetryPolicy;
use crate::state::{self, sidecar_path};
use crate::torrent::{self, TFile, TorrentAdd, TorrentConfig, TorrentSource, Torrents};
use crate::{DownloadId, EngineError, Event, JobState};
use reqwest::header::{HeaderMap, HeaderName, HeaderValue};
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use tokio::sync::{mpsc, oneshot};
use tokio_util::sync::CancellationToken;
use url::Url;

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Category {
    pub name: String,
    pub folder: String,
    pub exts: Vec<String>,
}

fn cat(name: &str, exts: &[&str]) -> Category {
    Category { name: name.into(), folder: name.into(), exts: exts.iter().map(|s| s.to_string()).collect() }
}

pub fn default_categories() -> Vec<Category> {
    vec![
        cat("Videos", &["mp4", "mkv", "avi", "mov", "webm", "m4v", "wmv", "flv", "ts"]),
        cat("Music", &["mp3", "m4a", "flac", "wav", "aac", "ogg", "opus", "wma"]),
        cat("Compressed", &["zip", "rar", "7z", "tar", "gz", "xz", "bz2", "zst"]),
        cat("Programs", &["exe", "msi", "iso", "img", "apk", "msix", "appx", "dmg"]),
        cat("Documents", &["pdf", "doc", "docx", "xls", "xlsx", "ppt", "pptx", "txt", "epub", "csv"]),
        cat("Images", &["jpg", "jpeg", "png", "gif", "webp", "svg", "heic", "psd"]),
    ]
}

#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize, Default)]
pub enum AfterAll {
    #[default]
    Nothing,
    Sleep,
    Shutdown,
}

/// Minutes since local midnight. `stop` before `start` means the window crosses midnight.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct Schedule {
    pub start: u16,
    pub stop: Option<u16>,
}

pub fn in_window(now: u16, s: Schedule) -> bool {
    match s.stop {
        None => now >= s.start,
        Some(stop) if stop > s.start => now >= s.start && now < stop,
        Some(stop) => now >= s.start || now < stop,
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Settings {
    pub download_dir: PathBuf,
    pub conns: u16,
    pub max_active: u8,
    pub speed_limit: Option<u64>,
    pub per_host: u16,
    pub schedule: Option<Schedule>,
    pub after_all: AfterAll,
    pub auto_extract: bool,
    pub categories: Vec<Category>,
    /// Stop seeding once uploaded >= ratio x size.
    pub seed_ratio: f32,
    /// Incoming torrent port; `None` = no listener, `Some(0)` = random.
    pub listen_port: Option<u16>,
    pub torrent_dht: bool,
    pub upnp: bool,
    /// Tests only: 20 ms retry gaps.
    #[serde(skip)]
    pub fast_retry: bool,
}

impl Default for Settings {
    fn default() -> Self {
        let home = std::env::var_os("USERPROFILE").map(PathBuf::from).unwrap_or_else(|| PathBuf::from("."));
        Settings {
            download_dir: home.join("Downloads"),
            conns: 16,
            max_active: 3,
            speed_limit: None,
            per_host: 16,
            schedule: None,
            after_all: AfterAll::Nothing,
            auto_extract: true,
            categories: default_categories(),
            seed_ratio: 1.0,
            listen_port: Some(0),
            torrent_dht: true,
            upnp: true,
            fast_retry: false,
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct UrlAdd {
    pub url: Option<Url>,
    /// Name/value pairs sent with every request (cookies, referer, user agent).
    pub headers: Vec<(String, String)>,
    pub file_name: Option<String>,
    pub dir: Option<PathBuf>,
    pub paused: bool,
    pub scheduled: bool,
    pub sha256: Option<String>,
    /// Where it came from, for the UI ("Edge", "clipboard", "manual").
    pub source: String,
}

impl UrlAdd {
    pub fn new(url: Url) -> UrlAdd {
        UrlAdd { url: Some(url), ..Default::default() }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum AddRequest {
    Url(UrlAdd),
    Torrent(TorrentAdd),
}

#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize, Default)]
pub enum ItemKind {
    #[default]
    Http,
    Torrent,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "cmd")]
pub enum Command {
    Add(AddRequest),
    Pause(DownloadId),
    Resume(DownloadId),
    Remove { id: DownloadId, delete_file: bool },
    ReplaceUrl { id: DownloadId, url: Url, headers: Vec<(String, String)> },
    SetSettings(Settings),
    Reorder(Vec<DownloadId>),
    PauseAll,
    ResumeAll,
    /// Torrent only: download just these file indexes.
    SelectFiles { id: DownloadId, files: Vec<usize> },
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Item {
    pub id: DownloadId,
    pub url: Url,
    pub headers: Vec<(String, String)>,
    pub name: String,
    pub path: PathBuf,
    pub category: String,
    pub host: String,
    pub size: Option<u64>,
    pub done: u64,
    pub state: JobState,
    pub added: u64,
    pub finished: Option<u64>,
    pub source: String,
    pub sha256: Option<String>,
    #[serde(default)]
    pub dir: Option<PathBuf>,
    #[serde(default)]
    pub scheduled: bool,
    #[serde(default)]
    pub kind: ItemKind,
    #[serde(default)]
    pub torrent: Option<TorrentAdd>,
    #[serde(default)]
    pub files: Vec<TFile>,
    /// Finished torrent still uploading.
    #[serde(default)]
    pub seeding: bool,
}

pub fn now_secs() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0)
}

fn local_minutes() -> u16 {
    let t = unsafe { windows::Win32::System::SystemInformation::GetLocalTime() };
    t.wHour * 60 + t.wMinute
}

#[derive(Serialize, Deserialize, Default)]
struct Saved {
    next_id: DownloadId,
    items: Vec<Item>,
}

enum Msg {
    Cmd(Command),
    Shutdown(oneshot::Sender<()>),
}

enum Internal {
    Finished { id: DownloadId, result: Result<Outcome, EngineError> },
    Replaced { id: DownloadId, url: Url, headers: Vec<(String, String)>, ok: bool },
}

pub struct Engine {
    tx: mpsc::UnboundedSender<Msg>,
    items: Arc<Mutex<Vec<Item>>>,
    settings: Arc<Mutex<Settings>>,
    task: tokio::task::JoinHandle<()>,
    stream: Option<crate::stream::Server>,
}

/// Cheap, cloneable access to a running engine for other tasks and threads.
#[derive(Clone)]
pub struct EngineHandle {
    tx: mpsc::UnboundedSender<Msg>,
    items: Arc<Mutex<Vec<Item>>>,
}

impl EngineHandle {
    pub fn send(&self, cmd: Command) {
        let _ = self.tx.send(Msg::Cmd(cmd));
    }

    pub fn items(&self) -> Vec<Item> {
        self.items.lock().unwrap().clone()
    }
}

impl Engine {
    pub fn handle(&self) -> EngineHandle {
        EngineHandle { tx: self.tx.clone(), items: self.items.clone() }
    }

    /// Load `data_dir/downloads.json` (unfinished work goes back to the queue) and start the actor.
    pub fn start(data_dir: PathBuf, settings: Settings) -> (Engine, mpsc::Receiver<Event>) {
        let _ = std::fs::create_dir_all(&data_dir);
        let saved: Saved = std::fs::read(data_dir.join("downloads.json"))
            .ok()
            .and_then(|b| serde_json::from_slice(&b).ok())
            .unwrap_or_default();
        let mut items = saved.items;
        for it in &mut items {
            if matches!(it.state, JobState::Running | JobState::WaitingNetwork | JobState::Probing | JobState::Verifying | JobState::Extracting) {
                it.state = JobState::Queued;
            }
        }
        let next_id = saved.next_id.max(items.iter().map(|i| i.id + 1).max().unwrap_or(1));
        let items = Arc::new(Mutex::new(items));
        let shared_settings = Arc::new(Mutex::new(settings.clone()));
        let (tx, rx) = mpsc::unbounded_channel();
        let (ui_tx, ui_rx) = mpsc::channel(8192);
        let torrents = Arc::new(Torrents::new(TorrentConfig {
            out: settings.download_dir.clone(),
            dht: settings.torrent_dht,
            listen_port: settings.listen_port,
            upnp: settings.upnp,
            download_bps: settings.speed_limit,
        }));
        let stream = crate::stream::start(items.clone(), torrents.clone()).ok();
        let actor = Actor {
            torrents,
            data_dir,
            limiter: Arc::new(Limiter::new(settings.speed_limit)),
            settings,
            shared_settings: shared_settings.clone(),
            items: items.clone(),
            running: HashMap::new(),
            pending_delete: HashMap::new(),
            ui: ui_tx,
            next_id,
            finished_since_idle: false,
            shutting_down: false,
        };
        let task = tokio::spawn(actor.run(rx));
        (Engine { tx, items, settings: shared_settings, task, stream }, ui_rx)
    }

    pub fn send(&self, cmd: Command) {
        let _ = self.tx.send(Msg::Cmd(cmd));
    }

    pub fn items(&self) -> Vec<Item> {
        self.items.lock().unwrap().clone()
    }

    pub fn settings(&self) -> Settings {
        self.settings.lock().unwrap().clone()
    }

    /// Local address a player can open to watch item `id` while it downloads (`file` = torrent file index).
    pub fn stream_url(&self, id: DownloadId, file: Option<usize>) -> Option<String> {
        let it = self.items.lock().unwrap().iter().find(|i| i.id == id).cloned()?;
        Some(self.stream.as_ref()?.url(&it, file))
    }

    /// Stop every running job (they stay resumable), save, and end the actor.
    pub async fn shutdown(self) {
        let (tx, rx) = oneshot::channel();
        if self.tx.send(Msg::Shutdown(tx)).is_ok() {
            let _ = rx.await;
        }
        let _ = self.task.await;
    }
}

struct Actor {
    torrents: Arc<Torrents>,
    data_dir: PathBuf,
    settings: Settings,
    shared_settings: Arc<Mutex<Settings>>,
    limiter: Arc<Limiter>,
    items: Arc<Mutex<Vec<Item>>>,
    running: HashMap<DownloadId, CancellationToken>,
    pending_delete: HashMap<DownloadId, PathBuf>,
    ui: mpsc::Sender<Event>,
    next_id: DownloadId,
    finished_since_idle: bool,
    shutting_down: bool,
}

impl Actor {
    async fn run(mut self, mut rx: mpsc::UnboundedReceiver<Msg>) {
        let (int_tx, mut int_rx) = mpsc::unbounded_channel::<Internal>();
        let (ev_tx, mut ev_rx) = mpsc::channel::<Event>(8192);
        let mut clock = tokio::time::interval(Duration::from_secs(20));
        let mut done_tx: Option<oneshot::Sender<()>> = None;
        self.check_schedule();
        self.schedule(&int_tx, &ev_tx);
        loop {
            tokio::select! {
                m = rx.recv(), if !self.shutting_down => match m {
                    Some(Msg::Cmd(c)) => self.command(c, &int_tx, &ev_tx),
                    Some(Msg::Shutdown(t)) => {
                        self.shutting_down = true;
                        done_tx = Some(t);
                        for c in self.running.values() { c.cancel(); }
                    }
                    None => { self.shutting_down = true; for c in self.running.values() { c.cancel(); } }
                },
                Some(i) = int_rx.recv() => self.internal(i, &int_tx, &ev_tx),
                Some(e) = ev_rx.recv() => self.job_event(e),
                _ = clock.tick() => { if self.check_schedule() { self.schedule(&int_tx, &ev_tx); } }
            }
            if self.shutting_down && self.running.is_empty() {
                self.save();
                self.torrents.stop().await;
                if let Some(t) = done_tx.take() {
                    let _ = t.send(());
                }
                return;
            }
        }
    }

    fn emit(&self, e: Event) {
        let _ = self.ui.try_send(e);
    }

    fn save(&self) {
        let items = self.items.lock().unwrap().clone();
        let data = Saved { next_id: self.next_id, items };
        let p = self.data_dir.join("downloads.json");
        let tmp = self.data_dir.join("downloads.json.tmp");
        if let Ok(b) = serde_json::to_vec_pretty(&data) {
            // Rename-over fails on Windows while another program (indexer, antivirus) has the file open
            // without delete sharing; then write in place rather than keep a stale list.
            let renamed = std::fs::write(&tmp, &b).is_ok() && std::fs::rename(&tmp, &p).is_ok();
            if !renamed {
                let _ = std::fs::write(&p, &b);
                let _ = std::fs::remove_file(&tmp);
            }
        }
    }

    fn set_state(&self, id: DownloadId, state: JobState) {
        if let Some(it) = self.items.lock().unwrap().iter_mut().find(|i| i.id == id) {
            it.state = state.clone();
        }
        self.emit(Event::State { id, state });
    }

    fn state_of(&self, id: DownloadId) -> Option<JobState> {
        self.items.lock().unwrap().iter().find(|i| i.id == id).map(|i| i.state.clone())
    }

    fn command(&mut self, c: Command, int_tx: &mpsc::UnboundedSender<Internal>, ev_tx: &mpsc::Sender<Event>) {
        match c {
            Command::Add(AddRequest::Url(a)) => self.add(a),
            Command::Add(AddRequest::Torrent(t)) => self.add_torrent(t),
            Command::SelectFiles { id, files } => {
                if let Some(it) = self.items.lock().unwrap().iter_mut().find(|i| i.id == id) {
                    if let Some(t) = &mut it.torrent {
                        t.only_files = Some(files.clone());
                    }
                }
                let tr = self.torrents.clone();
                tokio::spawn(async move {
                    let _ = tr.select(id, &files).await;
                });
            }
            Command::Pause(id) => self.pause(id),
            Command::Resume(id) => self.resume(id),
            Command::PauseAll => {
                let ids: Vec<_> = self.items.lock().unwrap().iter().map(|i| i.id).collect();
                ids.into_iter().for_each(|id| self.pause(id));
            }
            Command::ResumeAll => {
                let ids: Vec<_> = self.items.lock().unwrap().iter().map(|i| i.id).collect();
                ids.into_iter().for_each(|id| self.resume(id));
            }
            Command::Remove { id, delete_file } => self.remove(id, delete_file),
            Command::ReplaceUrl { id, url, headers } => {
                let Some(it) = self.items.lock().unwrap().iter().find(|i| i.id == id).cloned() else { return };
                if self.running.contains_key(&id) {
                    return;
                }
                let tx = int_tx.clone();
                tokio::spawn(async move {
                    let ok = match probe(&reqwest::Client::new(), &url, &to_headers(&headers)).await {
                        Ok(info) => state::load(&it.path).is_some_and(|sc| state::can_replace_url(&sc, &info)),
                        Err(_) => false,
                    };
                    let _ = tx.send(Internal::Replaced { id, url, headers, ok });
                });
            }
            Command::SetSettings(s) => {
                self.limiter.set_rate(s.speed_limit);
                self.torrents.set_rate(s.speed_limit);
                *self.shared_settings.lock().unwrap() = s.clone();
                self.settings = s;
                self.check_schedule();
            }
            Command::Reorder(order) => {
                let mut items = self.items.lock().unwrap();
                let pos = |id: DownloadId| order.iter().position(|&x| x == id).unwrap_or(usize::MAX);
                items.sort_by_key(|i| pos(i.id));
            }
        }
        self.save();
        self.schedule(int_tx, ev_tx);
    }

    fn add(&mut self, a: UrlAdd) {
        let Some(url) = a.url.clone() else { return };
        if let Some(existing) = self.items.lock().unwrap().iter().find(|i| i.url == url).map(|i| i.id) {
            self.emit(Event::Duplicate { existing });
            return;
        }
        let id = self.next_id;
        self.next_id += 1;
        let name = a.file_name.clone().unwrap_or_else(|| safe_file_name(None, &url));
        let state = if a.paused {
            JobState::Paused
        } else if a.scheduled {
            JobState::Scheduled
        } else {
            JobState::Queued
        };
        let item = Item {
            id,
            host: url.host_str().unwrap_or("").to_string(),
            category: category_for(&name, &self.settings.categories).map(|c| c.name.clone()).unwrap_or_default(),
            url,
            headers: a.headers,
            name,
            path: PathBuf::new(),
            size: None,
            done: 0,
            state,
            added: now_secs(),
            finished: None,
            source: a.source,
            sha256: a.sha256,
            dir: a.dir,
            scheduled: a.scheduled,
            kind: ItemKind::Http,
            torrent: None,
            files: Vec::new(),
            seeding: false,
        };
        self.items.lock().unwrap().push(item.clone());
        self.emit(Event::Added { item: Box::new(item) });
    }

    fn add_torrent(&mut self, mut t: TorrentAdd) {
        let id = self.next_id;
        let (url, name) = match &t.source {
            TorrentSource::Magnet(m) => {
                let Ok(u) = Url::parse(m) else { return };
                let dn = u.query_pairs().find(|(k, _)| k == "dn").map(|(_, v)| v.into_owned());
                (u, dn.unwrap_or_else(|| "magnet".into()))
            }
            TorrentSource::File(p) => {
                let Ok(u) = Url::from_file_path(p) else { return };
                (u, p.file_stem().map(|s| s.to_string_lossy().into_owned()).unwrap_or_default())
            }
            TorrentSource::Bytes(b) => {
                use sha2::Digest;
                let h: String = sha2::Sha256::digest(b).iter().take(10).map(|x| format!("{x:02x}")).collect();
                let Ok(u) = Url::parse(&format!("kdm-torrent:{h}")) else { return };
                let dir = self.data_dir.join("torrents");
                let _ = std::fs::create_dir_all(&dir);
                let file = dir.join(format!("{id}.torrent"));
                if std::fs::write(&file, b).is_err() {
                    return;
                }
                t.source = TorrentSource::File(file);
                (u, "torrent".to_string())
            }
        };
        if let Some(existing) = self.items.lock().unwrap().iter().find(|i| i.url == url).map(|i| i.id) {
            self.emit(Event::Duplicate { existing });
            return;
        }
        self.next_id += 1;
        let item = Item {
            id,
            host: String::new(),
            category: String::new(),
            url,
            headers: Vec::new(),
            name,
            path: PathBuf::new(),
            size: None,
            done: 0,
            state: if t.paused { JobState::Paused } else { JobState::Queued },
            added: now_secs(),
            finished: None,
            source: "torrent".into(),
            sha256: None,
            dir: t.dir.clone(),
            scheduled: false,
            kind: ItemKind::Torrent,
            torrent: Some(t),
            files: Vec::new(),
            seeding: false,
        };
        self.items.lock().unwrap().push(item.clone());
        self.emit(Event::Added { item: Box::new(item) });
    }

    fn pause(&mut self, id: DownloadId) {
        match self.state_of(id) {
            Some(JobState::Queued | JobState::Scheduled | JobState::Running | JobState::WaitingNetwork | JobState::Probing) => {
                self.set_state(id, JobState::Paused);
                if let Some(c) = self.running.get(&id) {
                    c.cancel();
                }
            }
            _ => {}
        }
    }

    fn resume(&mut self, id: DownloadId) {
        if let Some(JobState::Paused | JobState::Failed(_) | JobState::LinkExpired) = self.state_of(id) {
            self.set_state(id, JobState::Queued);
        }
    }

    fn remove(&mut self, id: DownloadId, delete_file: bool) {
        let it = {
            let mut items = self.items.lock().unwrap();
            let Some(i) = items.iter().position(|i| i.id == id) else { return };
            items.remove(i)
        };
        if it.kind == ItemKind::Torrent {
            if let Some(c) = self.running.get(&id) {
                c.cancel();
            }
            let tr = self.torrents.clone();
            tokio::spawn(async move { tr.remove(id, delete_file).await });
            self.emit(Event::Removed { id });
            return;
        }
        if let Some(c) = self.running.get(&id) {
            c.cancel();
            if delete_file {
                self.pending_delete.insert(id, it.path.clone());
            }
        } else if delete_file {
            delete_files(&it.path);
        }
        self.emit(Event::Removed { id });
    }

    /// Start queued items while there is room.
    fn schedule(&mut self, int_tx: &mpsc::UnboundedSender<Internal>, ev_tx: &mpsc::Sender<Event>) {
        if self.shutting_down {
            return;
        }
        loop {
            if self.running.len() >= self.settings.max_active.max(1) as usize {
                return;
            }
            let next = self.items.lock().unwrap().iter().find(|i| i.state == JobState::Queued && !self.running.contains_key(&i.id)).cloned();
            let Some(item) = next else { return };
            self.set_state(item.id, JobState::Probing);
            let cancel = CancellationToken::new();
            self.running.insert(item.id, cancel.clone());
            tokio::spawn(job_task(
                item,
                self.torrents.clone(),
                self.settings.clone(),
                self.items.clone(),
                self.limiter.clone(),
                ev_tx.clone(),
                int_tx.clone(),
                cancel,
            ));
        }
    }

    /// Release scheduled items inside the window; pause scheduled ones outside it. True when something changed.
    fn check_schedule(&mut self) -> bool {
        let Some(s) = self.settings.schedule else { return false };
        let open = in_window(local_minutes(), s);
        let mut changed = false;
        let ids: Vec<(DownloadId, JobState, bool)> = self.items.lock().unwrap().iter().map(|i| (i.id, i.state.clone(), i.scheduled)).collect();
        for (id, st, sched) in ids {
            if open && st == JobState::Scheduled {
                self.set_state(id, JobState::Queued);
                changed = true;
            } else if !open && sched && matches!(st, JobState::Queued | JobState::Running | JobState::WaitingNetwork | JobState::Probing) {
                self.set_state(id, JobState::Scheduled);
                if let Some(c) = self.running.get(&id) {
                    c.cancel();
                }
                changed = true;
            }
        }
        changed
    }

    fn job_event(&mut self, e: Event) {
        match &e {
            Event::Progress { id, done, size, .. } => {
                if let Some(it) = self.items.lock().unwrap().iter_mut().find(|i| i.id == *id) {
                    it.done = *done;
                    if size.is_some() {
                        it.size = *size;
                    }
                }
            }
            Event::State { id, state } => {
                if self.state_of(*id) == Some(JobState::Paused) && self.running.get(id).is_some_and(|c| c.is_cancelled()) {
                    return; // a paused job's last words
                }
                if !matches!(state, JobState::Done) {
                    if let Some(it) = self.items.lock().unwrap().iter_mut().find(|i| i.id == *id) {
                        it.state = state.clone();
                    }
                }
            }
            Event::Updated { .. } => {}
            _ => {}
        }
        self.emit(e);
    }

    fn internal(&mut self, i: Internal, int_tx: &mpsc::UnboundedSender<Internal>, ev_tx: &mpsc::Sender<Event>) {
        match i {
            Internal::Finished { id, result } => {
                self.running.remove(&id);
                if let Some(p) = self.pending_delete.remove(&id) {
                    delete_files(&p);
                }
                let current = self.state_of(id);
                match (result, current) {
                    (_, None) => {} // removed meanwhile
                    (Ok(Outcome::Done), _) => {
                        if let Some(it) = self.items.lock().unwrap().iter_mut().find(|i| i.id == id) {
                            it.finished = Some(now_secs());
                            if let Some(s) = it.size {
                                it.done = s;
                            }
                        }
                        self.finished_since_idle = true;
                        self.set_state(id, JobState::Done);
                    }
                    (Ok(Outcome::Cancelled), Some(st)) => {
                        let next = match st {
                            // Queued = the user pressed resume before the stopped job had wound down.
                            JobState::Paused | JobState::Scheduled | JobState::Queued => st,
                            _ if self.shutting_down => JobState::Queued,
                            _ => JobState::Paused,
                        };
                        self.set_state(id, next);
                    }
                    (Err(EngineError::LinkExpired), Some(_)) => self.set_state(id, JobState::LinkExpired),
                    (Err(e), Some(_)) => self.set_state(id, JobState::Failed(e.to_string())),
                }
                self.save();
                self.schedule(int_tx, ev_tx);
                self.check_idle();
            }
            Internal::Replaced { id, url, headers, ok } => {
                if ok {
                    if let Some(it) = self.items.lock().unwrap().iter_mut().find(|i| i.id == id) {
                        it.host = url.host_str().unwrap_or("").to_string();
                        it.url = url;
                        it.headers = headers;
                    }
                    self.set_state(id, JobState::Queued);
                    self.save();
                    self.schedule(int_tx, ev_tx);
                } else {
                    self.emit(Event::ReplaceRejected { id });
                }
            }
        }
    }

    fn check_idle(&mut self) {
        if !self.running.is_empty() || !self.finished_since_idle {
            return;
        }
        let waiting = self.items.lock().unwrap().iter().any(|i| i.state == JobState::Queued);
        if !waiting {
            self.finished_since_idle = false;
            self.emit(Event::AllDone);
        }
    }
}

pub fn category_for<'a>(name: &str, cats: &'a [Category]) -> Option<&'a Category> {
    let ext = Path::new(name).extension()?.to_str()?.to_ascii_lowercase();
    cats.iter().find(|c| c.exts.iter().any(|e| e.eq_ignore_ascii_case(&ext)))
}

pub fn to_headers(pairs: &[(String, String)]) -> HeaderMap {
    let mut h = HeaderMap::new();
    for (k, v) in pairs {
        if let (Ok(k), Ok(v)) = (HeaderName::try_from(k.as_str()), HeaderValue::try_from(v.as_str())) {
            h.append(k, v);
        }
    }
    h
}

fn delete_files(path: &Path) {
    if path.as_os_str().is_empty() {
        return;
    }
    let _ = std::fs::remove_file(path);
    let _ = std::fs::remove_file(part_path(path));
    let _ = std::fs::remove_file(sidecar_path(path));
    let mut tmp = sidecar_path(path).into_os_string();
    tmp.push(".tmp");
    let _ = std::fs::remove_file(tmp);
}

/// Pick a path nobody else uses: not on disk (final or `.part`) and not another item's.
fn claim_path(items: &Mutex<Vec<Item>>, id: DownloadId, dir: &Path, name: &str) -> PathBuf {
    let mut items = items.lock().unwrap();
    let taken: HashSet<PathBuf> = items.iter().filter(|i| i.id != id).map(|i| i.path.clone()).collect();
    let (stem, ext) = match name.rfind('.') {
        Some(i) if i > 0 => (&name[..i], &name[i..]),
        _ => (name, ""),
    };
    let path = (0..)
        .map(|n| if n == 0 { dir.join(name) } else { dir.join(format!("{stem} ({n}){ext}")) })
        .find(|p| !p.exists() && !part_path(p).exists() && !taken.contains(p))
        .unwrap();
    if let Some(it) = items.iter_mut().find(|i| i.id == id) {
        it.path = path.clone();
        it.name = path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
    }
    path
}

async fn job_task(
    item: Item,
    torrents: Arc<Torrents>,
    settings: Settings,
    items: Arc<Mutex<Vec<Item>>>,
    limiter: Arc<Limiter>,
    ev_tx: mpsc::Sender<Event>,
    int_tx: mpsc::UnboundedSender<Internal>,
    cancel: CancellationToken,
) {
    let id = item.id;
    if item.kind == ItemKind::Torrent {
        let add = item.torrent.clone().unwrap_or_default();
        let out = item.dir.clone().unwrap_or_else(|| settings.download_dir.clone());
        let result = torrent::run_torrent(id, add, out, settings.seed_ratio, torrents, items, ev_tx, cancel).await;
        let _ = int_tx.send(Internal::Finished { id, result });
        return;
    }
    let result = async {
        let headers = to_headers(&item.headers);
        let client = reqwest::Client::builder().connect_timeout(Duration::from_secs(20)).read_timeout(Duration::from_secs(60)).build()?;
        let info = loop {
            let r = tokio::select! {
                r = probe(&client, &item.url, &headers) => r,
                _ = cancel.cancelled() => return Ok(Outcome::Cancelled),
            };
            match r {
                Err(EngineError::Http(e)) => {
                    let host = crate::net::host_of(&item.url);
                    if crate::net::online(host.clone()).await {
                        return Err(EngineError::Http(e));
                    }
                    let _ = ev_tx.try_send(Event::State { id, state: JobState::WaitingNetwork });
                    if !crate::net::wait_online(host, &cancel).await {
                        return Ok(Outcome::Cancelled);
                    }
                    let _ = ev_tx.try_send(Event::State { id, state: JobState::Probing });
                }
                r => break r?,
            }
        };
        let resumable = !item.path.as_os_str().is_empty() && part_path(&item.path).exists();
        let path = if resumable {
            item.path.clone()
        } else {
            let name = item.dir.as_ref().map(|_| item.name.clone()).filter(|_| item.name != safe_file_name(None, &item.url)).unwrap_or(info.file_name.clone());
            let cat = category_for(&name, &settings.categories);
            let dir = item.dir.clone().unwrap_or_else(|| match cat {
                Some(c) => settings.download_dir.join(&c.folder),
                None => settings.download_dir.clone(),
            });
            let p = claim_path(&items, id, &dir, &name);
            if let Some(it) = items.lock().unwrap().iter_mut().find(|i| i.id == id) {
                it.category = cat.map(|c| c.name.clone()).unwrap_or_default();
            }
            p
        };
        if let Some(it) = items.lock().unwrap().iter_mut().find(|i| i.id == id) {
            it.size = info.size;
        }
        if let Some(it) = items.lock().unwrap().iter().find(|i| i.id == id).cloned() {
            let _ = ev_tx.try_send(Event::Updated { item: Box::new(it) });
        }
        let mut job = Job::new(id, item.url.clone(), path);
        job.headers = headers;
        job.conns = settings.conns.min(settings.per_host).max(1);
        job.expect_hash = item.sha256.clone().map(|h| (http::HashKind::Sha256, h));
        if settings.fast_retry {
            job.retry = RetryPolicy::fast();
        }
        http::run(job, info, limiter, ev_tx.clone(), cancel.clone()).await
    }
    .await;
    let _ = int_tx.send(Internal::Finished { id, result });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn window_same_day() {
        let s = Schedule { start: 9 * 60, stop: Some(17 * 60) };
        assert!(in_window(12 * 60, s));
        assert!(!in_window(8 * 60, s));
        assert!(!in_window(17 * 60, s));
    }

    #[test]
    fn window_crosses_midnight() {
        let s = Schedule { start: 2 * 60, stop: Some(8 * 60) };
        assert!(in_window(3 * 60, s));
        let night = Schedule { start: 23 * 60, stop: Some(6 * 60) };
        assert!(in_window(23 * 60 + 30, night));
        assert!(in_window(60, night));
        assert!(!in_window(12 * 60, night));
    }

    #[test]
    fn window_open_ended() {
        let s = Schedule { start: 2 * 60, stop: None };
        assert!(in_window(2 * 60, s));
        assert!(!in_window(60, s));
    }

    #[test]
    fn category_lookup_ignores_case() {
        let c = default_categories();
        assert_eq!(category_for("A.MP4", &c).unwrap().name, "Videos");
        assert!(category_for("noext", &c).is_none());
    }
}
