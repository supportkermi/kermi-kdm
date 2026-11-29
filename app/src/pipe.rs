//! Named pipe the native-messaging host connects to: newline-delimited JSON both ways.
//! Browser -> app: ping, add, links. App -> browser: broadcast lines (link refresh requests).

use engine::queue::{AddRequest, Command, EngineHandle, UrlAdd};
use engine::torrent::{TorrentAdd, TorrentSource};
use serde::Deserialize;
use serde_json::{json, Value};
use std::collections::HashSet;
use std::sync::{Arc, Mutex};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::windows::named_pipe::ServerOptions;
use tokio::sync::mpsc;

pub fn pipe_name(instance: &str) -> String {
    format!(r"\\.\pipe\kermi-kdm{instance}")
}

#[derive(Debug, Clone, Deserialize)]
#[serde(tag = "t", rename_all = "camelCase")]
pub enum BrowserMsg {
    Ping,
    Add {
        url: String,
        #[serde(default)]
        referrer: Option<String>,
        #[serde(default)]
        cookies: Option<String>,
        #[serde(default)]
        ua: Option<String>,
        #[serde(default)]
        filename: Option<String>,
        #[serde(default)]
        browser: Option<String>,
    },
    Links {
        urls: Vec<String>,
        #[serde(default)]
        referrer: Option<String>,
        #[serde(default)]
        ua: Option<String>,
        #[serde(default)]
        browser: Option<String>,
    },
    /// Answer to a refresh request: the browser caught a fresh link for download `id`.
    Replace {
        id: u64,
        url: String,
        #[serde(default)]
        cookies: Option<String>,
        #[serde(default)]
        referrer: Option<String>,
        #[serde(default)]
        ua: Option<String>,
    },
    /// The browser gave up on a refresh request.
    RefreshFailed { id: u64 },
}

pub fn headers(cookies: &Option<String>, referrer: &Option<String>, ua: &Option<String>) -> Vec<(String, String)> {
    let mut h = Vec::new();
    let mut put = |k: &str, v: &Option<String>| {
        if let Some(v) = v.as_ref().map(|s| s.trim()).filter(|s| !s.is_empty() && !s.contains(['\r', '\n'])) {
            h.push((k.to_string(), v.to_string()));
        }
    };
    put("Cookie", cookies);
    put("Referer", referrer);
    put("User-Agent", ua);
    h
}

fn url_add(url: &str, headers: Vec<(String, String)>, name: Option<String>, source: &Option<String>) -> Option<Command> {
    let u = url::Url::parse(url.trim()).ok().filter(|u| matches!(u.scheme(), "http" | "https"))?;
    Some(Command::Add(AddRequest::Url(UrlAdd {
        url: Some(u),
        headers,
        file_name: name.map(|n| n.trim().to_string()).filter(|n| !n.is_empty()),
        source: source.clone().unwrap_or_else(|| "Browser".into()),
        ..Default::default()
    })))
}

pub fn to_commands(m: &BrowserMsg) -> Vec<Command> {
    match m {
        BrowserMsg::Add { url, referrer, cookies, ua, filename, browser } => {
            if url.starts_with("magnet:?") {
                return vec![Command::Add(AddRequest::Torrent(TorrentAdd { source: TorrentSource::Magnet(url.clone()), ..Default::default() }))];
            }
            url_add(url, headers(cookies, referrer, ua), filename.clone(), browser).into_iter().collect()
        }
        BrowserMsg::Links { urls, referrer, ua, browser } => {
            let mut seen = HashSet::new();
            urls.iter()
                .filter(|u| seen.insert(u.as_str()))
                .filter_map(|u| {
                    if u.starts_with("magnet:?") {
                        return Some(Command::Add(AddRequest::Torrent(TorrentAdd { source: TorrentSource::Magnet(u.clone()), ..Default::default() })));
                    }
                    url_add(u, headers(&None, referrer, ua), None, browser)
                })
                .collect()
        }
        BrowserMsg::Replace { id, url, cookies, referrer, ua } => match url::Url::parse(url) {
            Ok(u) => vec![Command::ReplaceUrl { id: *id, url: u, headers: headers(cookies, referrer, ua) }],
            Err(_) => vec![],
        },
        BrowserMsg::Ping | BrowserMsg::RefreshFailed { .. } => vec![],
    }
}

/// Everyone connected right now, for app -> browser messages.
#[derive(Default)]
pub struct Hub {
    clients: Mutex<Vec<mpsc::UnboundedSender<String>>>,
    /// Refresh requests the browser gave up on (the UI tells the user to click the link by hand).
    pub failed: Mutex<Vec<u64>>,
}

impl Hub {
    pub fn broadcast(&self, v: &Value) -> usize {
        let line = format!("{v}\n");
        let mut c = self.clients.lock().unwrap();
        c.retain(|tx| tx.send(line.clone()).is_ok());
        c.len()
    }

    pub fn connected(&self) -> usize {
        let mut c = self.clients.lock().unwrap();
        c.retain(|tx| !tx.is_closed());
        c.len()
    }
}

