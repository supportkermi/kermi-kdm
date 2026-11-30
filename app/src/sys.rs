#![allow(unsafe_op_in_unsafe_fn)]
//! Windows helpers: data folder, single instance, title bar, shell, clipboard, focus-assist detection.

use engine::queue::{AfterAll, Category};
use std::ffi::c_void;
use std::path::{Path, PathBuf};
use windows::core::{w, PCWSTR};
use windows::Win32::Foundation::{GetLastError, HWND};
use windows::Win32::Graphics::Dwm::DwmSetWindowAttribute;
use windows::Win32::System::Registry::{RegDeleteKeyValueW, RegGetValueW, RegSetKeyValueW, HKEY_CURRENT_USER, REG_SZ, RRF_RT_REG_SZ};
use windows::Win32::System::Threading::CreateMutexW;

pub fn data_dir() -> PathBuf {
    if let Some(d) = std::env::var_os("KDM_DATA") {
        return PathBuf::from(d);
    }
    std::env::var_os("APPDATA").map(PathBuf::from).unwrap_or_else(std::env::temp_dir).join("Kermi").join("KDM")
}

pub fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

pub fn instance_suffix() -> String {
    std::env::var("KDM_INSTANCE").unwrap_or_default()
}

/// True when another KDM already holds the named mutex (kept open for the process lifetime).
pub fn already_running() -> bool {
    unsafe {
        let name = wide(&format!("Local\\Kermi.KDM.SingleInstance{}", instance_suffix()));
        match CreateMutexW(None, false, PCWSTR(name.as_ptr())) {
            Ok(_h) => GetLastError().0 == 183,
            Err(_) => false,
        }
    }
}

/// Title bar in the page colour (`bgr` = 0x00BBGGRR), with dark-mode caption buttons when `dark`.
pub fn style_titlebar(hwnd: *mut c_void, bgr: u32, text_bgr: u32, dark: bool) {
    let hwnd = HWND(hwnd);
    let set = |attr: i32, val: u32| unsafe {
        let _ = DwmSetWindowAttribute(hwnd, windows::Win32::Graphics::Dwm::DWMWINDOWATTRIBUTE(attr), &val as *const u32 as *const c_void, 4);
    };
    set(20, dark as u32);
    set(35, bgr);
    set(34, bgr);
    set(36, text_bgr);
}

pub fn open_path(p: &Path) {
    use windows::Win32::UI::Shell::ShellExecuteW;
    use windows::Win32::UI::WindowsAndMessaging::SW_SHOWNORMAL;
    let f = wide(&p.to_string_lossy());
    unsafe {
        ShellExecuteW(None, w!("open"), PCWSTR(f.as_ptr()), None, None, SW_SHOWNORMAL);
    }
}

/// VLC, which plays any format from a link while the file is still downloading.
pub fn find_player() -> Option<PathBuf> {
    use windows::Win32::System::Registry::HKEY_LOCAL_MACHINE;
    let mut cands = Vec::new();
    for root in [HKEY_LOCAL_MACHINE, HKEY_CURRENT_USER] {
        let mut buf = [0u16; 520];
        let mut sz = (buf.len() * 2) as u32;
        let ok = unsafe { RegGetValueW(root, w!("SOFTWARE\\VideoLAN\\VLC"), w!("InstallDir"), RRF_RT_REG_SZ, None, Some(buf.as_mut_ptr() as *mut c_void), Some(&mut sz)).0 == 0 };
        if ok {
            let n = buf.iter().position(|&c| c == 0).unwrap_or(buf.len());
            cands.push(PathBuf::from(String::from_utf16_lossy(&buf[..n])).join("vlc.exe"));
        }
    }
    for v in ["ProgramFiles", "ProgramW6432", "ProgramFiles(x86)"] {
        if let Some(p) = std::env::var_os(v) {
            cands.push(PathBuf::from(p).join("VideoLAN").join("VLC").join("vlc.exe"));
        }
    }
    cands.into_iter().find(|p| p.is_file())
}

