#![windows_subsystem = "windows"]
//! KDM desktop shell: main window + tray widget (WebView2), tray icon, and the engine on a tokio runtime.

mod bridge;
mod bundle;
mod pipe;
mod sys;
mod updater;
mod youtube;

use bridge::{AddOpts, Live, UiMsg, UiPrefs};
use engine::queue::{AfterAll, Command, Engine, Settings};
use engine::{Event as EngineEvent, JobState};
use serde::{Deserialize, Serialize};
use serde_json::json;
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tao::dpi::{LogicalPosition, LogicalSize};
use tao::event::{Event, StartCause, WindowEvent};
use tao::event_loop::{ControlFlow, EventLoopBuilder, EventLoopProxy};
use tao::platform::windows::{WindowBuilderExtWindows, WindowExtWindows};
use tao::window::{Icon, Window, WindowBuilder};
use tray_icon::menu::{Menu, MenuEvent, MenuItem, PredefinedMenuItem};
use tray_icon::{MouseButton, MouseButtonState, TrayIconBuilder, TrayIconEvent};
use wry::{WebContext, WebView, WebViewBuilder};

const UI: &str = include_str!("ui.html");
const WIDGET: &str = include_str!("widget.html");
const VERSION: &str = env!("CARGO_PKG_VERSION");

#[derive(Debug)]
enum UserEv {
    Main(String),
    Widget(String),
    Tray(String),
    /// Something the page should hear about right away (duplicate, all done, ...).
    Notice(serde_json::Value),
    /// From the updater thread: upd_found / upd_none / upd_fail / upd_progress / upd_error / upd_done.
    Update(serde_json::Value),
}

#[derive(Serialize, Deserialize, Default, Clone)]
#[serde(default)]
struct Config {
    engine: Settings,
    ui: UiPrefs,
}

fn load_config(dir: &std::path::Path) -> Config {
    std::fs::read(dir.join("app.json")).ok().and_then(|b| serde_json::from_slice(&b).ok()).unwrap_or_default()
}

fn save_config(dir: &std::path::Path, c: &Config) {
    if let Ok(b) = serde_json::to_vec_pretty(c) {
        let tmp = dir.join("app.json.tmp");
        if std::fs::write(&tmp, b).is_ok() {
            let _ = std::fs::rename(&tmp, dir.join("app.json"));
        }
    }
}

fn skin_colors(skin: &str) -> (u32, u32, bool) {
    match skin {
        "graphite" => (0x0014_1110, 0x00f2_eeec, true),
        "daylight" => (0x00fa_f5f4, 0x0033_1915, false),
        _ => (0x0026_0b08, 0x00ff_f4f2, true),
    }
}

struct App {
    cfg: Config,
    data: PathBuf,
    engine: Option<Engine>,
    rt: tokio::runtime::Runtime,
    live: Arc<Mutex<HashMap<u64, Live>>>,
    hub: Arc<pipe::Hub>,
    capture_min: Arc<AtomicU64>,
    applied_limit: Option<u64>,
    fullscreen: bool,
    clip_seq: u32,
    offered: Vec<String>,
    after_all_at: Option<Instant>,
    last_game_check: Instant,
    last_clip_check: Instant,
    utc_offset: i64,
    pending: Option<updater::Release>,
    whatsnew: Option<updater::Release>,
    lang: Arc<Mutex<String>>,
    proxy: EventLoopProxy<UserEv>,
}

impl App {
    fn engine(&self) -> &Engine {
        self.engine.as_ref().expect("engine running")
    }

    fn send(&self, c: Command) {
        self.engine().send(c);
    }

    /// The engine gets the user's settings with the game-mode cap folded into the speed limit.
    fn push_settings(&mut self) {
        let mut s = self.cfg.engine.clone();
        s.speed_limit = sys::effective_limit(s.speed_limit, self.fullscreen, self.cfg.ui.game_mode, self.cfg.ui.game_limit);
        self.applied_limit = s.speed_limit;
        self.send(Command::SetSettings(s));
    }

