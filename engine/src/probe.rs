//! Ask the server what it has: size, range support, validators, name.

use crate::{filename::safe_file_name, EngineError};
use reqwest::header::{self, HeaderMap};
use serde::{Deserialize, Serialize};
use url::Url;

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RemoteInfo {
    pub final_url: Url,
    pub size: Option<u64>,
    pub ranges: bool,
    pub etag: Option<String>,
    pub last_modified: Option<String>,
    pub file_name: String,
}

/// `GET` with `Range: bytes=0-0`. Ranges count as supported only for a 206 with a total in `Content-Range`;
/// a 200 means the server ignored the range, and the body is dropped unread.
pub async fn probe(client: &reqwest::Client, url: &Url, headers: &HeaderMap) -> Result<RemoteInfo, EngineError> {
    let resp = client
        .get(url.clone())
        .headers(headers.clone())
        .header(header::RANGE, "bytes=0-0")
        .send()
        .await?;
    let status = resp.status().as_u16();
    let h = resp.headers();
    let text = |k: header::HeaderName| h.get(k).and_then(|v| v.to_str().ok()).map(str::to_string);
    let (ranges, size) = match status {
        206 => {
            let total = text(header::CONTENT_RANGE)
                .and_then(|cr| cr.rsplit('/').next().and_then(|t| t.trim().parse::<u64>().ok()));
            (total.is_some(), total)
        }
        200 => (false, resp.content_length().filter(|_| h.contains_key(header::CONTENT_LENGTH))),
        // A signed link that is already dead: the UI offers a fresh link instead of a plain failure.
        401 | 403 | 410 => return Err(EngineError::LinkExpired),
        s => return Err(EngineError::Status(s)),
    };
    let final_url = resp.url().clone();
    let file_name = safe_file_name(text(header::CONTENT_DISPOSITION).as_deref(), &final_url);
    Ok(RemoteInfo {
        final_url,
        size,
        ranges,
        etag: text(header::ETAG),
        last_modified: text(header::LAST_MODIFIED),
        file_name,
    })
}