/// Accept clients forever. `pong` supplies extra fields for the ping answer (capture threshold, version).
pub async fn serve(name: String, engine: EngineHandle, hub: Arc<Hub>, pong: Arc<dyn Fn() -> Value + Send + Sync>) {
    let mut first = true;
    loop {
        let server = match ServerOptions::new().first_pipe_instance(first).create(&name) {
            Ok(s) => s,
            Err(_) => {
                tokio::time::sleep(std::time::Duration::from_secs(1)).await;
                continue;
            }
        };
        first = false;
        if server.connect().await.is_err() {
            continue;
        }
        let (engine, hub, pong) = (engine.clone(), hub.clone(), pong.clone());
        tokio::spawn(async move {
            let (r, mut w) = tokio::io::split(server);
            let (tx, mut rx) = mpsc::unbounded_channel::<String>();
            hub.clients.lock().unwrap().push(tx.clone());
            let writer = tokio::spawn(async move {
                while let Some(l) = rx.recv().await {
                    if w.write_all(l.as_bytes()).await.is_err() {
                        break;
                    }
                }
            });
            let mut lines = BufReader::new(r).lines();
            while let Ok(Some(line)) = lines.next_line().await {
                let Ok(msg) = serde_json::from_str::<BrowserMsg>(&line) else { continue };
                match &msg {
                    BrowserMsg::Ping => {
                        let mut v = json!({ "t": "pong", "v": env!("CARGO_PKG_VERSION") });
                        if let (Some(o), Value::Object(extra)) = (v.as_object_mut(), pong()) {
                            o.extend(extra);
                        }
                        let _ = tx.send(format!("{v}\n"));
                    }
                    BrowserMsg::RefreshFailed { id } => hub.failed.lock().unwrap().push(*id),
                    _ => to_commands(&msg).into_iter().for_each(|c| engine.send(c)),
                }
            }
            drop(tx);
            writer.abort();
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use engine::queue::{Engine, Settings};
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
    use tokio::net::windows::named_pipe::ClientOptions;

    #[test]
    fn browser_add_carries_cookies_referrer_and_name() {
        let m: BrowserMsg = serde_json::from_str(
            r#"{"t":"add","url":"https://cdn.example/f.zip","referrer":"https://site.example/page","cookies":"a=1; b=2","ua":"Edg/140","filename":"report.zip","browser":"Edge"}"#,
        )
        .unwrap();
        let cmds = to_commands(&m);
        assert_eq!(cmds.len(), 1);
        let engine::queue::Command::Add(engine::queue::AddRequest::Url(u)) = &cmds[0] else { panic!() };
        assert_eq!(u.url.as_ref().unwrap().as_str(), "https://cdn.example/f.zip");
        assert!(u.headers.contains(&("Cookie".into(), "a=1; b=2".into())));
        assert!(u.headers.contains(&("Referer".into(), "https://site.example/page".into())));
        assert!(u.headers.contains(&("User-Agent".into(), "Edg/140".into())));
        assert_eq!(u.file_name.as_deref(), Some("report.zip"));
        assert_eq!(u.source, "Edge");
    }

    #[test]
    fn links_message_adds_each_http_link_once() {
        let m: BrowserMsg = serde_json::from_str(r#"{"t":"links","urls":["https://a.example/1.zip","javascript:void(0)","https://a.example/1.zip","magnet:?xt=urn:btih:abc"]}"#).unwrap();
        assert_eq!(to_commands(&m).len(), 2);
    }

    #[test]
    fn pipe_name_is_a_real_pipe_path() {
        assert_eq!(pipe_name(""), "\\\\.\\pipe\\kermi-kdm");
        assert_eq!(pipe_name("test"), "\\\\.\\pipe\\kermi-kdmtest");
    }

    #[test]
    fn bad_names_are_dropped() {
        let m: BrowserMsg = serde_json::from_str(r#"{"t":"add","url":"https://x.example/a","filename":"  "}"#).unwrap();
        let engine::queue::Command::Add(engine::queue::AddRequest::Url(u)) = &to_commands(&m)[0] else { panic!() };
        assert_eq!(u.file_name, None);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn pipe_roundtrip() {
        let dir = std::env::temp_dir().join(format!("kdm-pipe-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let (engine, _rx) = Engine::start(dir.join("data"), Settings { download_dir: dir.join("dl"), ..Settings::default() });
        let name = format!(r"\\.\pipe\kermi-kdm-test-{}", std::process::id());
        let hub = Arc::new(Hub::default());
        tokio::spawn(serve(name.clone(), engine.handle(), hub.clone(), Arc::new(|| serde_json::json!({"captureMin": 5}))));
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        let client = ClientOptions::new().open(&name).unwrap();
        let (r, mut w) = tokio::io::split(client);
        let mut lines = BufReader::new(r).lines();
        w.write_all(b"{\"t\":\"ping\"}\n").await.unwrap();
        let pong: serde_json::Value = serde_json::from_str(&lines.next_line().await.unwrap().unwrap()).unwrap();
        assert_eq!(pong["t"], "pong");
        assert_eq!(pong["captureMin"], 5);
        w.write_all(b"{\"t\":\"add\",\"url\":\"http://127.0.0.1:9/x.bin\",\"cookies\":\"s=1\"}\n").await.unwrap();
        for _ in 0..100 {
            if !engine.items().is_empty() {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
        let it = engine.items();
        assert_eq!(it.len(), 1);
        assert!(it[0].headers.contains(&("Cookie".into(), "s=1".into())));
        // app -> browser
        hub.broadcast(&serde_json::json!({"t": "refresh", "id": 4}));
        let push: serde_json::Value = serde_json::from_str(&lines.next_line().await.unwrap().unwrap()).unwrap();
        assert_eq!(push["t"], "refresh");
        engine.shutdown().await;
    }
}
