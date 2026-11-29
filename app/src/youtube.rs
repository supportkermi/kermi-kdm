//! YouTube links: turn a watch/shorts/youtu.be URL into a direct MP4 or MP3 link through the same
//! converter y2mate's widget uses (cnv.cx), then hand it to the engine as an ordinary download.
//!
//! Flow (from the widget's own script): GET /v2/sanity/key?id=<video> -> {key};
//! POST /v2/converter (form, header `key`) -> {status:"tunnel", url, filename}.
//! The tunnel host answers 403 unless the request carries the widget's Referer, so the item keeps it.

use serde::Deserialize;
use std::time::Duration;

const API: &str = "https://cnv.cx/v2";
pub const REFERER: &str = "https://iframe.y2meta-uk.com/";
const ORIGIN: &str = "https://iframe.y2meta-uk.com";
pub const UA: &str = "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/131.0.0.0 Safari/537.36";

/// Prefix stored in an item's `source`, so "Refresh link" can convert again: `youtube:<id>:<fmt>:<quality>`.
pub const SOURCE_PREFIX: &str = "youtube:";

#[derive(Debug, Clone, PartialEq)]
pub struct Choice {
    pub mp3: bool,
    /// Video height (1080, 720, 360, 240, 144) or audio kbps (320, 256, 128).
    pub quality: u32,
}

impl Default for Choice {
    fn default() -> Self {
        Choice { mp3: false, quality: 720 }
    }
}

impl Choice {
    pub fn new(format: &str, quality: u32) -> Choice {
        let mp3 = format.eq_ignore_ascii_case("mp3");
        let ok: &[u32] = if mp3 { &[320, 256, 128] } else { &[1080, 720, 360, 240, 144] };
        let quality = if ok.contains(&quality) { quality } else if mp3 { 128 } else { 720 };
        Choice { mp3, quality }
    }

    pub fn source(&self, id: &str) -> String {
        format!("{SOURCE_PREFIX}{id}:{}:{}", if self.mp3 { "mp3" } else { "mp4" }, self.quality)
    }
}

/// Parse an item's `source` back into the video id and choice.
pub fn from_source(s: &str) -> Option<(String, Choice)> {
    let rest = s.strip_prefix(SOURCE_PREFIX)?;
    let mut p = rest.split(':');
    let id = p.next()?.to_string();
    let fmt = p.next()?;
    let q = p.next()?.parse().ok()?;
    valid_id(&id).then(|| (id, Choice::new(fmt, q)))
}

fn valid_id(id: &str) -> bool {
    id.len() == 11 && id.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
}

/// The 11-character video id of a YouTube link (watch, youtu.be, shorts, embed, live, music, mobile).
pub fn video_id(text: &str) -> Option<String> {
    let u = url::Url::parse(text.trim()).ok()?;
    let host = u.host_str()?.trim_start_matches("www.").trim_start_matches("m.").trim_start_matches("music.");
    let id = match host {
        "youtu.be" => u.path_segments()?.next()?.to_string(),
        "youtube.com" | "youtube-nocookie.com" => {
            let mut seg = u.path_segments()?;
            match seg.next()? {
                "watch" => u.query_pairs().find(|(k, _)| k == "v")?.1.into_owned(),
                "shorts" | "embed" | "live" | "v" => seg.next()?.to_string(),
                _ => return None,
            }
        }
        _ => return None,
    };
    valid_id(&id).then_some(id)
}

#[derive(Debug, Clone)]
pub struct Resolved {
    pub url: url::Url,
    pub file_name: String,
}

#[derive(Deserialize)]
struct KeyResp {
    key: String,
}

#[derive(Deserialize)]
struct ConvResp {
    url: Option<String>,
    filename: Option<String>,
    #[serde(default)]
    status: String,
}

/// Headers the download itself must send.
pub fn download_headers() -> Vec<(String, String)> {
    vec![("Referer".into(), REFERER.into()), ("User-Agent".into(), UA.into())]
}