    fn totals(&self) -> serde_json::Value {
        let items = self.engine().items();
        let live = self.live.lock().unwrap();
        let running: Vec<_> = items.iter().filter(|i| matches!(i.state, JobState::Running | JobState::Probing)).collect();
        let speed: u64 = running.iter().filter_map(|i| live.get(&i.id)).map(|l| l.speed).sum();
        let conns: u64 = running.iter().filter_map(|i| live.get(&i.id)).map(|l| l.conns as u64).sum();
        let queued = items.iter().filter(|i| i.state == JobState::Queued).count();
        let fin: Vec<(Option<u64>, u64)> = items.iter().map(|i| (i.finished, i.size.unwrap_or(i.done))).collect();
        let (today_bytes, today_files) = bridge::today_totals(&fin, engine::queue::now_secs(), self.utc_offset);
        let disk = engine::http::disk_info(&self.cfg.engine.download_dir)
            .or_else(|_| engine::http::disk_info(self.cfg.engine.download_dir.parent().unwrap_or(&self.cfg.engine.download_dir)))
            .ok();
        json!({
            "speed": speed, "conns": conns, "running": running.len(), "queued": queued,
            "todayBytes": today_bytes, "todayFiles": today_files,
            "diskFree": disk.as_ref().map(|d| d.0), "fs": disk.map(|d| d.1),
            "limit": self.applied_limit, "game": self.fullscreen && self.cfg.ui.game_mode,
            "ext": self.hub.connected() > 0,
            "afterAll": self.after_all_at.map(|t| t.saturating_duration_since(Instant::now()).as_secs()),
        })
    }

    fn snapshot_js(&self) -> String {
        let items = self.engine().items();
        let live = self.live.lock().unwrap().clone();
        let snap = bridge::snapshot(&items, &live, self.totals());
        format!("window.kdm&&kdm.snap({snap})")
    }

    fn init_js(&self) -> String {
        let s = json!({ "settings": self.cfg.engine, "ui": self.cfg.ui, "version": VERSION, "startup": sys::startup_enabled() });
        format!("window.kdm&&kdm.init({s})")
    }

    fn item_path(&self, id: u64) -> Option<PathBuf> {
        self.engine().items().into_iter().find(|i| i.id == id).map(|i| i.path)
    }

    fn add_text(&self, text: &str, o: &AddOpts) -> usize {
        let cmds = bridge::add_commands(text, o);
        let n = cmds.len();
        cmds.into_iter().for_each(|c| self.send(c));
        let yt = bridge::youtube_lines(text);
        for id in &yt {
            self.add_youtube(id.clone(), o.yt.clone(), o.paused, o.scheduled, None, None);
        }
        n + yt.len()
    }

    /// Convert in the background, then add the direct link. `replace` drops the old item first (refresh).
    fn add_youtube(&self, id: String, c: youtube::Choice, paused: bool, scheduled: bool, dir: Option<PathBuf>, replace: Option<u64>) {
        let h = self.engine().handle();
        let proxy = self.proxy.clone();
        let _ = proxy.send_event(UserEv::Notice(json!({"t": "ytBusy"})));
        self.rt.spawn(async move {
            match youtube::resolve(&id, &c).await {
                Ok(r) => {
                    if let Some(old) = replace {
                        h.send(Command::Remove { id: old, delete_file: true });
                    }
                    h.send(Command::Add(engine::queue::AddRequest::Url(engine::queue::UrlAdd {
                        url: Some(r.url),
                        headers: youtube::download_headers(),
                        file_name: Some(r.file_name),
                        dir,
                        paused,
                        scheduled,
                        source: c.source(&id),
                        ..Default::default()
                    })));
                }
                Err(e) => {
                    let _ = proxy.send_event(UserEv::Notice(json!({"t": "ytFailed", "err": e})));
                }
            }
        });
    }

    fn yt_choice(&self) -> youtube::Choice {
        let (f, q) = self.cfg.ui.yt.split_once(':').unwrap_or(("mp4", "720"));
        youtube::Choice::new(f, q.parse().unwrap_or(720))
    }

