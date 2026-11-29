#![allow(unsafe_op_in_unsafe_fn)]
//! Kermi app standard: anonymous user counting + update messages. Every few hours the app asks the Kermi
//! `update` service for a newer version (sending only a random install id, its version and the UI language).
//! A newer release comes back with its What's New text; the app offers "Update now" (download, SHA-256 check,
//! swap the exe, restart) or "Remind me later". Same as BTSplit and Lino.

use crate::sys;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::ffi::c_void;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use tao::event_loop::EventLoopProxy;
use crate::UserEv;
use windows::core::{w, PCWSTR};
use windows::Win32::Networking::WinHttp::*;

pub const VERSION: &str = env!("CARGO_PKG_VERSION");
const CHECK_URL: &str = "https://antehyoqnlmdcugatqcd.supabase.co/functions/v1/update";
const SNOOZE_SECS: u64 = 24 * 3600;

#[derive(Clone, Debug)]
pub struct Release {
    pub version: String,
    pub notes_en: String,
    pub notes_ar: String,
    pub url: String,
    pub sha: String,
    pub mandatory: bool,
}

impl Release {
    pub fn to_json(&self) -> Value {
        json!({ "version": self.version, "notes_en": self.notes_en, "notes_ar": self.notes_ar, "mandatory": self.mandatory })
    }
}

fn now() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0)
}

fn parse(v: &str) -> [u32; 3] {
    let mut o = [0u32; 3];
    for (i, p) in v.split('.').take(3).enumerate() {
        o[i] = p.trim().parse().unwrap_or(0);
    }
    o
}
pub fn newer(a: &str, b: &str) -> bool {
    parse(a) > parse(b)
}

/// Random id made once per install. It is not linked to a person; it only lets the admin count installs.
pub fn install_id() -> String {
    let f = sys::data_dir().join("install_id");
    if let Ok(t) = std::fs::read_to_string(&f) {
        let t = t.trim();
        if t.len() == 36 {
            return t.to_string();
        }
    }
    let mut h = Sha256::new();
    h.update(now().to_le_bytes());
    h.update(std::process::id().to_le_bytes());
    let here = 0u8;
    h.update((&here as *const u8 as usize).to_le_bytes());
    h.update(SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.subsec_nanos()).unwrap_or(0).to_le_bytes());
    let d = h.finalize();
    let mut b: [u8; 16] = d[..16].try_into().unwrap();
    b[6] = (b[6] & 0x0f) | 0x40;
    b[8] = (b[8] & 0x3f) | 0x80;
    let x: String = b.iter().map(|v| format!("{:02x}", v)).collect();
    let id = format!("{}-{}-{}-{}-{}", &x[0..8], &x[8..12], &x[12..16], &x[16..20], &x[20..32]);
    let _ = std::fs::create_dir_all(sys::data_dir());
    let _ = std::fs::write(&f, &id);
    id
}

fn snooze_file() -> PathBuf {
    sys::data_dir().join("snooze.txt")
}
pub fn snooze(ver: &str) {
    let _ = std::fs::create_dir_all(sys::data_dir());
    let _ = std::fs::write(snooze_file(), format!("{} {}", ver, now() + SNOOZE_SECS));
}
pub fn snoozed(ver: &str) -> bool {
    let Ok(t) = std::fs::read_to_string(snooze_file()) else { return false };
    let mut it = t.split_whitespace();
    matches!((it.next(), it.next().and_then(|u| u.parse::<u64>().ok())), (Some(v), Some(until)) if v == ver && until > now())
}

// ---------------------------------------------------------------- what's new after restart
fn whatsnew_file() -> PathBuf {
    sys::data_dir().join("whatsnew.json")
}
pub fn save_whatsnew(r: &Release) {
    let v = json!({ "version": r.version, "notes_en": r.notes_en, "notes_ar": r.notes_ar });
    let _ = std::fs::write(whatsnew_file(), v.to_string());
}
/// The release we just updated to (shown once, then forgotten), if the running version matches.
pub fn take_whatsnew() -> Option<Release> {
    let t = std::fs::read_to_string(whatsnew_file()).ok()?;
    let _ = std::fs::remove_file(whatsnew_file());
    let v: Value = serde_json::from_str(&t).ok()?;
    let ver = v["version"].as_str()?.to_string();
    if ver != VERSION {
        return None;
    }
    Some(Release {
        version: ver,
        notes_en: v["notes_en"].as_str().unwrap_or("").into(),
        notes_ar: v["notes_ar"].as_str().unwrap_or("").into(),
        url: String::new(),
        sha: String::new(),
        mandatory: false,
    })
}

