<p align="center"><a href="https://kermi.one/kdm"><img src="app/assets/kdm.png" width="120" alt="KDM"></a></p>

<h1 align="center">KDM · Kermi Download Manager</h1>

<p align="center"><b>Fast, free download manager for Windows, by <a href="https://kermi.one">Kermi</a>.</b><br>
<a href="https://kermi.one/kdm"><b>Download KDM</b></a> · <a href="https://kermi.one/ar/kdm">بالعربي</a> · <a href="https://kermi.one">kermi.one</a></p>

---

## What it does

- **Up to 32 connections per file.** Every download is split and fetched in parallel; each part is written straight into place, so there is no slow joining step at the end.
- **YouTube to MP4 or MP3.** Paste a YouTube video, Shorts or youtu.be link and pick MP4 (1080p to 144p) or MP3 (320 to 128 kbps).
- **Resumes after a cut or a restart.** Expired links can be refreshed without starting over.
- **Torrents and magnet links**, with file selection and a share-ratio limit.
- **Edge and Chrome extension** that hands browser downloads to KDM with their cookies.
- **Night schedule, game mode** (caps speed while a full-screen game runs) and a speed limit.
- **Arabic and English**, three looks (Midnight, Graphite, Daylight), tray widget, self-updating.

## الميزات

- **لحد 32 اتصال للملف الواحد**، وكل جزء بيتكتب في مكانه على طول، فمفيش مرحلة تجميع في الآخر.
- **من يوتيوب لـ MP4 أو MP3**: الصق اللينك واختار الجودة.
- **بيكمّل بعد ما النت يفصل** أو بعد إعادة التشغيل، واللينك المنتهي بيتجدد.
- **تورنت ولينكات magnet**، و**إكستنشن لـ Edge و Chrome**، و**جدول الليل ووضع الألعاب**.
- عربي وإنجليزي، 3 أشكال، وتحديثات تلقائية. **مجاني.**

Download only content you own or have permission to save.

## Built with

Rust (tokio, reqwest, rustls), [librqbit](https://github.com/ikatson/rqbit) for BitTorrent, tao + wry (WebView2) for the window, a Manifest V3 browser extension with a native-messaging host.

## Source layout
| Path | What |
|---|---|
| `engine/` | UI-free library: `probe`, `plan` (work stealing), `http` (segmented download), `state` (resume sidecar), `queue` (Engine actor), `torrent` (librqbit). Tests in `engine/tests` use a local test server (`tests/common/server.rs`). |
| `app/` | Desktop shell `KDM.exe`: tao + wry (WebView2), `ui.html` (main window), `widget.html` (tray widget), `bridge.rs` (UI messages), `pipe.rs` (named pipe for the extension), `updater.rs` (Kermi update service, app id `kdm`), `bundle.rs` (embeds the host + extension). |
| `nmhost/` | `kdm-nmhost.exe`: native-messaging host, browser frames <-> named pipe `\\.\pipe\kermi-kdm`. |
| `extension/` | MV3 extension (Edge/Chrome). Pinned id `bflafpganemgdndpiljjookdopecamab` via the manifest `key` (private key is NOT in this repo). |
| `docs/` | Plan, UI prototype, decisions. |

## Build (Windows)
```
cargo test -p engine -p kdm -p nmhost
cargo build --release -p nmhost      # first: KDM.exe embeds it
cargo build --release -p kdm         # target/release/KDM.exe (single file)
```
Dev env vars: `KDM_DATA` (data folder), `KDM_INSTANCE` (second copy), `KDM_DEBUG_PORT` (WebView2 CDP), `KDM_UPDATE_URL` (fake update server). `cargo run --release -p engine --example serve -- out.json` starts local test servers.

## Build (Windows)
```
cargo test -p engine -p kdm -p nmhost
cargo build --release -p nmhost      # first: KDM.exe embeds it
cargo build --release -p kdm         # target/release/KDM.exe (single file)
```
Dev env vars: `KDM_DATA` (data folder), `KDM_INSTANCE` (second copy), `KDM_DEBUG_PORT` (WebView2 CDP), `KDM_UPDATE_URL` (fake update server). `cargo run --release -p engine --example serve -- out.json` starts local test servers.

## macOS port notes
Portable as is: `engine` logic (probe, plan, http, state, queue, torrent), `ui.html`/`widget.html`, the extension.
Windows-only, needs a macOS equivalent:
- `engine/src/http.rs`: `disk_info` (GetDiskFreeSpaceExW/GetVolumeInformationW -> `statvfs`), `set_sparse` (skip on APFS: files are sparse by default), `FileExt::seek_write` -> `std::os::unix::fs::FileExt::write_at`.
- `engine/src/queue.rs`: `local_minutes` (GetLocalTime -> `chrono::Local`).
- `app/src/sys.rs`: single instance, title bar colours, ShellExecute/explorer, clipboard, focus-assist detection, startup registry, native-host registration (macOS: `~/Library/Application Support/Google/Chrome/NativeMessagingHosts/one.kermi.kdm.json`).
- `app/src/pipe.rs` + `nmhost`: Windows named pipe -> Unix domain socket.
- `app/src/updater.rs`: WinHTTP + exe swap -> HTTPS client + `.app` replacement.
- tao/wry work on macOS (WKWebView instead of WebView2); tray via tray-icon works too.

---

© Kermi · [kermi.one](https://kermi.one)
