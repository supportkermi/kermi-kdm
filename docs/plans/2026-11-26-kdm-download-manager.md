# KDM (Kermi Download Manager) Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** A Windows download manager (IDM alternative) with segmented parallel HTTP downloads, BitTorrent, and a browser extension, shipped as a Kermi app.

**Architecture:** A Cargo workspace. `engine` is a UI-free library (HTTP segmented downloader, torrent wrapper, queue, persistence) driven by tokio. `app` is the Kermi-style desktop shell (tao + wry WebView2 + `ui.html`, tray, updater) that talks to `engine` through a command/event channel and to the browser through `nmhost`, a tiny native-messaging host connected over a named pipe. The extension is MV3 for Chrome/Edge (Firefox later).

**Tech Stack:** Rust (edition 2024), tokio, reqwest (rustls, stream), librqbit (Apache-2.0), serde/serde_json, tao 0.37 + wry 0.57 (same as BTSplit), tray-icon, windows crate, sevenz-rust + zip for auto-extract. Extension: plain JS MV3.

**Spec:** this conversation (owner request 2026-11-26) + the feature list agreed in chat; UI direction chosen by the owner from the mockup page before Task 8.

## Global Constraints

- Windows 10/11 x64 only. Toolchain: dot-source `K:\apps\env.ps1` in every PowerShell build call.
- No GPL/LGPL code linked into the shipped binaries (that rules out aria2 and libtorrent-rasterbar).
- Defaults: 16 connections per download, max 32, minimum segment 1 MiB, 3 downloads at once, per-host connection cap 16.
- Bilingual UI: Arabic (RTL) and English, switchable live; Kermi design tokens.
- Kermi standard (memory `kermi-app-standard-requirements`): install tracking, in-app update with What's New + "Remind me later". Reuse `btsplit/src/updater.rs`.
- Data dir: `%APPDATA%\Kermi\KDM\` (settings.json, downloads.json, torrents\). Env override `KDM_DATA` for tests.
- Never deploy backend changes or upload releases without asking the owner.

## Review Focus

1. A server that answers a `Range` request with `200` and the full body (fake range support) must fall back to one connection, not corrupt the file. → test in Task 3.
2. No `Content-Length` (chunked / streaming responses) → single-stream download with unknown size, progress shown as bytes only. → test in Task 3.
3. Signed URLs that expire or change per request (Drive, Mega, CDNs): a 403/410 mid-download must pause with state "link expired", keep all bytes, and accept a replacement URL if size + ETag match. → tests in Tasks 4 and 10.
4. Disk full or target on FAT32 with a file > 4 GiB: fail before downloading with a clear message, not at 99%. → test in Task 3.
5. Filenames from `Content-Disposition` with RFC 5987 UTF-8 (Arabic), illegal Windows characters, or reserved names (`CON`, `NUL`) → sanitised, collisions get ` (1)`. → test in Task 1.

---

## File Structure

```
kdm/
  Cargo.toml                 workspace
  engine/src/
    lib.rs                   pub API: Engine, Command, Event, DownloadId
    probe.rs                 HEAD/Range probe -> RemoteInfo
    filename.rs              Content-Disposition + URL -> safe file name
    plan.rs                  Segment map + work-stealing split (pure)
    http.rs                  segmented downloader (workers, positional writes)
    limiter.rs               shared token-bucket speed limiter
    retry.rs                 backoff policy
    state.rs                 resume sidecar (.kdm.json) load/save
    queue.rs                 queue, concurrency, schedule, post-actions
    torrent.rs               librqbit session wrapper
    extract.rs               zip/7z auto-extract
  engine/tests/
    common/server.rs         local test HTTP server (ranges, no-range, fake-range, chunked, 403-after-N)
    http_tests.rs  resume_tests.rs  queue_tests.rs  torrent_tests.rs
  app/src/
    main.rs                  window, tray, single instance, event loop
    bridge.rs                UI <-> engine JSON messages
    pipe.rs                  named pipe server \\.\pipe\kermi-kdm
    sys.rs                   game/fullscreen detection, shutdown, clipboard watch
    updater.rs               copied from btsplit, app id "kdm"
    ui.html                  the chosen UI
  nmhost/src/main.rs         native messaging host <-> pipe
  extension/                 manifest.json, background.js, content.js, popup.html
  installer/                 NSIS script + nmhost registry entries
