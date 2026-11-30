//! UI <-> engine: parse messages from the page, build the snapshot the page renders.

use engine::queue::{AddRequest, Command, Item, ItemKind, Settings, UrlAdd};
use engine::torrent::{TorrentAdd, TorrentSource};
use engine::JobState;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::{HashMap, HashSet};

/// Preferences that live in the app, not the engine.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct UiPrefs {
    pub skin: String,
    pub lang: String,
    pub clipboard: bool,
    pub game_mode: bool,
    pub game_limit: Option<u64>,
    pub close_to_tray: bool,
    pub start_with_windows: bool,
    /// Downloads smaller than this stay in the browser (bytes).
    pub capture_min: u64,
    /// False until the customer picked a look in the first-run picker.
    pub theme_chosen: bool,
    /// Last YouTube pick, "mp4:720" or "mp3:128".
    pub yt: String,
}

impl Default for UiPrefs {
    fn default() -> Self {
        UiPrefs {
            skin: "midnight".into(),
            lang: "ar".into(),
            clipboard: true,
            game_mode: true,
            game_limit: Some(1 << 20),
            close_to_tray: true,
            start_with_windows: false,
            capture_min: 1 << 20,
            theme_chosen: false,
            yt: "mp4:720".into(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(tag = "t", rename_all = "camelCase")]
pub enum UiMsg {
    Init,
    Add {
        text: String,
        #[serde(default)]
        paused: bool,
        #[serde(default)]
        scheduled: bool,
        #[serde(default)]
        sha256: Option<String>,
        /// YouTube links only: "mp4" or "mp3" and the height / kbps.
        #[serde(default)]
        format: Option<String>,
        #[serde(default)]
        quality: Option<u32>,
    },
    AddTorrentFile { path: String },
    AddFromClipboard,
    PickTorrent,
    PickDir,
    Pause { id: u64 },
    Resume { id: u64 },
    Remove {
        id: u64,
        #[serde(default)]
        delete: bool,
    },
    PauseAll,
    ResumeAll,
    ReplaceUrl { id: u64, url: String },
    RefreshLink { id: u64 },
    Select { id: u64, files: Vec<usize> },
    Open { id: u64 },
    /// Play while downloading; `file` = torrent file index.
    Watch {
        id: u64,
        #[serde(default)]
        file: Option<usize>,
    },
    Folder { id: u64 },
    OpenDownloads,
    SaveSettings { engine: Settings, ui: UiPrefs },
    CancelAfterAll,
    CheckUpdate,
    UpdateNow,
    UpdateLater,
    InstallExtension,
    ShowMain,
    HideWidget,
    Quit,
}

pub fn parse(s: &str) -> Option<UiMsg> {
    serde_json::from_str(s).ok()
}

#[derive(Debug, Clone, Default)]
pub struct AddOpts {
    pub paused: bool,
    pub scheduled: bool,
    pub sha256: Option<String>,
    pub source: String,
    pub headers: Vec<(String, String)>,
    pub yt: crate::youtube::Choice,
}

/// Every http(s) or magnet line of a paste becomes one add; other lines and repeats are skipped.
pub fn add_commands(text: &str, o: &AddOpts) -> Vec<Command> {
    let mut seen = HashSet::new();
    let mut out = Vec::new();
    for line in text.lines().map(str::trim).filter(|l| !l.is_empty()) {
        if !seen.insert(line.to_string()) {
            continue;
        }
        if line.starts_with("magnet:?") {
            out.push(Command::Add(AddRequest::Torrent(TorrentAdd {
                source: TorrentSource::Magnet(line.to_string()),
                paused: o.paused,
                ..Default::default()
            })));
            continue;
        }
        if crate::youtube::video_id(line).is_some() {
            continue; // resolved by the app first, see `youtube_lines`
        }
        let Ok(url) = url::Url::parse(line) else { continue };
        if !matches!(url.scheme(), "http" | "https") || line.contains(char::is_whitespace) {
            continue;
        }
        out.push(Command::Add(AddRequest::Url(UrlAdd {
            url: Some(url),
            headers: o.headers.clone(),
            paused: o.paused,
            scheduled: o.scheduled,
            sha256: o.sha256.clone().filter(|s| !s.trim().is_empty()),
            source: o.source.clone(),
            ..Default::default()
        })));
    }
    out
}

/// The video ids of the YouTube lines of a paste, once each.
pub fn youtube_lines(text: &str) -> Vec<String> {
    let mut seen = HashSet::new();
    text.lines().filter_map(crate::youtube::video_id).filter(|id| seen.insert(id.clone())).collect()
}

/// Live numbers the engine reports but does not store on the item.
#[derive(Debug, Clone, Default)]
pub struct Live {
    pub speed: u64,
    pub conns: u16,
    pub segs: Vec<(u64, u64, u64)>,
}

/// Fill fraction per cell; more segments than cells are merged in order.
pub fn squeeze(segs: &[(u64, u64, u64)], cells: usize) -> Vec<f32> {
    let mut s = segs.to_vec();
    s.sort_by_key(|x| x.0);
    let frac = |done: u64, len: u64| if len == 0 { 1.0 } else { done as f32 / len as f32 };
    if s.len() <= cells {
        return s.iter().map(|&(a, b, p)| frac(p - a, b - a)).collect();
    }
    (0..cells)
        .map(|c| {
            let (lo, hi) = (c * s.len() / cells, (c + 1) * s.len() / cells);
            let (done, len) = s[lo..hi].iter().fold((0, 0), |(d, l), &(a, b, p)| (d + p - a, l + b - a));
            frac(done, len)
        })
        .collect()
}

/// Bytes and files finished on the local calendar day of `now`.
pub fn today_totals(fin: &[(Option<u64>, u64)], now: u64, utc_offset: i64) -> (u64, u64) {
    let day = |t: u64| (t as i64 + utc_offset).div_euclid(86_400);
    let today = day(now);
    fin.iter().filter(|(f, _)| f.is_some_and(|t| day(t) == today)).fold((0, 0), |(b, n), (_, s)| (b + s, n + 1))
}

fn state_name(s: &JobState) -> (&'static str, Option<String>) {
    match s {
        JobState::Queued => ("queued", None),
        JobState::Scheduled => ("scheduled", None),
        JobState::Probing => ("probing", None),
        JobState::Running => ("running", None),
        JobState::WaitingNetwork => ("offline", None),
        JobState::Paused => ("paused", None),
        JobState::LinkExpired => ("expired", None),
        JobState::Verifying => ("verifying", None),
        JobState::Extracting => ("extracting", None),
        JobState::Done => ("done", None),
        JobState::Failed(e) => ("failed", Some(e.clone())),
    }
}

pub fn item_view(it: &Item, live: Option<&Live>) -> Value {
    let (st, err) = state_name(&it.state);
    let active = matches!(it.state, JobState::Running | JobState::Probing | JobState::Verifying);
    let (speed, conns, cells) = match (live, active) {
        (Some(l), true) => (l.speed, l.conns, squeeze(&l.segs, 32)),
        (Some(l), false) => (0, 0, squeeze(&l.segs, 32)),
        _ => (0, 0, Vec::new()),
    };
    json!({
        "id": it.id, "name": it.name, "st": st, "err": err, "done": it.done, "size": it.size,
        "speed": speed, "conns": conns, "cells": cells, "cat": it.category,
        "torrent": it.kind == ItemKind::Torrent, "host": it.host, "path": it.path, "url": it.url.as_str(),
        "added": it.added, "finished": it.finished, "source": it.source, "seeding": it.seeding,
        "files": it.files, "only": it.torrent.as_ref().and_then(|t| t.only_files.clone()),
        "sha": it.sha256.is_some(),
        "media": if it.kind == ItemKind::Torrent { it.files.iter().any(|f| engine::stream::is_media(&f.path)) } else { engine::stream::is_media(&it.name) },
    })
}

pub fn snapshot(items: &[Item], live: &HashMap<u64, Live>, totals: Value) -> Value {
    json!({ "items": items.iter().map(|i| item_view(i, live.get(&i.id))).collect::<Vec<_>>(), "totals": totals })
}
#[cfg(test)]
mod tests {
    use super::*;
    use engine::queue::{AddRequest, Command};
    use engine::torrent::TorrentSource;

    #[test]
    fn parses_pause() {
        assert_eq!(parse(r#"{"t":"pause","id":7}"#), Some(UiMsg::Pause { id: 7 }));
        assert_eq!(parse(r#"{"t":"remove","id":3,"delete":true}"#), Some(UiMsg::Remove { id: 3, delete: true }));
        assert_eq!(parse(r#"{"t":"remove","id":3}"#), Some(UiMsg::Remove { id: 3, delete: false }));
        assert_eq!(parse("not json"), None);
        assert_eq!(parse(r#"{"t":"watch","id":4,"file":2}"#), Some(UiMsg::Watch { id: 4, file: Some(2) }));
        assert_eq!(parse(r#"{"t":"watch","id":4,"file":null}"#), Some(UiMsg::Watch { id: 4, file: None }));
    }

    #[test]
    fn paste_of_many_lines_becomes_many_adds() {
        let text = "  https://a.example/one.zip \n\njunk line\nmagnet:?xt=urn:btih:abcdef&dn=Movie\nhttps://a.example/one.zip\nhttp://b.example/two.iso";
        let cmds = add_commands(text, &AddOpts::default());
        assert_eq!(cmds.len(), 3, "{cmds:?}");
        assert!(matches!(&cmds[0], Command::Add(AddRequest::Url(u)) if u.url.as_ref().unwrap().as_str() == "https://a.example/one.zip"));
        assert!(matches!(&cmds[1], Command::Add(AddRequest::Torrent(t)) if matches!(&t.source, TorrentSource::Magnet(m) if m.starts_with("magnet:?xt"))));
        assert!(matches!(&cmds[2], Command::Add(AddRequest::Url(u)) if u.url.as_ref().unwrap().host_str() == Some("b.example")));
    }

    #[test]
    fn add_options_carry_through() {
        let o = AddOpts { paused: false, scheduled: true, sha256: Some("ab".into()), source: "manual".into(), headers: vec![("Cookie".into(), "a=1".into())], yt: Default::default() };
        let cmds = add_commands("https://x.example/f.bin", &o);
        let Command::Add(AddRequest::Url(u)) = &cmds[0] else { panic!() };
        assert!(u.scheduled);
        assert_eq!(u.sha256.as_deref(), Some("ab"));
        assert_eq!(u.headers, vec![("Cookie".to_string(), "a=1".to_string())]);
    }

    #[test]
    fn segments_are_squeezed_to_32_cells() {
        let segs: Vec<(u64, u64, u64)> = (0..64).map(|i| (i * 100, i * 100 + 100, i * 100 + if i % 2 == 0 { 100 } else { 50 })).collect();
        let cells = squeeze(&segs, 32);
        assert_eq!(cells.len(), 32);
        assert!(cells.iter().all(|&c| (c - 0.75).abs() < 1e-6), "{cells:?}");
        assert_eq!(squeeze(&[(0, 10, 5)], 32), vec![0.5]);
        assert!(squeeze(&[], 32).is_empty());
    }

    #[test]
    fn today_counts_only_today() {
        let day = 86_400;
        let now = 20_000 * day + 3_600 * 15; // 15:00 UTC
        let fin = [(Some(now - 60), 100u64), (Some(now - day), 999), (None, 5)];
        assert_eq!(today_totals(&fin, now, 0), (100, 1));
        // local offset +3 h: 15:00 UTC is 18:00 local; something at 22:00 UTC yesterday = 01:00 local today
        let fin2 = [(Some(now - 17 * 3_600), 50u64)];
        assert_eq!(today_totals(&fin2, now, 3 * 3_600), (50, 1));
    }
}
