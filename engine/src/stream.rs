//! Watch while downloading: a tiny HTTP server on 127.0.0.1 that hands a player the file as it fills.
//! A range the download has not reached yet waits, and the download is told to fetch there first.
//! Torrents stream through librqbit, which fetches the pieces the player needs first.
//!
//! URL: `http://127.0.0.1:<port>/<token>/<id>/<file>/<name>`. `file` is the torrent file index (0 for
//! plain downloads); `name` only gives the player a title and an extension. The random token keeps
//! other local programs and web pages out.

use crate::http::part_path;
use crate::queue::{Item, ItemKind};
use crate::torrent::Torrents;
use crate::{DownloadId, JobState};
use std::collections::HashMap;
use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::sync::{Arc, LazyLock, Mutex};
use std::time::{Duration, Instant};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncSeekExt, AsyncWriteExt, BufReader};
use tokio::net::{TcpListener, TcpStream};

/// What a running download knows about its bytes.
pub(crate) trait Source: Send + Sync {
    fn size(&self) -> Option<u64>;
    /// Bytes from `x` on that are already written without a gap.
    fn avail(&self, x: u64) -> u64;
    /// Player `rid` waits at `x`: fetch there first.
    fn focus(&self, rid: u64, x: u64);
    /// Player `rid` reads at `x` now: spare connections work right after it.
    fn reading(&self, _rid: u64, _x: u64) {}
    /// Player `rid` hung up.
    fn gone(&self, _rid: u64) {}
}

static NEXT_READER: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);

/// Tells the download a player connection ended, however `serve_http` returns.
struct ReaderGuard(DownloadId, u64);

impl Drop for ReaderGuard {
    fn drop(&mut self) {
        if let Some(s) = source(self.0) {
            s.gone(self.1);
        }
    }
}

static SOURCES: LazyLock<Mutex<HashMap<DownloadId, Arc<dyn Source>>>> = LazyLock::new(Default::default);

pub(crate) fn register(id: DownloadId, s: Arc<dyn Source>) {
    SOURCES.lock().unwrap().insert(id, s);
}

pub(crate) fn unregister(id: DownloadId) {
    SOURCES.lock().unwrap().remove(&id);
}

fn source(id: DownloadId) -> Option<Arc<dyn Source>> {
    SOURCES.lock().unwrap().get(&id).cloned()
}

const VIDEO: &[&str] = &["mp4", "m4v", "mkv", "webm", "mov", "avi", "wmv", "flv", "ts", "m2ts", "mpg", "mpeg", "3gp", "ogv"];
const AUDIO: &[&str] = &["mp3", "m4a", "aac", "flac", "wav", "ogg", "opus", "wma"];

fn ext(name: &str) -> String {
    Path::new(name).extension().and_then(|e| e.to_str()).unwrap_or("").to_ascii_lowercase()
}

/// Video or audio a player can open.
pub fn is_media(name: &str) -> bool {
    let e = ext(name);
    VIDEO.contains(&e.as_str()) || AUDIO.contains(&e.as_str())
}

/// Formats a browser plays on its own (the fallback when no player app is installed).
pub fn browser_plays(name: &str) -> bool {
    matches!(ext(name).as_str(), "mp4" | "m4v" | "webm" | "mp3" | "m4a" | "aac" | "wav" | "ogg" | "ogv" | "opus" | "flac")
}

fn mime(name: &str) -> &'static str {
    match ext(name).as_str() {
        "mp4" | "m4v" => "video/mp4",
        "mkv" => "video/x-matroska",
        "webm" => "video/webm",
        "mov" => "video/quicktime",
        "avi" => "video/x-msvideo",
        "ts" | "m2ts" => "video/mp2t",
        "ogv" => "video/ogg",
        "mp3" => "audio/mpeg",
        "m4a" | "aac" => "audio/mp4",
        "flac" => "audio/flac",
        "wav" => "audio/wav",
        "ogg" | "opus" => "audio/ogg",
        _ => "application/octet-stream",
    }
}

/// The torrent file to play when none is named: the biggest media file, else the biggest file.
pub fn pick_torrent_file(it: &Item) -> usize {
    let best = |media: bool| it.files.iter().filter(|f| !media || is_media(&f.path)).max_by_key(|f| f.size).map(|f| f.idx);
    best(true).or_else(|| best(false)).unwrap_or(0)
}

pub struct Server {
    pub port: u16,
    pub token: String,
}