/// Explorer with the file selected (the `.part` while it is still downloading, or the folder itself when the file is gone).
/// Uses the shell API, not `explorer /select,`: std quotes the whole argument when the path has a space,
/// and Explorer then ignores it and opens Documents.
pub fn show_in_folder(p: &Path) {
    let p = std::path::absolute(p).unwrap_or_else(|_| p.to_path_buf());
    let part = {
        let mut s = p.clone().into_os_string();
        s.push(".part");
        PathBuf::from(s)
    };
    let target = [p.clone(), part].into_iter().find(|c| c.exists());
    match target {
        Some(t) => {
            let shown = std::thread::spawn(move || select_in_explorer(&t)).join().unwrap_or(false);
            if !shown {
                if let Some(d) = p.parent() {
                    open_path(d);
                }
            }
        }
        None => {
            if let Some(d) = p.ancestors().skip(1).find(|d| d.is_dir()) {
                open_path(d);
            }
        }
    }
}

fn select_in_explorer(p: &Path) -> bool {
    use windows::Win32::System::Com::{CoInitializeEx, COINIT_APARTMENTTHREADED};
    use windows::Win32::UI::Shell::{ILFree, SHOpenFolderAndSelectItems, SHParseDisplayName};
    let s = p.to_string_lossy();
    let s = s.strip_prefix("\\\\?\\").unwrap_or(&s).replace('/', "\\");
    let f = wide(&s);
    unsafe {
        let _ = CoInitializeEx(None, COINIT_APARTMENTTHREADED);
        let mut pidl = std::ptr::null_mut();
        if SHParseDisplayName(PCWSTR(f.as_ptr()), None, &mut pidl, 0, None).is_err() || pidl.is_null() {
            return false;
        }
        let ok = SHOpenFolderAndSelectItems(pidl, None, 0).is_ok();
        ILFree(Some(pidl));
        ok
    }
}

/// The clipboard text is exactly one download link: a magnet, or http(s) whose file extension is a known category.
pub fn download_link(text: &str, cats: &[Category]) -> Option<String> {
    let t = text.trim();
    if t.is_empty() || t.contains(char::is_whitespace) {
        return None;
    }
    if t.starts_with("magnet:?") || crate::youtube::video_id(t).is_some() {
        return Some(t.to_string());
    }
    let u = url::Url::parse(t).ok()?;
    if !matches!(u.scheme(), "http" | "https") {
        return None;
    }
    let last = u.path_segments()?.next_back()?.to_string();
    engine::queue::category_for(&last, cats).map(|_| t.to_string())
}

/// The limit to apply: the user's own, or the game-mode cap while a full-screen app runs (whichever is lower).
pub fn effective_limit(user: Option<u64>, fullscreen: bool, game_mode: bool, game_limit: Option<u64>) -> Option<u64> {
    if !(fullscreen && game_mode) {
        return user;
    }
    match (user, game_limit) {
        (Some(a), Some(b)) => Some(a.min(b)),
        (a, b) => a.or(b),
    }
}

/// A game, a full-screen video, or a presentation is in front (Windows' own "busy" signal).
pub fn fullscreen_active() -> bool {
    use windows::Win32::UI::Shell::SHQueryUserNotificationState;
    unsafe { SHQueryUserNotificationState().map(|s| matches!(s.0, 2..=4)).unwrap_or(false) }
}

pub fn clipboard_seq() -> u32 {
    unsafe { windows::Win32::System::DataExchange::GetClipboardSequenceNumber() }
}

pub fn clipboard_text() -> Option<String> {
    use windows::Win32::Foundation::HGLOBAL;
    use windows::Win32::System::DataExchange::{CloseClipboard, GetClipboardData, OpenClipboard};
    use windows::Win32::System::Memory::{GlobalLock, GlobalUnlock};
    unsafe {
        OpenClipboard(None).ok()?;
        let r = (|| {
            let h = GetClipboardData(13).ok()?; // CF_UNICODETEXT
            let g = HGLOBAL(h.0);
            let p = GlobalLock(g) as *const u16;
            if p.is_null() {
                return None;
            }
            let mut n = 0;
            while *p.add(n) != 0 && n < 8192 {
                n += 1;
            }
            let s = String::from_utf16_lossy(std::slice::from_raw_parts(p, n));
            let _ = GlobalUnlock(g);
            Some(s)
        })();
        let _ = CloseClipboard();
        r
    }
}

