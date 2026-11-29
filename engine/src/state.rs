//! Resume sidecar `<file>.kdm.json`: what was asked, what the server promised, how far each segment got.

use crate::plan::Segment;
use crate::probe::RemoteInfo;
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};
use url::Url;

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Sidecar {
    pub url: Url,
    pub final_url: Url,
    pub size: u64,
    pub etag: Option<String>,
    pub last_modified: Option<String>,
    pub segs: Vec<Segment>,
}

impl Sidecar {
    pub fn new(url: &Url, info: &RemoteInfo, segs: Vec<Segment>) -> Sidecar {
        Sidecar {
            url: url.clone(),
            final_url: info.final_url.clone(),
            size: info.size.unwrap_or(0),
            etag: info.etag.clone(),
            last_modified: info.last_modified.clone(),
            segs,
        }
    }

    pub fn done_bytes(&self) -> u64 {
        self.segs.iter().map(|s| s.pos - s.start).sum()
    }
}

pub fn sidecar_path(path: &Path) -> PathBuf {
    let mut s = path.as_os_str().to_owned();
    s.push(".kdm.json");
    PathBuf::from(s)
}

/// `None` when missing or unreadable (a broken sidecar just means starting over).
pub fn load(path: &Path) -> Option<Sidecar> {
    let text = std::fs::read(sidecar_path(path)).ok()?;
    serde_json::from_slice(&text).ok()
}

/// Write to a temp file and rename, so a crash never leaves half a sidecar.
pub fn save(path: &Path, sc: &Sidecar) -> std::io::Result<()> {
    let p = sidecar_path(path);
    let mut tmp = p.as_os_str().to_owned();
    tmp.push(".tmp");
    std::fs::write(&tmp, serde_json::to_vec(sc).map_err(std::io::Error::other)?)?;
    std::fs::rename(&tmp, &p)
}

pub fn remove(path: &Path) {
    let _ = std::fs::remove_file(sidecar_path(path));
}

/// The new answer describes the same file: ranges, same size, and the same ETag
/// (or, when neither has an ETag, the same Last-Modified).
pub fn can_replace_url(old: &Sidecar, new: &RemoteInfo) -> bool {
    new.ranges
        && new.size == Some(old.size)
        && match (&old.etag, &new.etag) {
            (Some(a), Some(b)) => a == b,
            (None, None) => old.last_modified == new.last_modified,
            _ => false,
        }
}