    fn add_torrent_bytes(&self, b: Vec<u8>) {
        self.send(Command::Add(engine::queue::AddRequest::Torrent(engine::torrent::TorrentAdd {
            source: engine::torrent::TorrentSource::Bytes(b),
            ..Default::default()
        })));
    }

    /// Handle one page message. Returns JS to run in the page that sent it, if any.
    fn handle(&mut self, raw: &str, main: &Window, widget: &Window) -> Option<String> {
        let msg = bridge::parse(raw)?;
        match msg {
            UiMsg::Init => {
                let mut js = format!("{};{}", self.init_js(), self.snapshot_js());
                if let Some(w) = self.whatsnew.take() {
                    js.push_str(&format!(";kdm.whatsNew({})", w.to_json()));
                } else if let Some(p) = &self.pending {
                    js.push_str(&format!(";kdm.update({},false)", p.to_json()));
                }
                return Some(js);
            }
            UiMsg::CheckUpdate => updater::spawn_manual(self.proxy.clone(), self.cfg.ui.lang.clone()),
            UiMsg::UpdateNow => {
                if let Some(r) = self.pending.clone() {
                    updater::spawn_install(self.proxy.clone(), r);
                }
            }
            UiMsg::UpdateLater => {
                if let Some(r) = &self.pending {
                    updater::snooze(&r.version);
                }
            }
            UiMsg::InstallExtension => {
                let dir = bundle::extension_dir(&self.data);
                bundle::install(&self.data);
                sys::open_path(&dir);
                let _ = std::process::Command::new("cmd").args(["/c", "start", "", "msedge", "edge://extensions"]).spawn();
                return Some(format!("kdm.extSteps({})", json!(dir)));
            }
            UiMsg::Add { text, paused, scheduled, sha256, format, quality } => {
                let yt = match (format, quality) {
                    (Some(f), Some(q)) => {
                        let c = youtube::Choice::new(&f, q);
                        self.cfg.ui.yt = format!("{}:{}", if c.mp3 { "mp3" } else { "mp4" }, c.quality);
                        save_config(&self.data, &self.cfg);
                        c
                    }
                    _ => self.yt_choice(),
                };
                let n = self.add_text(&text, &AddOpts { paused, scheduled, sha256, source: "manual".into(), headers: vec![], yt });
                if n == 0 {
                    return Some("kdm.toast('badLink')".into());
                }
            }
            UiMsg::AddFromClipboard => {
                let t = sys::clipboard_text().unwrap_or_default();
                if !bridge::youtube_lines(&t).is_empty() {
                    return Some(format!("kdm.ytPick({})", json!(t)));
                }
                if self.add_text(&t, &AddOpts { source: "clipboard".into(), yt: self.yt_choice(), ..Default::default() }) == 0 {
                    return Some("kdm.toast('noLinkInClipboard')".into());
                }
            }
            UiMsg::AddTorrentFile { path } => {
                if let Ok(b) = std::fs::read(&path) {
                    self.add_torrent_bytes(b);
                }
            }
            UiMsg::PickTorrent => {
                if let Some(p) = rfd::FileDialog::new().add_filter("Torrent", &["torrent"]).pick_file() {
                    if let Ok(b) = std::fs::read(&p) {
                        self.add_torrent_bytes(b);
                    }
                }
            }
            UiMsg::PickDir => {
                if let Some(p) = rfd::FileDialog::new().set_directory(&self.cfg.engine.download_dir).pick_folder() {
                    return Some(format!("kdm.pickedDir({})", json!(p)));
                }
            }
            UiMsg::Pause { id } => self.send(Command::Pause(id)),
            UiMsg::Resume { id } => self.send(Command::Resume(id)),
            UiMsg::Remove { id, delete } => self.send(Command::Remove { id, delete_file: delete }),
            UiMsg::PauseAll => self.send(Command::PauseAll),
            UiMsg::ResumeAll => self.send(Command::ResumeAll),
            UiMsg::ReplaceUrl { id, url } => match url::Url::parse(url.trim()) {
                Ok(u) => self.send(Command::ReplaceUrl { id, url: u, headers: vec![] }),
                Err(_) => return Some("kdm.toast('badLink')".into()),
            },
            UiMsg::RefreshLink { id } => {
                let Some(it) = self.engine().items().into_iter().find(|i| i.id == id) else { return None };
                if let Some((vid, c)) = youtube::from_source(&it.source) {
                    if !matches!(it.state, JobState::Running | JobState::Probing) {
                        self.add_youtube(vid, c, false, false, it.path.parent().map(|p| p.to_path_buf()), Some(id));
                    }
                    return None;
                }
                let referrer = it.headers.iter().find(|(k, _)| k.eq_ignore_ascii_case("referer")).map(|(_, v)| v.clone());
                let sent = self.hub.broadcast(&json!({
                    "t": "refresh", "id": id, "referrer": referrer, "filename": it.name, "size": it.size, "url": it.url.as_str(),
                }));
                return Some(if sent == 0 { "kdm.toast('refreshNeedsExtension')".into() } else { "kdm.toast('refreshing')".into() });
            }
            UiMsg::Select { id, files } => self.send(Command::SelectFiles { id, files }),
            UiMsg::Open { id } => {
                if let Some(p) = self.item_path(id) {
                    sys::open_path(&p);
                }
            }
            UiMsg::Watch { id, file } => {
                let it = self.engine().items().into_iter().find(|i| i.id == id)?;
                if matches!(it.state, JobState::Paused | JobState::Failed(_)) {
                    self.send(Command::Resume(id));
                }
                let url = self.engine().stream_url(id, file)?;
                let name = if it.kind == engine::queue::ItemKind::Torrent {
                    let f = file.unwrap_or_else(|| engine::stream::pick_torrent_file(&it));
                    it.files.iter().find(|x| x.idx == f).map(|x| x.path.clone()).unwrap_or(it.name.clone())
                } else {
                    it.name.clone()
                };
                if let Some(vlc) = sys::find_player() {
                    let title = name.rsplit(['/', '\\']).next().unwrap_or(&name).to_string();
                    let _ = std::process::Command::new(vlc).arg(&url).arg(format!(":meta-title={title}")).spawn();
                    return Some("kdm.toast('watchOpening')".into());
                }
                if engine::stream::browser_plays(&name) {
                    sys::open_path(std::path::Path::new(&url));
                    return Some("kdm.toast('watchBrowser')".into());
                }
                sys::open_path(std::path::Path::new("https://www.videolan.org/vlc/"));
                return Some("kdm.toast('needVlc')".into());
            }
            UiMsg::Folder { id } => {
                if let Some(p) = self.item_path(id) {
                    sys::show_in_folder(&p);
                }
            }
            UiMsg::OpenDownloads => {
                let _ = std::fs::create_dir_all(&self.cfg.engine.download_dir);
                sys::open_path(&self.cfg.engine.download_dir);
            }
            UiMsg::SaveSettings { engine, ui } => {
                if ui.start_with_windows != sys::startup_enabled() {
                    sys::set_startup(ui.start_with_windows);
                }
                let (bg, fg, dark) = skin_colors(&ui.skin);
                sys::style_titlebar(main.hwnd() as *mut _, bg, fg, dark);
                self.capture_min.store(ui.capture_min, Ordering::Relaxed);
                *self.lang.lock().unwrap() = ui.lang.clone();
                self.cfg = Config { engine, ui };
                save_config(&self.data, &self.cfg);
                self.push_settings();
                return Some(self.init_js());
            }
            UiMsg::CancelAfterAll => self.after_all_at = None,
            UiMsg::ShowMain => {
                widget.set_visible(false);
                show(main);
            }
            UiMsg::HideWidget => widget.set_visible(false),
            UiMsg::Quit => {}
        }
        None
    }