pub async fn resolve(id: &str, c: &Choice) -> Result<Resolved, String> {
    let client = reqwest::Client::builder().timeout(Duration::from_secs(90)).build().map_err(|e| e.to_string())?;
    let key: KeyResp = client
        .get(format!("{API}/sanity/key?id={id}"))
        .header("User-Agent", UA)
        .header("Origin", ORIGIN)
        .header("Referer", REFERER)
        .send()
        .await
        .map_err(|e| e.to_string())?
        .error_for_status()
        .map_err(|e| e.to_string())?
        .bytes()
        .await
        .map_err(|e| e.to_string())
        .and_then(|b| serde_json::from_slice(&b).map_err(|e| e.to_string()))?;
    let (fmt, abr, vq) = if c.mp3 { ("mp3", c.quality, 720) } else { ("mp4", 128, c.quality) };
    let form = [
        ("link", format!("https://youtu.be/{id}")),
        ("format", fmt.to_string()),
        ("audioBitrate", abr.to_string()),
        ("videoQuality", vq.to_string()),
        ("filenameStyle", "pretty".to_string()),
        ("vCodec", "h264".to_string()),
    ];
    let body = form
        .iter()
        .map(|(k, v)| format!("{k}={}", url::form_urlencoded::byte_serialize(v.as_bytes()).collect::<String>()))
        .collect::<Vec<_>>()
        .join("&");
    let r: ConvResp = client
        .post(format!("{API}/converter"))
        .header("User-Agent", UA)
        .header("Origin", ORIGIN)
        .header("Referer", REFERER)
        .header("key", key.key)
        .header("Content-Type", "application/x-www-form-urlencoded")
        .body(body)
        .send()
        .await
        .map_err(|e| e.to_string())?
        .error_for_status()
        .map_err(|e| e.to_string())?
        .bytes()
        .await
        .map_err(|e| e.to_string())
        .and_then(|b| serde_json::from_slice(&b).map_err(|e| e.to_string()))?;
    let link = r.url.ok_or_else(|| format!("converter status {}", r.status))?;
    let url = url::Url::parse(&link).map_err(|e| e.to_string())?;
    let ext = if c.mp3 { "mp3" } else { "mp4" };
    let file_name = clean_name(r.filename.as_deref().unwrap_or(id), ext);
    Ok(Resolved { url, file_name })
}

/// A Windows-safe file name that ends in the right extension.
pub fn clean_name(raw: &str, ext: &str) -> String {
    let mut s: String = raw
        .chars()
        .map(|ch| if "<>:\"/\\|?*".contains(ch) || ch.is_control() { '_' } else { ch })
        .collect();
    s = s.split_whitespace().collect::<Vec<_>>().join(" ");
    let s = s.trim_matches(|c: char| c == '.' || c == ' ').to_string();
    let s = if s.is_empty() { "video".to_string() } else { s };
    let dot = format!(".{ext}");
    let stem = s.strip_suffix(&dot).unwrap_or(&s);
    let stem: String = stem.chars().take(180).collect();
    format!("{stem}{dot}")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ids() {
        assert_eq!(video_id("https://www.youtube.com/watch?v=Tnu-sLhD6ps").as_deref(), Some("Tnu-sLhD6ps"));
        assert_eq!(video_id("https://youtu.be/Tnu-sLhD6ps?si=x").as_deref(), Some("Tnu-sLhD6ps"));
        assert_eq!(video_id("https://m.youtube.com/watch?feature=a&v=jNQXAC9IVRw").as_deref(), Some("jNQXAC9IVRw"));
        assert_eq!(video_id("https://www.youtube.com/shorts/jNQXAC9IVRw").as_deref(), Some("jNQXAC9IVRw"));
        assert_eq!(video_id("https://music.youtube.com/watch?v=jNQXAC9IVRw&list=x").as_deref(), Some("jNQXAC9IVRw"));
        assert_eq!(video_id("https://www.youtube.com/@channel"), None);
        assert_eq!(video_id("https://example.com/watch?v=jNQXAC9IVRw"), None);
        assert_eq!(video_id("https://www.youtube.com/watch?v=short"), None);
    }

    #[test]
    fn source_roundtrip() {
        let c = Choice::new("mp3", 256);
        let (id, back) = from_source(&c.source("Tnu-sLhD6ps")).unwrap();
        assert_eq!(id, "Tnu-sLhD6ps");
        assert_eq!(back, c);
        assert_eq!(Choice::new("mp4", 999).quality, 720);
    }

    #[test]
    fn names() {
        assert_eq!(clean_name("A/B: c?.mp4", "mp4"), "A_B_ c_.mp4");
        assert_eq!(clean_name("Song", "mp3"), "Song.mp3");
        assert_eq!(clean_name("  ", "mp4"), "video.mp4");
    }
}
