//! BitTorrent through librqbit: one lazily started session shared by every torrent item.

use crate::http::Outcome;
use crate::queue::Item;
use crate::{DownloadId, EngineError, Event, JobState};
use librqbit::{AddTorrent, AddTorrentOptions, DhtSessionConfig, ListenerOptions, ManagedTorrent, Session, SessionOptions};
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};
use std::net::{Ipv4Addr, SocketAddr};
use std::num::NonZeroU32;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum TorrentSource {
    Magnet(String),
    File(PathBuf),
    /// Raw `.torrent` bytes (from the extension or a drop); the queue stores them as a file.
    Bytes(Vec<u8>),
}

impl Default for TorrentSource {
    fn default() -> Self {
        TorrentSource::Magnet(String::new())
    }
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct TorrentAdd {
    pub source: TorrentSource,
    /// Peers to try straight away, besides DHT and trackers.
    pub peers: Vec<SocketAddr>,
    /// File indexes to download; `None` = all.
    pub only_files: Option<Vec<usize>>,
    pub dir: Option<PathBuf>,
    pub paused: bool,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TFile {
    pub idx: usize,
    pub path: String,
    pub size: u64,
}

/// Seed until we gave back `ratio` times what we took.
pub fn should_stop_seeding(uploaded: u64, total: u64, ratio: f32) -> bool {
    total == 0 || uploaded as f64 >= ratio.max(0.0) as f64 * total as f64
}

pub struct TorrentConfig {
    pub out: PathBuf,
    pub dht: bool,
    pub listen_port: Option<u16>,
    pub upnp: bool,
    pub download_bps: Option<u64>,
}

pub struct Torrents {
    cfg: Mutex<TorrentConfig>,
    session: tokio::sync::OnceCell<Arc<Session>>,
    handles: Mutex<HashMap<DownloadId, Arc<ManagedTorrent>>>,
}

fn bps(v: Option<u64>) -> Option<NonZeroU32> {
    v.and_then(|b| NonZeroU32::new(b.min(u32::MAX as u64) as u32))
}

impl Torrents {
    pub fn new(cfg: TorrentConfig) -> Torrents {
        Torrents { cfg: Mutex::new(cfg), session: tokio::sync::OnceCell::new(), handles: Mutex::new(HashMap::new()) }
    }

    pub async fn session(&self) -> Result<Arc<Session>, EngineError> {
        self.session
            .get_or_try_init(|| async {
                let (out, opts) = {
                    let c = self.cfg.lock().unwrap();
                    let mut opts = SessionOptions {
                        dht: c.dht.then(DhtSessionConfig::default),
                        disable_local_service_discovery: !c.dht,
                        listen: c.listen_port.map(|p| ListenerOptions {
                            listen_addr: (Ipv4Addr::UNSPECIFIED, p).into(),
                            enable_upnp_port_forwarding: c.upnp,
                            ..Default::default()
                        }),
                        ..Default::default()
                    };
                    opts.ratelimits.download_bps = bps(c.download_bps);
                    (c.out.clone(), opts)
                };
                Session::new_with_opts(out, opts).await.map_err(|e| EngineError::Other(format!("torrent engine: {e:#}")))
            })
            .await
            .cloned()
    }

    pub fn set_rate(&self, download_bps: Option<u64>) {
        self.cfg.lock().unwrap().download_bps = download_bps;
        if let Some(s) = self.session.get() {
            s.ratelimits.set_download_bps(bps(download_bps));
        }
    }

    fn handle(&self, id: DownloadId) -> Option<Arc<ManagedTorrent>> {
        self.handles.lock().unwrap().get(&id).cloned()
    }

    /// The live torrent of an item, for streaming.
    pub fn handle_of(&self, id: DownloadId) -> Option<Arc<ManagedTorrent>> {
        self.handle(id)
    }

    pub async fn remove(&self, id: DownloadId, delete_files: bool) {
        let h = self.handles.lock().unwrap().remove(&id);
        if let (Some(h), Some(s)) = (h, self.session.get()) {
            let _ = s.delete(h.id().into(), delete_files).await;
        }
    }

    pub async fn select(&self, id: DownloadId, files: &[usize]) -> Result<(), EngineError> {
        let (Some(h), Some(s)) = (self.handle(id), self.session.get()) else { return Ok(()) };
        let set: HashSet<usize> = files.iter().copied().collect();
        s.update_only_files(&h, &set).await.map_err(|e| EngineError::Other(format!("{e:#}")))
    }

    pub async fn stop(&self) {
        if let Some(s) = self.session.get() {
            s.stop().await;
        }
    }
}

fn err(e: impl std::fmt::Display) -> EngineError {
    EngineError::Other(format!("torrent: {e}"))
}

/// Add (or re-attach to) the torrent and report progress until it is complete or cancelled.
#[allow(clippy::too_many_arguments)]
pub async fn run_torrent(
    id: DownloadId,
    add: TorrentAdd,
    out_dir: PathBuf,
    ratio: f32,
    torrents: Arc<Torrents>,
    items: Arc<Mutex<Vec<Item>>>,
    ev: mpsc::Sender<Event>,
    cancel: CancellationToken,
) -> Result<Outcome, EngineError> {
    let session = torrents.session().await?;
    let source = match &add.source {
        TorrentSource::Magnet(m) => AddTorrent::from_url(m.clone()),
        TorrentSource::File(p) => AddTorrent::from_bytes(std::fs::read(p)?),
        TorrentSource::Bytes(b) => AddTorrent::from_bytes(b.clone()),
    };
    std::fs::create_dir_all(&out_dir)?;
    // Without an explicit folder librqbit uses the session folder (the downloads folder) and puts
    // multi-file torrents in a sub-folder named after the torrent. A user-chosen folder is used as is.
    let opts = AddTorrentOptions {
        overwrite: true,
        output_folder: add.dir.as_ref().map(|d| d.to_string_lossy().into_owned()),
        only_files: add.only_files.clone(),
        initial_peers: (!add.peers.is_empty()).then(|| add.peers.clone()),
        ..Default::default()
    };
    let resp = tokio::select! {
        r = session.add_torrent(source, Some(opts)) => r.map_err(|e| err(format!("{e:#}")))?,
        _ = cancel.cancelled() => return Ok(Outcome::Cancelled),
    };
    let h = resp.into_handle().ok_or_else(|| err("no handle"))?;
    torrents.handles.lock().unwrap().insert(id, h.clone());
    if h.is_paused() {
        let _ = session.unpause(&h).await;
    }
    let _ = ev.try_send(Event::State { id, state: JobState::Running });
    let mut meta_sent = false;
    loop {
        if !meta_sent {
            if let Ok(files) = h.with_metadata(|m| {
                m.file_infos
                    .iter()
                    .enumerate()
                    .map(|(idx, f)| TFile { idx, path: f.relative_filename.to_string_lossy().into_owned(), size: f.len })
                    .collect::<Vec<_>>()
            }) {
                meta_sent = true;
                let name = h.name().unwrap_or_else(|| "torrent".into());
                let total: u64 = files.iter().map(|f| f.size).sum();
                let updated = {
                    let mut it = items.lock().unwrap();
                    it.iter_mut().find(|i| i.id == id).map(|i| {
                        i.name = name.clone();
                        i.path = out_dir.join(&name);
                        i.size = Some(total);
                        i.files = files.clone();
                        i.clone()
                    })
                };
                let _ = ev.try_send(Event::TorrentMeta { id, files });
                if let Some(i) = updated {
                    let _ = ev.try_send(Event::Updated { item: Box::new(i) });
                }
            }
        }
        let st = h.stats();
        if let Some(e) = &st.error {
            return Err(err(e));
        }
        let (speed, peers) = st
            .live
            .as_ref()
            .map(|l| (l.download_speed.as_bytes(), l.snapshot.peer_stats.live as u16))
            .unwrap_or((0, 0));
        let _ = ev.try_send(Event::Progress { id, done: st.progress_bytes, size: Some(st.total_bytes), speed, conns: peers });
        if st.finished && meta_sent {
            break;
        }
        tokio::select! {
            _ = tokio::time::sleep(Duration::from_millis(400)) => {}
            _ = cancel.cancelled() => {
                let _ = session.pause(&h).await;
                return Ok(Outcome::Cancelled);
            }
        }
    }
    // Finished: the file is usable now. Seed in the background until the ratio is met.
    let st = h.stats();
    if should_stop_seeding(st.uploaded_bytes, st.total_bytes, ratio) {
        let _ = session.pause(&h).await;
    } else {
        set_seeding(&items, id, true);
        let (items, session, h) = (items.clone(), session.clone(), h.clone());
        tokio::spawn(async move {
            loop {
                tokio::time::sleep(Duration::from_secs(5)).await;
                let st = h.stats();
                if st.error.is_some() || should_stop_seeding(st.uploaded_bytes, st.total_bytes, ratio) {
                    let _ = session.pause(&h).await;
                    set_seeding(&items, id, false);
                    return;
                }
            }
        });
    }
    Ok(Outcome::Done)
}

fn set_seeding(items: &Mutex<Vec<Item>>, id: DownloadId, on: bool) {
    if let Some(i) = items.lock().unwrap().iter_mut().find(|i| i.id == id) {
        i.seeding = on;
    }
}