impl Server {
    pub fn url(&self, it: &Item, file: Option<usize>) -> String {
        let (f, name) = if it.kind == ItemKind::Torrent {
            let f = file.unwrap_or_else(|| pick_torrent_file(it));
            let n = it.files.iter().find(|x| x.idx == f).map(|x| x.path.rsplit(['/', '\\']).next().unwrap_or("").to_string());
            (f, n.unwrap_or_else(|| it.name.clone()))
        } else {
            (0, it.name.clone())
        };
        let name: String = url::form_urlencoded::byte_serialize(name.as_bytes()).collect::<String>().replace('+', "%20");
        format!("http://127.0.0.1:{}/{}/{}/{}/{}", self.port, self.token, it.id, f, name)
    }
}

fn token() -> String {
    use std::hash::{BuildHasher, Hasher};
    (0..2)
        .map(|i| {
            let mut h = std::collections::hash_map::RandomState::new().build_hasher();
            h.write_u64(i);
            h.write_u128(std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_nanos()).unwrap_or(0));
            format!("{:016x}", h.finish())
        })
        .collect()
}

/// Bind 127.0.0.1 on a free port and serve until the program ends. Call inside the tokio runtime.
pub fn start(items: Arc<Mutex<Vec<Item>>>, torrents: Arc<Torrents>) -> std::io::Result<Server> {
    let std_l = std::net::TcpListener::bind("127.0.0.1:0")?;
    std_l.set_nonblocking(true)?;
    let l = TcpListener::from_std(std_l)?;
    let port = l.local_addr()?.port();
    let token = token();
    let tk = token.clone();
    tokio::spawn(async move {
        loop {
            let Ok((sock, _)) = l.accept().await else { continue };
            let (items, torrents, tk) = (items.clone(), torrents.clone(), tk.clone());
            tokio::spawn(async move {
                let _ = serve(sock, &tk, &items, &torrents).await;
            });
        }
    });
    Ok(Server { port, token })
}

struct Req {
    head: bool,
    id: DownloadId,
    file: usize,
    range: Option<(u64, Option<u64>)>,
}

async fn read_req(r: &mut BufReader<tokio::net::tcp::OwnedReadHalf>, tk: &str) -> Option<Req> {
    let mut line = String::new();
    tokio::time::timeout(Duration::from_secs(10), r.read_line(&mut line)).await.ok()?.ok()?;
    let mut parts = line.split_whitespace();
    let method = parts.next()?;
    let path = parts.next()?;
    let mut range = None;
    loop {
        let mut h = String::new();
        if tokio::time::timeout(Duration::from_secs(10), r.read_line(&mut h)).await.ok()?.ok()? == 0 {
            break;
        }
        let h = h.trim_end();
        if h.is_empty() {
            break;
        }
        if let Some((k, v)) = h.split_once(':') {
            if k.trim().eq_ignore_ascii_case("range") {
                range = parse_range(v.trim());
            }
        }
    }
    let seg: Vec<&str> = path.trim_start_matches('/').split('/').collect();
    if seg.len() < 3 || seg[0] != tk {
        return None;
    }
    Some(Req { head: method.eq_ignore_ascii_case("HEAD"), id: seg[1].parse().ok()?, file: seg[2].parse().ok()?, range })
}

/// `bytes=a-` or `bytes=a-b` (one range only; suffix ranges `-n` are read as "from size - n" later).
pub fn parse_range(v: &str) -> Option<(u64, Option<u64>)> {
    let r = v.strip_prefix("bytes=")?.split(',').next()?.trim();
    let (a, b) = r.split_once('-')?;
    if a.is_empty() {
        let n: u64 = b.parse().ok()?;
        return Some((u64::MAX - n, None)); // marker, resolved once the size is known
    }
    Some((a.parse().ok()?, if b.is_empty() { None } else { Some(b.parse().ok()?) }))
}

fn resolve(range: Option<(u64, Option<u64>)>, size: u64) -> Option<(u64, u64)> {
    let (a, b) = range?;
    let a = if a > u64::MAX / 2 { size.saturating_sub(u64::MAX - a) } else { a };
    let b = b.unwrap_or(size.saturating_sub(1)).min(size.saturating_sub(1));
    (a <= b && a < size).then_some((a, b))
}

async fn head(w: &mut tokio::net::tcp::OwnedWriteHalf, status: &str, lines: &[String]) -> std::io::Result<()> {
    let mut s = format!("HTTP/1.1 {status}\r\nConnection: close\r\nAccept-Ranges: bytes\r\nCache-Control: no-store\r\n");
    for l in lines {
        s.push_str(l);
        s.push_str("\r\n");
    }
    s.push_str("\r\n");
    w.write_all(s.as_bytes()).await
}