```

---

### Task 1: Workspace, probe, file names

**Files:** Create `Cargo.toml`, `engine/src/{lib.rs,probe.rs,filename.rs}`, `engine/tests/common/server.rs`, `engine/tests/probe_tests.rs`.

**Interfaces:**
- Produces: `struct RemoteInfo { final_url: Url, size: Option<u64>, ranges: bool, etag: Option<String>, last_modified: Option<String>, file_name: String }`; `async fn probe(client: &reqwest::Client, url: &Url, headers: &HeaderMap) -> Result<RemoteInfo, EngineError>`; `fn safe_file_name(cd: Option<&str>, url: &Url) -> String`; `fn unique_path(dir: &Path, name: &str) -> PathBuf`.
- Test server: `TestServer::start(opts: ServeOpts) -> (TestServer, Url)` with `ServeOpts { body: Vec<u8>, ranges: RangeMode /*Real|None|Fake*/, chunked: bool, fail_after: Option<u64>, status_after: Option<u16> }`.

- [ ] Write tests: `probe_detects_ranges` (Real → `ranges=true`, size = body len), `probe_fake_ranges_is_false` (Fake answers 200 to `Range: bytes=0-0` → `ranges=false`), `probe_chunked_size_none`, `name_rfc5987_arabic` (`filename*=UTF-8''%D9%85%D9%84%D9%81.zip` → `ملف.zip`), `name_reserved` (`CON.txt` → `_CON.txt`), `name_illegal_chars` (`a:b?.zip` → `a_b_.zip`), `unique_path_appends_counter` (existing `a.zip` → `a (1).zip`).
- [ ] Run `cargo test -p engine` → FAIL (not defined).
- [ ] Implement. Probe = `GET` with `Range: bytes=0-0`; ranges only if status 206 and `Content-Range` total present; follow redirects, record `final_url`.
- [ ] Run → PASS. `git init`, commit `feat(engine): probe and safe file names`.

### Task 2: Segment planner (work stealing)

**Files:** Create `engine/src/plan.rs`, tests inline (`#[cfg(test)]`).

