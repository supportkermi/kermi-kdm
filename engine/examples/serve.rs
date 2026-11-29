//! Dev server for UI checks: `cargo run --example serve -- <out.json>` prints URLs for a normal file,
//! a file whose link expires at 30%, and a server without range support.
#[path = "../tests/common/server.rs"]
mod server;
use server::*;

#[tokio::main]
async fn main() {
    let out = std::env::args().nth(1).unwrap_or_else(|| "serve.json".into());
    const MIB: usize = 1 << 20;
    let (_a, a) = TestServer::start(ServeOpts::new(random_body(160 * MIB, 1))).await;
    let mut e = ServeOpts::new(random_body(120 * MIB, 2));
    e.status_after = Some((36 * MIB as u64, 403));
    let (_b, b) = TestServer::start(e).await;
    let (_b2, b2) = TestServer::start(ServeOpts::new(random_body(120 * MIB, 2))).await;
    let mut n = ServeOpts::new(random_body(40 * MIB, 3));
    n.ranges = RangeMode::None;
    let (_c, c) = TestServer::start(n).await;
    let mut k = ServeOpts::new(random_body(24 * MIB, 4));
    k.require_cookie = Some("session=abc".into());
    let (_d, d) = TestServer::start(k).await;
    let mut g = ServeOpts::new(random_body(100 * MIB, 5));
    g.status_after = Some((30 * MIB as u64, 403));
    g.expire_first_token = true;
    g.html = Some("<!doctype html><title>Course files</title><a id=l>course-videos.zip</a><script>document.getElementById('l').href='/files/course-videos.zip?token='+Date.now()+Math.random().toString(36).slice(2)</script>".into());
    let (_g, gu) = TestServer::start(g).await;
    let j = format!(
        "{{\"big\":\"{}\",\"expiring\":\"{}\",\"fresh\":\"{}\",\"norange\":\"{}\",\"cookie\":\"{}\",\"signedPage\":\"{}\"}}",
        a.join("ubuntu-24.04-desktop-amd64.iso").unwrap(),
        b.join("project-assets.7z").unwrap(),
        b2.join("project-assets.7z").unwrap(),
        c.join("podcast-ep-112.mp3").unwrap(),
        d.join("members-only.zip").unwrap(),
        gu.join("course.html").unwrap()
    );
    std::fs::write(&out, &j).unwrap();
    println!("{j}");
    loop {
        tokio::time::sleep(std::time::Duration::from_secs(3600)).await;
    }
}