fn item(items: &Mutex<Vec<Item>>, id: DownloadId) -> Option<Item> {
    items.lock().unwrap().iter().find(|i| i.id == id).cloned()
}

async fn serve(sock: TcpStream, tk: &str, items: &Mutex<Vec<Item>>, torrents: &Torrents) -> std::io::Result<()> {
    let (r, mut w) = sock.into_split();
    let mut r = BufReader::new(r);
    let Some(req) = read_req(&mut r, tk).await else {
        return head(&mut w, "404 Not Found", &["Content-Length: 0".into()]).await;
    };
    let Some(it) = item(items, req.id) else {
        return head(&mut w, "404 Not Found", &["Content-Length: 0".into()]).await;
    };
    if it.kind == ItemKind::Torrent {
        return serve_torrent(&mut w, req, it, torrents).await;
    }
    serve_http(&mut w, req, items).await
}

/// Plain download: read the `.part` (or the finished file) only where bytes are already written.
async fn serve_http(w: &mut tokio::net::tcp::OwnedWriteHalf, req: Req, items: &Mutex<Vec<Item>>) -> std::io::Result<()> {
    // The app resumes a paused item before opening the player: give the job time to start.
    let started = Instant::now();
    let (it, src) = loop {
        let Some(it) = item(items, req.id) else { return Ok(()) };
        if it.state == JobState::Done {
            break (it, None);
        }
        if let Some(s) = source(req.id) {
            break (it, Some(s));
        }
        if started.elapsed() > Duration::from_secs(45) {
            return head(w, "503 Service Unavailable", &["Content-Length: 0".into()]).await;
        }
        tokio::time::sleep(Duration::from_millis(200)).await;
    };
    let size = src.as_ref().and_then(|s| s.size()).or(it.size);
    let name = it.name.clone();
    let mut lines = vec![format!("Content-Type: {}", mime(&name))];
    let (a, b, status) = match (size, resolve(req.range, size.unwrap_or(0))) {
        (Some(sz), Some((a, b))) => {
            lines.push(format!("Content-Range: bytes {a}-{b}/{sz}"));
            (a, Some(b), "206 Partial Content")
        }
        (Some(_), None) if req.range.is_some() => {
            return head(w, "416 Range Not Satisfiable", &[format!("Content-Range: bytes */{}", size.unwrap_or(0)), "Content-Length: 0".into()]).await;
        }
        (Some(sz), None) => (0, sz.checked_sub(1), "200 OK"),
        (None, _) => (0, None, "200 OK"),
    };
    if let Some(b) = b {
        lines.push(format!("Content-Length: {}", b + 1 - a));
    } else if size == Some(0) {
        lines.push("Content-Length: 0".into());
    }
    head(w, status, &lines).await?;
    if req.head || size == Some(0) {
        return Ok(());
    }
    let path: PathBuf = it.path.clone();
    let rid = NEXT_READER.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let _guard = ReaderGuard(req.id, rid);
    let mut pos = a;
    let mut buf = vec![0u8; 256 * 1024];
    let mut stuck_since: Option<Instant> = None;
    let mut last_focus = Instant::now() - Duration::from_secs(10);
    let mut file: Option<std::fs::File> = None;
    loop {
        if b.is_some_and(|b| pos > b) {
            return Ok(());
        }
        // what can be read now
        let (ready, finished) = match source(req.id) {
            Some(s) => (s.avail(pos), false),
            None => match item(items, req.id) {
                Some(i) if i.state == JobState::Done => (u64::MAX, true),
                Some(i) if matches!(i.state, JobState::Failed(_) | JobState::LinkExpired) => return Ok(()),
                Some(_) => (0, false),
                None => return Ok(()),
            },
        };
        if ready == 0 {
            let since = *stuck_since.get_or_insert_with(Instant::now);
            if since.elapsed() > Duration::from_millis(150) && last_focus.elapsed() > Duration::from_millis(1200) {
                if let Some(s) = source(req.id) {
                    s.focus(rid, pos);
                }
                last_focus = Instant::now();
            }
            if since.elapsed() > Duration::from_secs(600) {
                return Ok(()); // paused or offline for 10 minutes: let the player give up
            }
            tokio::time::sleep(Duration::from_millis(120)).await;
            continue;
        }
        stuck_since = None;
        if file.is_none() {
            let p = if finished || !part_path(&path).exists() { path.clone() } else { part_path(&path) };
            file = std::fs::File::open(&p).ok();
            if file.is_none() {
                tokio::time::sleep(Duration::from_millis(200)).await;
                continue;
            }
        }
        let f = file.as_mut().unwrap();
        let want = (buf.len() as u64).min(ready).min(b.map(|b| b + 1 - pos).unwrap_or(u64::MAX)) as usize;
        f.seek(SeekFrom::Start(pos))?;
        let n = f.read(&mut buf[..want])?;
        if n == 0 {
            if b.is_none() && finished {
                return Ok(()); // unknown size, end of file
            }
            tokio::time::sleep(Duration::from_millis(120)).await;
            continue;
        }
        w.write_all(&buf[..n]).await?;
        pos += n as u64;
        if let Some(s) = source(req.id) {
            s.reading(rid, pos);
        }
    }
}