**Interfaces:**
- Produces: `struct Segment { start: u64, end: u64 /*exclusive*/, pos: u64 }`; `struct Plan { size: u64, segs: Vec<Segment>, min_seg: u64 }`; `Plan::new(size, conns, min_seg) -> Plan`; `Plan::steal(&mut self) -> Option<usize>` (splits the segment with the largest remaining work, returns the new segment's index); `Plan::done(&self) -> bool`; `Plan::remaining(&self) -> u64`.

- [ ] Tests: `new_splits_evenly` (100 MiB, 16 conns → 16 segs covering 0..size, no gaps/overlap), `small_file_fewer_segs` (3 MiB, 16 conns, min 1 MiB → 3 segs), `steal_splits_largest_midpoint` (remaining split at `pos + rem/2`, rounded to 64 KiB), `steal_refuses_below_2x_min` → `None`, `coverage_invariant_after_many_steals` (property: union of segs == 0..size).
- [ ] Run → FAIL. Implement. Run → PASS. Commit.

### Task 3: Segmented HTTP download

**Files:** Create `engine/src/{http.rs,limiter.rs,retry.rs}`, `engine/tests/http_tests.rs`.

**Interfaces:**
- Consumes: `probe`, `Plan`.
- Produces: `struct Job { id: DownloadId, url: Url, headers: HeaderMap, path: PathBuf, conns: u16, expect_hash: Option<(HashKind, String)> }`; `async fn run(job: Job, info: RemoteInfo, limiter: Arc<Limiter>, events: mpsc::Sender<Event>, cancel: CancellationToken) -> Result<Outcome, EngineError>`; `enum Event { Progress { id, done: u64, speed: u64, conns: u16 }, State { id, state: JobState }, ... }`; `Limiter::new(bytes_per_sec: Option<u64>)`, `Limiter::take(n).await`.

- [ ] Tests: `parallel_matches_body` (32 MiB random body, Real ranges → output bytes equal, ≥ 8 connections seen by server), `fake_range_falls_back_single`, `chunked_single_stream`, `no_space_fails_upfront` (mock free-space fn returns less than size → `EngineError::NoSpace` before any request), `fat32_over_4g_fails_upfront`, `retry_recovers_from_drop` (server kills one connection at 5 MiB once → file still correct), `hash_mismatch_reports`, `limiter_caps_speed` (1 MiB/s limit, 4 MiB file takes ≥ 3.5 s).
- [ ] Run → FAIL. Implement: preallocate with `File::set_len` (mark sparse via `FSCTL_SET_SPARSE`), each worker writes with `std::os::windows::fs::FileExt::seek_write` (no merge step), `Plan::steal` when a worker finishes, 256 KiB read buffer, backoff 1-2-4-8-16-30 s, 10 tries per segment.
- [ ] Run → PASS. Commit.

### Task 4: Resume and persistence

**Files:** Create `engine/src/state.rs`, `engine/tests/resume_tests.rs`. Modify `http.rs`.

**Interfaces:**
- Produces: `struct Sidecar { url, final_url, size, etag, last_modified, segs: Vec<Segment> }` saved to `<path>.kdm.json` every 1 s and on pause; `fn load(path) -> Option<Sidecar>`; `JobState::LinkExpired`; `fn can_replace_url(old: &Sidecar, new: &RemoteInfo) -> bool` (same size AND (same ETag or both missing ETag and same Last-Modified)).

- [ ] Tests: `resume_after_cancel_downloads_only_rest` (cancel at ~50 %, restart → server served < 60 % of bytes total for 2nd run, file correct), `resume_etag_changed_restarts`, `expired_link_pauses` (server returns 403 after 10 MiB → state `LinkExpired`, sidecar kept), `replace_url_continues` (new URL same body → finishes, file correct), `replace_url_rejects_different_size`.
- [ ] Run → FAIL. Implement. Run → PASS. Commit.

### Task 5: Queue manager

**Files:** Create `engine/src/queue.rs`, `engine/src/lib.rs` (public `Engine`), `engine/tests/queue_tests.rs`.

**Interfaces:**
- Produces: `Engine::start(data_dir: PathBuf, settings: Settings) -> (Engine, mpsc::Receiver<Event>)`; `enum Command { Add(AddRequest), Pause(DownloadId), Resume(DownloadId), Remove { id, delete_file: bool }, ReplaceUrl { id, url, headers }, SetSettings(Settings), Reorder(Vec<DownloadId>) }`; `Engine::send(Command)`; `struct Settings { conns: u16, max_active: u8, speed_limit: Option<u64>, per_host: u16, schedule: Option<Schedule>, after_all: AfterAll /*None|Sleep|Shutdown*/, auto_extract: bool, categories: Vec<Category> }`. Persists `downloads.json`.
- Duplicate check: `Add` with a URL or final path already present → `Event::Duplicate { existing: DownloadId }`, nothing started.

- [ ] Tests: `max_active_respected` (5 adds, max 3 → 3 running), `pause_frees_slot`, `restart_restores_queue` (drop engine, start again → same items, unfinished resume), `duplicate_detected`, `category_routes_by_extension` (`.mp4` → Videos folder).
- [ ] Run → FAIL. Implement. Run → PASS. Commit.

### Task 6: Torrents

**Files:** Create `engine/src/torrent.rs`, `engine/tests/torrent_tests.rs`. Modify `queue.rs` (torrents share the queue and limiter).

**Interfaces:**
- Produces: `AddRequest::Magnet(String)`, `AddRequest::TorrentFile(PathBuf)`; `Event::TorrentMeta { id, files: Vec<TFile { idx, path, size }> }`; `Command::SelectFiles { id, idx: Vec<usize> }`; `Command::Sequential { id, on: bool }`; settings `seed_ratio: f32 (default 1.0)`, `listen_port: u16 (default 0 = random)`, UPnP on.

- [ ] Tests: `local_swarm_downloads` (librqbit seeder session on 127.0.0.1 serving a 4 MiB file, our session downloads it, bytes equal), `select_files_skips_others`, `stops_seeding_at_ratio`.
- [ ] Run → FAIL. Implement with librqbit `Session` (DHT on, persistence under `torrents\`). Run → PASS. Commit.

### Task 7: UI direction (owner choice — no code)

- [ ] Owner picks one direction from the mockup page (and the name, if decided). Record the choice in `docs/DECISIONS.md`.

### Task 8: Desktop app shell

**Files:** Create `app/src/{main.rs,bridge.rs,sys.rs,ui.html}`, `app.rc`, `build.rs`.

**Interfaces:**
- Consumes: `Engine`, `Command`, `Event`.
- UI → app: `window.ipc.postMessage(JSON {cmd, ...})` with the same names as `Command`. App → UI: `window.kdm.onEvent(evt)` via `evaluate_script`, progress batched every 250 ms.
- Copy BTSplit's gotchas: create the WebView2 data folder first, opaque window (no acrylic), dark title bar.

- [ ] Build `ui.html` to the chosen direction: list with per-download segment bar (one stripe per connection), speed graph, add dialog (URL / magnet / .torrent drag-drop), torrent file picker, settings page, AR/EN toggle.
- [ ] Single instance (named mutex `Kermi.KDM`), tray icon with total speed tooltip, close-to-tray.
- [ ] `sys.rs`: `fn fullscreen_app_active() -> bool` (`SHQueryUserNotificationState` ∈ busy/D3D full screen/presentation) → apply "game mode" limit; clipboard watcher (`AddClipboardFormatListener`) offers links ending in a known extension or magnet; `shutdown_or_sleep(AfterAll)`.
- [ ] Verify with `tools/shot.mjs` (Edge headless) and CDP: add a test URL from the local server, see progress, pause/resume, switch to Arabic. Commit.

### Task 9: Native host + extension

**Files:** Create `nmhost/src/main.rs`, `app/src/pipe.rs`, `extension/{manifest.json,background.js,popup.html}`, `installer/nmhost.json`.

**Interfaces:**
- Pipe protocol: newline-delimited JSON on `\\.\pipe\kermi-kdm`. `{"t":"add","url","referrer","cookies","ua","filename"}`, `{"t":"ping"}` → `{"t":"pong","v":"x.y.z"}`. `nmhost` starts `KDM.exe --tray` if the pipe is absent, retries 5 × 300 ms.
- Host name `one.kermi.kdm`, registered under `HKCU\Software\Google\Chrome\NativeMessagingHosts` and `HKCU\Software\Microsoft\Edge\NativeMessagingHosts`.
- Extension: `chrome.downloads.onCreated` → if app pings OK and file ≥ settings threshold (default 1 MiB or unknown) → `chrome.downloads.cancel` + send `add` with `chrome.cookies.getAll({url})`; context menus "Download with KDM" (link) and "Download all links"; Alt-click bypass.

- [ ] Rust test `pipe_roundtrip` (spawn pipe server, send add → `Command::Add` received with cookies header). Run → FAIL → implement → PASS.
- [ ] Manual check in Edge with the unpacked extension: a download from a test page lands in KDM with cookies (local server endpoint that requires a cookie). Commit.

### Task 10: Media sniffing + expired-link refresh

**Files:** Modify `extension/background.js`, add `extension/content.js`; modify `app/src/pipe.rs`, `bridge.rs`.

**Interfaces:**
- `chrome.webRequest.onHeadersReceived` (observe only) collects responses with `video/*`, `audio/*`, or `.m3u8/.mpd/.mp4/.webm` per tab → popup + floating button lists them. HLS/DASH streams are listed but marked "not supported yet" (YAGNI for v1).
- Refresh: app sends `{"t":"refresh","id","referrer","filename","size"}` → extension opens `referrer` in a background tab, captures the next download whose name or size matches, cancels it, replies `{"t":"replace","id","url","cookies"}` → `Command::ReplaceUrl`. Timeout 60 s → UI asks the user to click the download link manually (capture stays armed 5 min).

- [ ] Manual check with the local server's `status_after=403` mode + a test page: download expires, refresh button, continues without losing bytes. Commit.

### Task 11: Auto-extract and post-actions

**Files:** Create `engine/src/extract.rs`, tests inline.

- [ ] Tests: `extract_zip_to_named_folder`, `extract_7z`, `extract_skips_on_password` (reports `NeedsPassword`, file kept). RAR: v1 shows "open with" (no unrar code in the binary).
- [ ] Implement with `zip` + `sevenz-rust`. Run → PASS. Commit.

### Task 12: Kermi standard + installer

**Files:** Copy `btsplit/src/updater.rs` → `app/src/updater.rs` (app id `kdm`, env `KDM_UPDATE_URL`); create `installer/kdm.nsi`; prepare (do not deploy) `kermi-backend/supabase/app_kdm.sql` + `update` function APPS entry.

- [ ] Fake-server update test like BTSplit (0.1.0 → 0.1.1 swaps, restarts, shows What's New; Remind me later writes snooze).
- [ ] Installer registers nmhost for Chrome + Edge, Start menu + desktop shortcut, uninstaller removes registry keys.
- [ ] Ask the owner before backend deploy, GitHub release, and Chrome/Edge store submission. Commit.

---

## Not in v1 (owner can pull in later)

Phone → PC "add link" over LAN, HLS/DASH stream download, Firefox extension, multi-mirror for one file, RAR extraction.
