//! KDM download engine: segmented HTTP, torrents, queue. No UI code here.

pub mod filename;
pub mod probe;

use serde::{Deserialize, Serialize};

pub type DownloadId = u64;

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", content = "detail")]
pub enum JobState {
    Queued,
    Scheduled,
    Probing,
    Running,
    /// The internet is gone; the download continues by itself when it is back.
    WaitingNetwork,
    Paused,
    LinkExpired,
    Verifying,
    Extracting,
    Done,
    Failed(String),
}

#[derive(Debug, Clone, Serialize)]
#[serde(tag = "t")]
pub enum Event {
    /// Every 250 ms while running.
    Progress { id: DownloadId, done: u64, size: Option<u64>, speed: u64, conns: u16 },
    /// Every second while running: `(start, end, pos)` per connection segment, for the connection map.
    Segments { id: DownloadId, segs: Vec<(u64, u64, u64)> },
    State { id: DownloadId, state: JobState },
    Added { item: Box<queue::Item> },
    /// Name, path, size or category became known.
    Updated { item: Box<queue::Item> },
    Removed { id: DownloadId },
    /// The URL is already in the list; nothing was added.
    Duplicate { existing: DownloadId },
    /// The replacement link points at a different file.
    ReplaceRejected { id: DownloadId },
    /// Torrent file list became known.
    TorrentMeta { id: DownloadId, files: Vec<torrent::TFile> },
    /// Nothing running or queued any more (after-all actions hang on this).
    AllDone,
}

#[derive(Debug, thiserror::Error)]
pub enum EngineError {
    #[error("network: {0}")]
    Http(#[from] reqwest::Error),
    #[error("server answered {0}")]
    Status(u16),
    #[error("disk: {0}")]
    Io(#[from] std::io::Error),
    #[error("not enough disk space: need {need} bytes, {free} free")]
    NoSpace { need: u64, free: u64 },
    #[error("the target drive is FAT32 and cannot hold files over 4 GB")]
    Fat32TooBig,
    #[error("checksum does not match")]
    HashMismatch,
    #[error("the link expired")]
    LinkExpired,
    #[error("cancelled")]
    Cancelled,
    #[error("{0}")]
    Other(String),
}
pub mod plan;
pub mod http;
pub mod limiter;
pub mod retry;
pub mod state;
pub mod queue;
pub mod torrent;
pub mod net;
pub mod stream;