/// Seconds to add to UTC to get local time.
pub fn utc_offset_secs() -> i64 {
    use windows::Win32::System::SystemInformation::{GetLocalTime, GetSystemTime};
    let (l, u) = unsafe { (GetLocalTime(), GetSystemTime()) };
    let m = |t: windows::Win32::Foundation::SYSTEMTIME| t.wDay as i64 * 1440 + t.wHour as i64 * 60 + t.wMinute as i64;
    let mut d = m(l) - m(u);
    if d > 14 * 60 {
        d -= 1440 * if l.wDay > u.wDay { (l.wDay - u.wDay) as i64 } else { 1 };
    } else if d < -14 * 60 {
        d += 1440;
    }
    d * 60
}

pub fn after_all(a: AfterAll) {
    match a {
        AfterAll::Nothing => {}
        AfterAll::Sleep => unsafe {
            let _ = windows::Win32::System::Power::SetSuspendState(false, false, false);
        },
        AfterAll::Shutdown => {
            let _ = std::process::Command::new("shutdown.exe").args(["/s", "/t", "0"]).spawn();
        }
    }
}

const RUN_KEY: PCWSTR = w!("Software\\Microsoft\\Windows\\CurrentVersion\\Run");
const RUN_NAME: PCWSTR = w!("Kermi KDM");

pub fn startup_enabled() -> bool {
    unsafe { RegGetValueW(HKEY_CURRENT_USER, RUN_KEY, RUN_NAME, RRF_RT_REG_SZ, None, None, None).0 == 0 }
}

pub fn set_startup(on: bool) {
    unsafe {
        if on {
            let Ok(exe) = std::env::current_exe() else { return };
            let value = wide(&format!("\"{}\" --tray", exe.display()));
            let _ = RegSetKeyValueW(HKEY_CURRENT_USER, RUN_KEY, RUN_NAME, REG_SZ.0, Some(value.as_ptr() as *const c_void), (value.len() * 2) as u32);
        } else {
            let _ = RegDeleteKeyValueW(HKEY_CURRENT_USER, RUN_KEY, RUN_NAME);
        }
    }
}

/// Windows 11 hides new tray icons in the overflow; mark ours "always show".
pub fn promote_tray_icon() {
    std::thread::spawn(|| {
        let Ok(me) = std::env::current_exe() else { return };
        let me = me.to_string_lossy().to_lowercase();
        for _ in 0..10 {
            std::thread::sleep(std::time::Duration::from_millis(1500));
            if unsafe { try_promote(&me) } {
                break;
            }
        }
    });
}

unsafe fn try_promote(me: &str) -> bool {
    use windows::core::PWSTR;
    use windows::Win32::System::Registry::{RegCloseKey, RegEnumKeyExW, RegOpenKeyExW, HKEY, KEY_READ};
    let base = r"Control Panel\NotifyIconSettings";
    let p = wide(base);
    let mut hk = HKEY::default();
    if RegOpenKeyExW(HKEY_CURRENT_USER, PCWSTR(p.as_ptr()), None, KEY_READ, &mut hk).0 != 0 {
        return false;
    }
    let mut found = false;
    for i in 0.. {
        let mut buf = [0u16; 256];
        let mut len = buf.len() as u32;
        if RegEnumKeyExW(hk, i, Some(PWSTR(buf.as_mut_ptr())), &mut len, None, None, None, None).0 != 0 {
            break;
        }
        let sub = format!(r"{base}\{}", String::from_utf16_lossy(&buf[..len as usize]));
        let sp = wide(&sub);
        let mut path = [0u16; 520];
        let mut sz = (path.len() * 2) as u32;
        let r = RegGetValueW(HKEY_CURRENT_USER, PCWSTR(sp.as_ptr()), w!("ExecutablePath"), RRF_RT_REG_SZ, None, Some(path.as_mut_ptr() as *mut c_void), Some(&mut sz));
        if r.0 != 0 {
            continue;
        }
        let exe = String::from_utf16_lossy(&path[..(sz as usize / 2).saturating_sub(1)]).to_lowercase();
        if exe == me {
            let one: u32 = 1;
            let _ = RegSetKeyValueW(HKEY_CURRENT_USER, PCWSTR(sp.as_ptr()), w!("IsPromoted"), 4, Some(&one as *const u32 as *const c_void), 4);
            found = true;
        }
    }
    let _ = RegCloseKey(hk);
    found
}


