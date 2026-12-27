//! `ever-one static` as the `ever-one-static` image runs it (spec 032 / H11, A-H11-18): the built
//! binary serving a folder over HTTP, with the single-page fallback, the custom 404, the cache
//! rules and the redirects file.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    reason = "assertions in tests are the point; a failed expect IS the test failing"
)]

use std::process::{Child, Command};
use std::time::{Duration, Instant};

/// The server process, stopped when dropped.
struct Server(Child);

impl Drop for Server {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn free_port() -> u16 {
    std::net::TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port()
}

#[tokio::test]
async fn the_static_role_serves_a_built_site() {
    let dir = std::env::temp_dir().join(format!("ever-one-static-cli-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(dir.join("assets")).unwrap();
    std::fs::write(dir.join("index.html"), "<h1>app</h1>").unwrap();
    std::fs::write(dir.join("404.html"), "<h1>lost</h1>").unwrap();
    std::fs::write(dir.join("assets/app-9f8e7d6c.js"), "1").unwrap();
    std::fs::write(dir.join("ever-redirects.txt"), "/old /new 308\n").unwrap();
    let start = |port: u16| {
        Server(
            Command::new(env!("CARGO_BIN_EXE_ever-one"))
                .arg("static")
                .env("EVER_STATIC_DIR", &dir)
                .env("PORT", port.to_string())
                .env("EVER_STATIC_NOT_FOUND", "spa")
                .spawn()
                .expect("start ever-one static"),
        )
    };
    let mut port = free_port();
    let mut server = start(port);
    let http = reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .unwrap();
    let deadline = Instant::now() + Duration::from_mins(1);
    let home = loop {
        match http.get(format!("http://127.0.0.1:{port}/")).send().await {
            Ok(r) => break r,
            Err(_) if Instant::now() < deadline => {
                // Another program may have taken the port since: the server ended, the next port.
                if server.0.try_wait().unwrap().is_some() {
                    port = free_port();
                    server = start(port);
                }
                tokio::time::sleep(Duration::from_millis(100)).await;
            }
            Err(e) => panic!("ever-one static did not answer: {e}"),
        }
    };
    let base = format!("http://127.0.0.1:{port}");
    assert_eq!(home.status(), 200);
    assert_eq!(home.headers()["cache-control"], "no-cache");
    assert_eq!(home.text().await.unwrap(), "<h1>app</h1>");
    let route = http
        .get(format!("{base}/settings/profile"))
        .send()
        .await
        .unwrap();
    assert_eq!(route.status(), 200, "the single-page fallback");
    let asset = http
        .get(format!("{base}/assets/app-9f8e7d6c.js"))
        .send()
        .await
        .unwrap();
    assert_eq!(
        asset.headers()["cache-control"],
        "public, max-age=31536000, immutable"
    );
    let missing = http
        .get(format!("{base}/assets/gone.js"))
        .send()
        .await
        .unwrap();
    assert_eq!(missing.status(), 404);
    assert_eq!(missing.text().await.unwrap(), "<h1>lost</h1>");
    let moved = http.get(format!("{base}/old")).send().await.unwrap();
    assert_eq!(moved.status(), 308);
    assert_eq!(moved.headers()["location"], "/new");
    drop(server);
    let _ = std::fs::remove_dir_all(&dir);
}