    fn on_notice(&mut self, n: &serde_json::Value) {
        if n["t"] == "allDone" && self.cfg.engine.after_all != AfterAll::Nothing {
            self.after_all_at = Some(Instant::now() + Duration::from_secs(60));
        }
    }

    /// Periodic work: game mode, clipboard, after-all countdown. Returns JS notices for both pages.
    fn tick(&mut self) -> Vec<String> {
        let mut js = Vec::new();
        if self.last_game_check.elapsed() >= Duration::from_secs(3) {
            self.last_game_check = Instant::now();
            let fs = sys::fullscreen_active();
            if fs != self.fullscreen {
                self.fullscreen = fs;
                self.push_settings();
            }
        }
        if self.cfg.ui.clipboard && self.last_clip_check.elapsed() >= Duration::from_millis(700) {
            self.last_clip_check = Instant::now();
            let seq = sys::clipboard_seq();
            if seq != self.clip_seq {
                self.clip_seq = seq;
                if let Some(link) = sys::clipboard_text().and_then(|t| sys::download_link(&t, &self.cfg.engine.categories)) {
                    let known = self.engine().items().iter().any(|i| i.url.as_str() == link);
                    if !known && !self.offered.contains(&link) {
                        self.offered.push(link.clone());
                        js.push(format!("window.kdm&&kdm.offer({})", json!(link)));
                    }
                }
            }
        }
        for _ in self.hub.failed.lock().unwrap().drain(..) {
            js.push("window.kdm&&kdm.toast('refreshFailed')".into());
        }
        if let Some(t) = self.after_all_at {
            if Instant::now() >= t {
                self.after_all_at = None;
                sys::after_all(self.cfg.engine.after_all);
            }
        }
        js
    }