pub const HOST_NAME: &str = "one.kermi.kdm";
/// Unpacked/dev extension id (pinned by the manifest "key"); store ids get added here when published.
pub const EXTENSION_IDS: &[&str] = &["bflafpganemgdndpiljjookdopecamab"];

/// The native-messaging manifest Chrome and Edge read to find `kdm-nmhost.exe`.
pub fn host_manifest(nmhost: &Path) -> String {
    let origins: Vec<String> = EXTENSION_IDS.iter().map(|id| format!("chrome-extension://{id}/")).collect();
    serde_json::json!({
        "name": HOST_NAME,
        "description": "KDM by Kermi",
        "path": nmhost,
        "type": "stdio",
        "allowed_origins": origins,
    })
    .to_string()
}

/// Write the manifest next to the data and point Chrome + Edge at it (HKCU, no admin needed).
pub fn register_native_host(nmhost: &Path, data: &Path) -> std::io::Result<()> {
    let manifest = data.join(format!("{HOST_NAME}.json"));
    std::fs::write(&manifest, host_manifest(nmhost))?;
    let value = wide(&manifest.to_string_lossy());
    for key in [r"Software\Google\Chrome\NativeMessagingHosts", r"Software\Microsoft\Edge\NativeMessagingHosts"] {
        let k = wide(&format!(r"{key}\{HOST_NAME}"));
        unsafe {
            let _ = RegSetKeyValueW(HKEY_CURRENT_USER, PCWSTR(k.as_ptr()), None, REG_SZ.0, Some(value.as_ptr() as *const c_void), (value.len() * 2) as u32);
        }
    }
    Ok(())
}

/// Installs made before 1.0.3 point their shortcuts at <install dir>\kdm.ico. An in-app update only swaps
/// KDM.exe, so refresh that file with the embedded icon and tell Explorer to redraw icons.
pub fn refresh_install_icon() {
    const ICO: &[u8] = include_bytes!("../assets/kdm.ico");
    let Ok(exe) = std::env::current_exe() else { return };
    let Some(dir) = exe.parent() else { return };
    let ico = dir.join("kdm.ico");
    if !ico.exists() { return; }
    if std::fs::read(&ico).map(|b| b == ICO).unwrap_or(false) { return; }
    if std::fs::write(&ico, ICO).is_ok() {
        use windows::Win32::UI::Shell::{SHChangeNotify, SHCNE_ASSOCCHANGED, SHCNF_IDLIST};
        unsafe { SHChangeNotify(SHCNE_ASSOCCHANGED, SHCNF_IDLIST, None, None) };
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use engine::queue::default_categories;
    use std::path::Path;

    #[test]
    fn download_links_are_recognised() {
        let c = default_categories();
        assert_eq!(download_link(" https://cdn.example/setup.EXE ", &c).as_deref(), Some("https://cdn.example/setup.EXE"));
        assert_eq!(download_link("https://cdn.example/v.mp4?token=1", &c).as_deref(), Some("https://cdn.example/v.mp4?token=1"));
        assert!(download_link("magnet:?xt=urn:btih:abc", &c).is_some());
        assert!(download_link("https://news.example/article", &c).is_none());
        assert!(download_link("hello world https://x/a.zip", &c).is_none());
        assert!(download_link("https://x.example/a.zip\nhttps://x.example/b.zip", &c).is_none());
    }

    #[test]
    fn host_manifest_lists_path_and_origin() {
        let v: serde_json::Value = serde_json::from_str(&host_manifest(Path::new("C:/K/kdm-nmhost.exe"))).unwrap();
        assert_eq!(v["name"], "one.kermi.kdm");
        assert_eq!(v["type"], "stdio");
        assert_eq!(v["path"], "C:/K/kdm-nmhost.exe");
        assert_eq!(v["allowed_origins"][0], "chrome-extension://bflafpganemgdndpiljjookdopecamab/");
    }

    #[test]
    fn game_mode_limit_rules() {
        assert_eq!(effective_limit(None, true, true, Some(1_000)), Some(1_000));
        assert_eq!(effective_limit(Some(500), true, true, Some(1_000)), Some(500));
        assert_eq!(effective_limit(Some(5_000), false, true, Some(1_000)), Some(5_000));
        assert_eq!(effective_limit(None, true, false, Some(1_000)), None);
    }
}