/// Torrent: librqbit's stream reads pieces as they arrive and asks peers for the ones it needs first.
async fn serve_torrent(w: &mut tokio::net::tcp::OwnedWriteHalf, req: Req, it: Item, torrents: &Torrents) -> std::io::Result<()> {
    let started = Instant::now();
    let h = loop {
        if let Some(h) = torrents.handle_of(req.id) {
            if h.with_metadata(|_| ()).is_ok() {
                break h;
            }
        }
        if started.elapsed() > Duration::from_secs(90) {
            return head(w, "503 Service Unavailable", &["Content-Length: 0".into()]).await;
        }
        tokio::time::sleep(Duration::from_millis(300)).await;
    };
    let Ok(mut st) = h.clone().stream(req.file).await else {
        return head(w, "404 Not Found", &["Content-Length: 0".into()]).await;
    };
    let size = it.files.iter().find(|f| f.idx == req.file).map(|f| f.size).or_else(|| {
        h.with_metadata(|m| m.file_infos.get(req.file).map(|f| f.len)).ok().flatten()
    });
    let Some(size) = size else {
        return head(w, "404 Not Found", &["Content-Length: 0".into()]).await;
    };
    let name = it.files.iter().find(|f| f.idx == req.file).map(|f| f.path.clone()).unwrap_or(it.name.clone());
    let mut lines = vec![format!("Content-Type: {}", mime(&name))];
    let (a, b, status) = match resolve(req.range, size) {
        Some((a, b)) => {
            lines.push(format!("Content-Range: bytes {a}-{b}/{size}"));
            (a, b, "206 Partial Content")
        }
        None if req.range.is_some() => {
            return head(w, "416 Range Not Satisfiable", &[format!("Content-Range: bytes */{size}"), "Content-Length: 0".into()]).await;
        }
        None => (0, size.saturating_sub(1), "200 OK"),
    };
    lines.push(format!("Content-Length: {}", if size == 0 { 0 } else { b + 1 - a }));
    head(w, status, &lines).await?;
    if req.head || size == 0 {
        return Ok(());
    }
    st.seek(SeekFrom::Start(a)).await?;
    let mut left = b + 1 - a;
    let mut buf = vec![0u8; 256 * 1024];
    while left > 0 {
        let want = (buf.len() as u64).min(left) as usize;
        let n = st.read(&mut buf[..want]).await?;
        if n == 0 {
            break;
        }
        w.write_all(&buf[..n]).await?;
        left -= n as u64;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ranges() {
        assert_eq!(parse_range("bytes=0-"), Some((0, None)));
        assert_eq!(parse_range("bytes=10-19"), Some((10, Some(19))));
        assert_eq!(resolve(parse_range("bytes=10-19"), 100), Some((10, 19)));
        assert_eq!(resolve(parse_range("bytes=90-"), 100), Some((90, 99)));
        assert_eq!(resolve(parse_range("bytes=-10"), 100), Some((90, 99)));
        assert_eq!(resolve(parse_range("bytes=95-500"), 100), Some((95, 99)));
        assert_eq!(resolve(parse_range("bytes=100-"), 100), None);
        assert_eq!(parse_range("items=1-2"), None);
    }

    #[test]
    fn media_kinds() {
        assert!(is_media("Movie.MKV"));
        assert!(is_media("a.mp3"));
        assert!(!is_media("setup.exe"));
        assert!(browser_plays("x.mp4"));
        assert!(!browser_plays("x.mkv"));
    }
}