    fn tray_tip(&self) -> String {
        let live = self.live.lock().unwrap();
        let speed: u64 = live.values().map(|l| l.speed).sum();
        let running = self.engine().items().iter().filter(|i| i.state == JobState::Running).count();
        if running == 0 { "KDM by Kermi".into() } else { format!("KDM: {running} running, {:.1} MB/s", speed as f64 / 1e6) }
    }

    fn shutdown(&mut self) {
        if let Some(e) = self.engine.take() {
            self.rt.block_on(async { tokio::time::timeout(Duration::from_secs(8), e.shutdown()).await.ok() });
        }
    }
}

fn show(w: &Window) {
    w.set_visible(true);
    w.set_minimized(false);
    w.set_focus();
}

/// Bottom-right corner of the primary monitor, just above the taskbar.
fn widget_position(w: &Window) -> LogicalPosition<f64> {
    let m = w.primary_monitor().or_else(|| w.current_monitor());
    let (sw, sh, scale) = m.map(|m| (m.size().width as f64, m.size().height as f64, m.scale_factor())).unwrap_or((1920.0, 1080.0, 1.0));
    LogicalPosition::new(sw / scale - 372.0, sh / scale - 56.0 - 400.0)
}

fn main() {
    let args: Vec<String> = std::env::args().collect();
    let start_hidden = args.iter().any(|a| a == "--tray");
    let updated = args.iter().any(|a| a == "--updated");
    if updated {
        // the old process is still closing: give it a moment to let go of the single-instance mutex
        std::thread::sleep(Duration::from_millis(2500));
    }
    updater::cleanup();
    sys::refresh_install_icon();
    if sys::already_running() {
        return;
    }
    let data = sys::data_dir();
    let _ = std::fs::create_dir_all(&data);
    let cfg = load_config(&data);

    let rt = tokio::runtime::Builder::new_multi_thread().enable_all().worker_threads(4).build().expect("runtime");
    let (engine, mut rx) = {
        let _g = rt.enter();
        Engine::start(data.clone(), cfg.engine.clone())
    };

    // Browser extension bridge: named pipe for kdm-nmhost.exe, registered with Chrome and Edge.
    let hub = Arc::new(pipe::Hub::default());
    let capture_min = Arc::new(AtomicU64::new(cfg.ui.capture_min));
    {
        let cm = capture_min.clone();
        let pong: Arc<dyn Fn() -> serde_json::Value + Send + Sync> = Arc::new(move || json!({ "captureMin": cm.load(Ordering::Relaxed) }));
        rt.spawn(pipe::serve(pipe::pipe_name(&sys::instance_suffix()), engine.handle(), hub.clone(), pong));
        if let Some(host) = bundle::install(&data) {
            let _ = sys::register_native_host(&host, &data);
        }
    }

    let event_loop = EventLoopBuilder::<UserEv>::with_user_event().build();
    let proxy: EventLoopProxy<UserEv> = event_loop.create_proxy();

    // Engine events: live numbers go to a shared map; notable ones wake the UI at once.
    let live: Arc<Mutex<HashMap<u64, Live>>> = Arc::new(Mutex::new(HashMap::new()));
    {
        let (live, proxy) = (live.clone(), proxy.clone());
        rt.spawn(async move {
            while let Some(e) = rx.recv().await {
                match e {
                    EngineEvent::Progress { id, speed, conns, .. } => {
                        let mut l = live.lock().unwrap();
                        let e = l.entry(id).or_default();
                        e.speed = speed;
                        e.conns = conns;
                    }
                    EngineEvent::Segments { id, segs } => live.lock().unwrap().entry(id).or_default().segs = segs,
                    EngineEvent::Removed { id } => {
                        live.lock().unwrap().remove(&id);
                    }
                    EngineEvent::Duplicate { existing } => {
                        let _ = proxy.send_event(UserEv::Notice(json!({"t": "duplicate", "id": existing})));
                    }
                    EngineEvent::ReplaceRejected { id } => {
                        let _ = proxy.send_event(UserEv::Notice(json!({"t": "replaceRejected", "id": id})));
                    }
                    EngineEvent::AllDone => {
                        let _ = proxy.send_event(UserEv::Notice(json!({"t": "allDone"})));
                    }
                    EngineEvent::State { id, state: JobState::Done } => {
                        let _ = proxy.send_event(UserEv::Notice(json!({"t": "done", "id": id})));
                    }
                    _ => {}
                }
            }
        });
    }

    let icon = Icon::from_rgba(include_bytes!("../assets/icon64.rgba").to_vec(), 64, 64).ok();
    let main_win = WindowBuilder::new()
        .with_title("KDM by Kermi")
        .with_window_icon(icon.clone())
        .with_inner_size(LogicalSize::new(1180.0, 760.0))
        .with_min_inner_size(LogicalSize::new(940.0, 600.0))
        .with_visible(!start_hidden)
        .build(&event_loop)
        .expect("window");
    let (bg, fg, dark) = skin_colors(&cfg.ui.skin);
    sys::style_titlebar(main_win.hwnd() as *mut _, bg, fg, dark);

    let widget_win = WindowBuilder::new()
        .with_title("KDM")
        .with_decorations(false)
        .with_always_on_top(true)
        .with_skip_taskbar(true)
        .with_resizable(false)
        .with_visible(false)
        .with_inner_size(LogicalSize::new(352.0, 400.0))
        .build(&event_loop)
        .expect("widget");
    widget_win.set_outer_position(widget_position(&widget_win));

    // WebView2 shows a blank page when its data folder does not exist yet.
    let wv_dir = data.join("webview");
    let _ = std::fs::create_dir_all(&wv_dir);
    if let Ok(port) = std::env::var("KDM_DEBUG_PORT") {
        // SAFETY: set before any WebView2 thread exists.
        unsafe { std::env::set_var("WEBVIEW2_ADDITIONAL_BROWSER_ARGUMENTS", format!("--remote-debugging-port={port}")) };
    }
    let mut ctx = WebContext::new(Some(wv_dir));
    let p1 = proxy.clone();
    let main_view: WebView = WebViewBuilder::new_with_web_context(&mut ctx)
        .with_html(UI)
        .with_ipc_handler(move |r| {
            let _ = p1.send_event(UserEv::Main(r.body().clone()));
        })
        .build(&main_win)
        .expect("webview");
    let p2 = proxy.clone();
    let widget_view: WebView = WebViewBuilder::new_with_web_context(&mut ctx)
        .with_html(WIDGET)
        .with_ipc_handler(move |r| {
            let _ = p2.send_event(UserEv::Widget(r.body().clone()));
        })
        .build(&widget_win)
        .expect("widget view");

    let ar = cfg.ui.lang == "ar";
    let menu = Menu::new();
    let _ = menu.append_items(&[
        &MenuItem::with_id("open", if ar { "فتح KDM" } else { "Open KDM" }, true, None),
        &MenuItem::with_id("pauseAll", if ar { "إيقاف الكل" } else { "Pause all" }, true, None),
        &MenuItem::with_id("resumeAll", if ar { "استكمال الكل" } else { "Resume all" }, true, None),
        &PredefinedMenuItem::separator(),
        &MenuItem::with_id("quit", if ar { "خروج" } else { "Quit" }, true, None),
    ]);
    let mut tb = TrayIconBuilder::new().with_menu(Box::new(menu)).with_menu_on_left_click(false).with_tooltip("KDM by Kermi");
    if let Ok(i) = tray_icon::Icon::from_rgba(include_bytes!("../assets/icon64.rgba").to_vec(), 64, 64) {
        tb = tb.with_icon(i);
    }
    let tray = tb.build().ok();
    let p3 = proxy.clone();
    MenuEvent::set_event_handler(Some(move |e: MenuEvent| {
        let _ = p3.send_event(UserEv::Tray(e.id.0.clone()));
    }));
    let p4 = proxy.clone();
    TrayIconEvent::set_event_handler(Some(move |e: TrayIconEvent| match e {
        TrayIconEvent::Click { button: MouseButton::Left, button_state: MouseButtonState::Up, .. } => {
            let _ = p4.send_event(UserEv::Tray("widget".into()));
        }
        TrayIconEvent::DoubleClick { button: MouseButton::Left, .. } => {
            let _ = p4.send_event(UserEv::Tray("open".into()));
        }
        _ => {}
    }));
    sys::promote_tray_icon();

    let lang = Arc::new(Mutex::new(cfg.ui.lang.clone()));
    {
        let l = lang.clone();
        updater::spawn_checker(proxy.clone(), move || l.lock().map(|x| x.clone()).unwrap_or_else(|_| "ar".into()));
    }
    let mut app = App {
        cfg,
        data,
        engine: Some(engine),
        rt,
        live,
        hub,
        capture_min,
        applied_limit: None,
        fullscreen: false,
        clip_seq: sys::clipboard_seq(),
        offered: Vec::new(),
        after_all_at: None,
        last_game_check: Instant::now(),
        last_clip_check: Instant::now(),
        utc_offset: sys::utc_offset_secs(),
        pending: None,
        whatsnew: if updated { updater::take_whatsnew() } else { None },
        lang: lang.clone(),
        proxy: proxy.clone(),
    };
    app.applied_limit = app.cfg.engine.speed_limit;
    let mut last_push = Instant::now();
    let mut last_tip = Instant::now();

    event_loop.run(move |event, _, flow| {
        *flow = ControlFlow::WaitUntil(Instant::now() + Duration::from_millis(250));
        let mut quit = false;
        match event {
            Event::UserEvent(UserEv::Main(raw)) => {
                if raw.contains("\"quit\"") {
                    quit = true;
                } else if let Some(js) = app.handle(&raw, &main_win, &widget_win) {
                    let _ = main_view.evaluate_script(&js);
                    if raw.contains("saveSettings") {
                        let _ = widget_view.evaluate_script(&app.init_js());
                    }
                }
            }
            Event::UserEvent(UserEv::Widget(raw)) => {
                if let Some(js) = app.handle(&raw, &main_win, &widget_win) {
                    let _ = widget_view.evaluate_script(&js);
                }
            }
            Event::UserEvent(UserEv::Update(v)) => {
                let s = |k: &str| v[k].as_str().unwrap_or("").to_string();
                match v["t"].as_str().unwrap_or("") {
                    "upd_found" => {
                        let rel = &v["rel"];
                        let r = updater::Release {
                            version: rel["version"].as_str().unwrap_or("").into(),
                            notes_en: rel["notes_en"].as_str().unwrap_or("").into(),
                            notes_ar: rel["notes_ar"].as_str().unwrap_or("").into(),
                            url: s("url"),
                            sha: s("sha"),
                            mandatory: rel["mandatory"].as_bool().unwrap_or(false),
                        };
                        if updater::newer(&r.version, updater::VERSION) {
                            let manual = v["manual"].as_bool().unwrap_or(false);
                            let ask = manual || r.mandatory || !updater::snoozed(&r.version);
                            let js = format!("window.kdm&&kdm.update({},{})", r.to_json(), ask);
                            app.pending = Some(r);
                            let _ = main_view.evaluate_script(&js);
                        }
                    }
                    "upd_none" => {
                        let _ = main_view.evaluate_script("kdm.toast('upToDate')");
                    }
                    "upd_fail" => {
                        let _ = main_view.evaluate_script("kdm.toast('updFail')");
                    }
                    "upd_progress" => {
                        let _ = main_view.evaluate_script(&format!("kdm.updProgress({})", v["pct"].as_u64().unwrap_or(0)));
                    }
                    "upd_error" => {
                        let _ = main_view.evaluate_script(&format!("kdm.updError({})", json!(s("code"))));
                    }
                    "upd_done" => quit = true,
                    _ => {}
                }
            }
            Event::UserEvent(UserEv::Notice(n)) => {
                app.on_notice(&n);
                let js = format!("window.kdm&&kdm.notice({n})");
                let _ = main_view.evaluate_script(&js);
                let _ = widget_view.evaluate_script(&js);
            }
            Event::UserEvent(UserEv::Tray(id)) => match id.as_str() {
                "open" => {
                    widget_win.set_visible(false);
                    show(&main_win);
                }
                "widget" => {
                    if widget_win.is_visible() {
                        widget_win.set_visible(false);
                    } else {
                        widget_win.set_outer_position(widget_position(&widget_win));
                        let _ = widget_view.evaluate_script(&app.snapshot_js());
                        show(&widget_win);
                    }
                }
                "pauseAll" => app.send(Command::PauseAll),
                "resumeAll" => app.send(Command::ResumeAll),
                "quit" => quit = true,
                _ => {}
            },
            Event::WindowEvent { window_id, event: WindowEvent::CloseRequested, .. } if window_id == main_win.id() => {
                if app.cfg.ui.close_to_tray {
                    main_win.set_visible(false);
                } else {
                    quit = true;
                }
            }
            Event::WindowEvent { window_id, event: WindowEvent::Focused(false), .. } if window_id == widget_win.id() => {
                widget_win.set_visible(false);
            }
            Event::NewEvents(StartCause::ResumeTimeReached { .. }) => {
                for js in app.tick() {
                    let _ = main_view.evaluate_script(&js);
                    let _ = widget_view.evaluate_script(&js);
                    if !main_win.is_visible() && !widget_win.is_visible() {
                        widget_win.set_outer_position(widget_position(&widget_win));
                        show(&widget_win);
                    }
                }
            }
            _ => {}
        }
        if last_push.elapsed() >= Duration::from_millis(400) && app.engine.is_some() {
            last_push = Instant::now();
            let js = app.snapshot_js();
            if main_win.is_visible() && !main_win.is_minimized() {
                let _ = main_view.evaluate_script(&js);
            }
            if widget_win.is_visible() {
                let _ = widget_view.evaluate_script(&js);
            }
        }
        if last_tip.elapsed() >= Duration::from_secs(2) && app.engine.is_some() {
            last_tip = Instant::now();
            if let Some(t) = &tray {
                let _ = t.set_tooltip(Some(app.tray_tip()));
            }
        }
        if quit {
            main_win.set_visible(false);
            widget_win.set_visible(false);
            app.shutdown();
            *flow = ControlFlow::Exit;
        }
    });
}
