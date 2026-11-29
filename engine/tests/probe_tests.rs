mod common;
use common::server::*;
use engine::filename::{safe_file_name, unique_path};
use engine::probe::probe;
use reqwest::header::HeaderMap;

fn client() -> reqwest::Client {
    reqwest::Client::new()
}

#[tokio::test]
async fn probe_detects_ranges() {
    let body = random_body(300_000, 1);
    let (_s, url) = TestServer::start(ServeOpts::new(body)).await;
    let info = probe(&client(), &url, &HeaderMap::new()).await.unwrap();
    assert!(info.ranges);
    assert_eq!(info.size, Some(300_000));
    assert_eq!(info.etag.as_deref(), Some("\"v1\""));
    assert_eq!(info.file_name, "test.bin");
}

#[tokio::test]
async fn probe_fake_ranges_is_false() {
    let mut o = ServeOpts::new(random_body(300_000, 2));
    o.ranges = RangeMode::Fake;
    let (_s, url) = TestServer::start(o).await;
    let info = probe(&client(), &url, &HeaderMap::new()).await.unwrap();
    assert!(!info.ranges);
    assert_eq!(info.size, Some(300_000));
}

#[tokio::test]
async fn probe_chunked_size_none() {
    let mut o = ServeOpts::new(random_body(300_000, 3));
    o.ranges = RangeMode::None;
    o.chunked = true;
    let (_s, url) = TestServer::start(o).await;
    let info = probe(&client(), &url, &HeaderMap::new()).await.unwrap();
    assert!(!info.ranges);
    assert_eq!(info.size, None);
}

#[tokio::test]
async fn probe_uses_content_disposition() {
    let mut o = ServeOpts::new(random_body(1000, 4));
    o.content_disposition = Some("attachment; filename=\"report.pdf\"".into());
    let (_s, url) = TestServer::start(o).await;
    let info = probe(&client(), &url, &HeaderMap::new()).await.unwrap();
    assert_eq!(info.file_name, "report.pdf");
}

fn u(s: &str) -> url::Url {
    url::Url::parse(s).unwrap()
}

#[test]
fn name_rfc5987_arabic() {
    let cd = "attachment; filename=\"x.zip\"; filename*=UTF-8''%D9%85%D9%84%D9%81.zip";
    assert_eq!(safe_file_name(Some(cd), &u("http://h/a")), "ملف.zip");
}

#[test]
fn name_from_url_percent_decoded() {
    assert_eq!(safe_file_name(None, &u("http://h/dir/my%20file.iso?x=1")), "my file.iso");
}

#[test]
fn name_fallback_when_url_has_no_file() {
    assert_eq!(safe_file_name(None, &u("http://h/")), "download");
}

#[test]
fn name_reserved() {
    assert_eq!(safe_file_name(Some("attachment; filename=CON.txt"), &u("http://h/")), "_CON.txt");
    assert_eq!(safe_file_name(Some("attachment; filename=nul"), &u("http://h/")), "_nul");
}

#[test]
fn name_illegal_chars() {
    assert_eq!(safe_file_name(Some("attachment; filename=\"a:b?.zip\""), &u("http://h/")), "a_b_.zip");
    assert_eq!(safe_file_name(Some("attachment; filename=\"..\\..\\evil.exe\""), &u("http://h/")), ".._.._evil.exe");
    assert_eq!(safe_file_name(Some("attachment; filename=\"trail. \""), &u("http://h/")), "trail");
}

#[test]
fn unique_path_appends_counter() {
    let dir = std::env::temp_dir().join(format!("kdm-up-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("a.zip"), b"x").unwrap();
    assert_eq!(unique_path(&dir, "a.zip"), dir.join("a (1).zip"));
    std::fs::write(dir.join("a (1).zip"), b"x").unwrap();
    assert_eq!(unique_path(&dir, "a.zip"), dir.join("a (2).zip"));
    assert_eq!(unique_path(&dir, "b.zip"), dir.join("b.zip"));
    std::fs::remove_dir_all(&dir).unwrap();
}
