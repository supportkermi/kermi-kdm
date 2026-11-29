//! KDM ships as one exe: the native-messaging host and the browser extension are embedded and
//! unpacked into the data folder on start (only when they changed), so an update of KDM.exe updates them too.

use std::path::{Path, PathBuf};

macro_rules! ext_files {
    ($($p:literal),* $(,)?) => { &[$(($p, include_bytes!(concat!("../../extension/", $p)) as &[u8])),*] };
}

pub const EXTENSION: &[(&str, &[u8])] = ext_files!(
    "manifest.json",
    "background.js",
    "content.js",
    "popup.html",
    "popup.js",
    "_locales/en/messages.json",
    "_locales/ar/messages.json",
    "icons/icon16.png",
    "icons/icon32.png",
    "icons/icon48.png",
    "icons/icon128.png",
);

#[cfg(kdm_bundle)]
const NMHOST: Option<&[u8]> = Some(include_bytes!(env!("KDM_NMHOST_PATH")));
#[cfg(not(kdm_bundle))]
const NMHOST: Option<&[u8]> = None;

fn write_if_changed(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    if std::fs::read(path).map(|b| b == bytes).unwrap_or(false) {
        return Ok(());
    }
    if let Some(d) = path.parent() {
        std::fs::create_dir_all(d)?;
    }
    std::fs::write(path, bytes)
}

pub fn extension_dir(data: &Path) -> PathBuf {
    data.join("extension")
}

/// Unpack the extension; return the host exe to register (a copy next to KDM.exe wins, for development).
pub fn install(data: &Path) -> Option<PathBuf> {
    let ext = extension_dir(data);
    for (rel, bytes) in EXTENSION {
        let _ = write_if_changed(&ext.join(rel), bytes);
    }
    let beside = std::env::current_exe().ok()?.parent()?.join("kdm-nmhost.exe");
    if beside.exists() {
        return Some(beside);
    }
    let host = data.join("bin").join("kdm-nmhost.exe");
    // A running host keeps its exe locked; the old copy is fine until the browser restarts it.
    let _ = write_if_changed(&host, NMHOST?);
    host.exists().then_some(host)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unpacks_extension_once_and_rewrites_only_changes() {
        let d = std::env::temp_dir().join(format!("kdm-bundle-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        install(&d);
        let m = extension_dir(&d).join("manifest.json");
        assert!(std::fs::read_to_string(&m).unwrap().contains("\"manifest_version\": 3"));
        assert!(extension_dir(&d).join("_locales/ar/messages.json").exists());
        std::fs::write(&m, b"tampered").unwrap();
        install(&d);
        assert!(std::fs::read_to_string(&m).unwrap().contains("manifest_version"));
        let _ = std::fs::remove_dir_all(&d);
    }
}