// ---------------------------------------------------------------- tiny WinHTTP client
struct Req {
    session: *mut c_void,
    conn: *mut c_void,
    req: *mut c_void,
}
impl Drop for Req {
    fn drop(&mut self) {
        unsafe {
            for h in [self.req, self.conn, self.session] {
                if !h.is_null() {
                    let _ = WinHttpCloseHandle(h);
                }
            }
        }
    }
}
fn split_url(url: &str) -> Option<(bool, String, u16, String)> {
    let (secure, rest) = if let Some(r) = url.strip_prefix("https://") { (true, r) } else { (false, url.strip_prefix("http://")?) };
    let (hostport, path) = match rest.find('/') {
        Some(i) => (&rest[..i], &rest[i..]),
        None => (rest, "/"),
    };
    let (host, port) = match hostport.rsplit_once(':') {
        Some((h, p)) => (h.to_string(), p.parse().ok()?),
        None => (hostport.to_string(), if secure { 443 } else { 80 }),
    };
    Some((secure, host, port, path.to_string()))
}
/// Sends a GET and returns the open request plus status code and content length (0 when unknown).
unsafe fn open_get(url: &str) -> Option<(Req, u16, u64)> {
    let (secure, host, port, path) = split_url(url)?;
    let agent = sys::wide(&format!("KDM/{}", VERSION));
    let session = WinHttpOpen(PCWSTR(agent.as_ptr()), WINHTTP_ACCESS_TYPE_AUTOMATIC_PROXY, PCWSTR::null(), PCWSTR::null(), 0);
    if session.is_null() {
        return None;
    }
    let mut r = Req { session, conn: std::ptr::null_mut(), req: std::ptr::null_mut() };
    let _ = WinHttpSetTimeouts(session, 8000, 8000, 20000, 30000);
    let h = sys::wide(&host);
    r.conn = WinHttpConnect(session, PCWSTR(h.as_ptr()), port, 0);
    if r.conn.is_null() {
        return None;
    }
    let p = sys::wide(&path);
    r.req = WinHttpOpenRequest(
        r.conn,
        w!("GET"),
        PCWSTR(p.as_ptr()),
        PCWSTR::null(),
        PCWSTR::null(),
        std::ptr::null_mut(),
        if secure { WINHTTP_FLAG_SECURE } else { WINHTTP_OPEN_REQUEST_FLAGS(0) },
    );
    if r.req.is_null() {
        return None;
    }
    WinHttpSendRequest(r.req, None, None, 0, 0, 0).ok()?;
    WinHttpReceiveResponse(r.req, std::ptr::null_mut()).ok()?;
    let mut code: u32 = 0;
    let mut len = 4u32;
    WinHttpQueryHeaders(
        r.req,
        WINHTTP_QUERY_STATUS_CODE | WINHTTP_QUERY_FLAG_NUMBER,
        PCWSTR::null(),
        Some(&mut code as *mut u32 as *mut c_void),
        &mut len,
        std::ptr::null_mut(),
    )
    .ok()?;
    let mut cl: u32 = 0;
    let mut l2 = 4u32;
    let total = if WinHttpQueryHeaders(
        r.req,
        WINHTTP_QUERY_CONTENT_LENGTH | WINHTTP_QUERY_FLAG_NUMBER,
        PCWSTR::null(),
        Some(&mut cl as *mut u32 as *mut c_void),
        &mut l2,
        std::ptr::null_mut(),
    )
    .is_ok()
    {
        cl as u64
    } else {
        0
    };
    Some((r, code as u16, total))
}
unsafe fn read_chunk(r: &Req, buf: &mut [u8]) -> Option<usize> {
    let mut n = 0u32;
    WinHttpReadData(r.req, buf.as_mut_ptr() as *mut c_void, buf.len() as u32, &mut n).ok()?;
    Some(n as usize)
}
fn http_get(url: &str, max: usize) -> Option<(u16, Vec<u8>)> {
    unsafe {
        let (r, code, _) = open_get(url)?;
        let mut out = Vec::new();
        let mut buf = [0u8; 8192];
        loop {
            let n = read_chunk(&r, &mut buf)?;
            if n == 0 || out.len() + n > max {
                break;
            }
            out.extend_from_slice(&buf[..n]);
        }
        Some((code, out))
    }
}

// ---------------------------------------------------------------- the check
fn base_url() -> String {
    std::env::var("KDM_UPDATE_URL").unwrap_or_else(|_| CHECK_URL.to_string())
}

/// Ok(None) = up to date, Err = could not reach the service.
pub fn check_once(lang: &str) -> Result<Option<Release>, ()> {
    let url = format!(
        "{}?app=kdm&v={}&target=windows&arch=x86_64&i={}&lang={}",
        base_url(),
        VERSION,
        install_id(),
        lang
    );
    let (code, body) = http_get(&url, 64 * 1024).ok_or(())?;
    match code {
        204 => Ok(None),
        200 => {
            let v: Value = serde_json::from_slice(&body).map_err(|_| ())?;
            let s = |k: &str| v[k].as_str().unwrap_or("").to_string();
            let r = Release {
                version: s("version"),
                notes_en: s("notes"),
                notes_ar: s("notes_ar"),
                url: s("url"),
                sha: s("signature"),
                mandatory: v["mandatory"].as_bool().unwrap_or(false),
            };
            let test_http = std::env::var_os("KDM_UPDATE_URL").is_some() && r.url.starts_with("http://");
            if (r.url.starts_with("https://") || test_http) && newer(&r.version, VERSION) {
                Ok(Some(r))
            } else {
                Ok(None)
            }
        }
        _ => Err(()),
    }
}

/// Background checker: first check ~25 s after start, then every 6 hours.
pub fn spawn_checker(proxy: EventLoopProxy<UserEv>, lang: impl Fn() -> String + Send + 'static) {
    std::thread::spawn(move || {
        std::thread::sleep(Duration::from_secs(if std::env::var_os("KDM_UPDATE_URL").is_some() { 3 } else { 25 }));
        loop {
            if let Ok(Some(rel)) = check_once(&lang()) {
                let _ = proxy.send_event(UserEv::Update(json!({ "t": "upd_found", "rel": rel.to_json(), "url": rel.url, "sha": rel.sha, "manual": false })));
            }
            std::thread::sleep(Duration::from_secs(6 * 3600));
        }
    });
}

/// "Check for updates" button: always answers.
pub fn spawn_manual(proxy: EventLoopProxy<UserEv>, lang: String) {
    std::thread::spawn(move || {
        let msg = match check_once(&lang) {
            Ok(Some(rel)) => json!({ "t": "upd_found", "rel": rel.to_json(), "url": rel.url, "sha": rel.sha, "manual": true }),
            Ok(None) => json!({ "t": "upd_none" }),
            Err(()) => json!({ "t": "upd_fail" }),
        };
        let _ = proxy.send_event(UserEv::Update(msg));
    });
}

// ---------------------------------------------------------------- download + swap + restart
fn hex(d: &[u8]) -> String {
    d.iter().map(|b| format!("{:02x}", b)).collect()
}

fn download(rel: &Release, dest: &Path, progress: &dyn Fn(usize)) -> Result<(), &'static str> {
    unsafe {
        let (r, code, total) = open_get(&rel.url).ok_or("ERR_CONNECT")?;
        if code != 200 {
            return Err("ERR_HTTP");
        }
        let mut f = std::fs::File::create(dest).map_err(|_| "ERR_DISK")?;
        let mut hasher = Sha256::new();
        let mut buf = vec![0u8; 64 * 1024];
        let mut got = 0u64;
        let mut last = 101usize;
        loop {
            let n = read_chunk(&r, &mut buf).ok_or("ERR_INTERRUPTED")?;
            if n == 0 {
                break;
            }
            use std::io::Write;
            f.write_all(&buf[..n]).map_err(|_| "ERR_DISK")?;
            hasher.update(&buf[..n]);
            got += n as u64;
            if total > 0 {
                let pct = (got * 100 / total) as usize;
                if pct != last {
                    last = pct;
                    progress(pct);
                }
            }
        }
        if got < 100_000 || (total > 0 && got != total) {
            return Err("ERR_INCOMPLETE");
        }
        let sum = hex(&hasher.finalize());
        if !rel.sha.trim().eq_ignore_ascii_case(&sum) {
            let _ = std::fs::remove_file(dest);
            return Err("ERR_HASH");
        }
        Ok(())
    }
}

/// Renames the running exe aside, puts the new one in its place and starts it. The old process exits afterwards.
fn swap_and_restart(new_file: &Path, rel: &Release) -> Result<(), &'static str> {
    let exe = std::env::current_exe().map_err(|_| "ERR_SWAP")?;
    let old = exe.with_extension("exe.old");
    let _ = std::fs::remove_file(&old);
    std::fs::rename(&exe, &old).map_err(|_| "ERR_SWAP")?;
    if std::fs::copy(new_file, &exe).is_err() {
        let _ = std::fs::rename(&old, &exe);
        return Err("ERR_SWAP");
    }
    save_whatsnew(rel);
    let _ = std::fs::remove_file(new_file);
    std::process::Command::new(&exe).arg("--updated").spawn().map_err(|_| "ERR_SWAP")?;
    Ok(())
}

/// "Update now": downloads in a thread and reports progress to the window.
pub fn spawn_install(proxy: EventLoopProxy<UserEv>, rel: Release) {
    std::thread::spawn(move || {
        let dir = sys::data_dir().join("update");
        let _ = std::fs::create_dir_all(&dir);
        let file = dir.join(format!("KDM-{}.exe", rel.version));
        let p2 = proxy.clone();
        let progress = move |pct: usize| {
            let _ = p2.send_event(UserEv::Update(json!({ "t": "upd_progress", "pct": pct })));
        };
        let res = download(&rel, &file, &progress).and_then(|_| swap_and_restart(&file, &rel));
        let msg = match res {
            Ok(()) => json!({ "t": "upd_done" }),
            Err(e) => json!({ "t": "upd_error", "code": e }),
        };
        let _ = proxy.send_event(UserEv::Update(msg));
    });
}

/// Startup housekeeping: remove the `.old` copy left by the last update.
pub fn cleanup() {
    if let Ok(exe) = std::env::current_exe() {
        let _ = std::fs::remove_file(exe.with_extension("exe.old"));
    }
}
