//! `ever-one static` (spec 032 / H11 decision 11): the file server of the `static` build strategy,
//! the entrypoint of the `ever-one-static` image. It serves a folder of built files:
//!
//! - `GET`/`HEAD` only; a folder answers its `index.html`, and `/about` answers `about.html`;
//! - precompressed `.br`/`.gz` siblings when the client accepts them;
//! - `Cache-Control`: HTML `no-cache`; hashed asset names (`index-B2x9fQ1a.js`) and the
//!   `EVER_STATIC_IMMUTABLE` paths one year `immutable`; anything else revalidated;
//! - a path that does not exist answers `index.html` (200) for a single-page app, or `404.html`
//!   (404) when the site has one;
//! - redirects from `ever-redirects.txt` and headers from `ever-headers.txt` in the folder (both
//!   read once at start, never served).
//!
//! Environment:
//! - `EVER_STATIC_DIR`: the folder (default `/srv`);
//! - `PORT`: where it listens (default 8080);
//! - `EVER_STATIC_NOT_FOUND`: `spa` or `page` (default `page`);
//! - `EVER_STATIC_IMMUTABLE`: space-separated paths cached for a year (`/assets/*`).

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use axum::Router;
use axum::body::Body;
use axum::extract::{Request, State};
use axum::http::{HeaderMap, HeaderName, HeaderValue, Method, StatusCode, header};
use axum::response::{IntoResponse, Response};
use tower::ServiceExt as _;
use tower_http::services::ServeFile;

/// The redirects file in the served folder.
pub(crate) const REDIRECTS_FILE: &str = "ever-redirects.txt";
/// The headers file in the served folder.
pub(crate) const HEADERS_FILE: &str = "ever-headers.txt";

const NO_CACHE: &str = "no-cache";
const IMMUTABLE: &str = "public, max-age=31536000, immutable";
const REVALIDATE: &str = "public, max-age=0, must-revalidate";

/// One line of `ever-redirects.txt`: `from to [status]`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Redirect {
    /// The path, or a prefix ending in `/*`.
    from: String,
    /// Where to: a path or an address; `:splat` takes what `*` matched.
    to: String,
    /// 301, 302, 303, 307, 308, or 200 (served from `to` without a redirect).
    status: u16,
}

/// One line of `ever-headers.txt`: `path Name: value`.
#[derive(Debug, Clone)]
pub(crate) struct HeaderRule {
    /// The path, or a prefix ending in `*`.
    path: String,
    name: HeaderName,
    value: HeaderValue,
}

/// What a served folder is.
#[derive(Debug, Clone)]
pub(crate) struct Site {
    dir: PathBuf,
    spa: bool,
    immutable: Vec<String>,
    redirects: Vec<Redirect>,
    headers: Vec<HeaderRule>,
}

/// A path pattern: exact, or a prefix when it ends in `*`.
fn matches(pattern: &str, path: &str) -> bool {
    match pattern.strip_suffix('*') {
        Some(prefix) => path.starts_with(prefix),
        None => pattern == path,
    }
}

/// `ever-redirects.txt`: one rule per line, `#` comments; a bad line is an error naming it.
pub(crate) fn parse_redirects(text: &str) -> Result<Vec<Redirect>, String> {
    let mut out = Vec::new();
    for (n, line) in text.lines().enumerate() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let parts: Vec<&str> = line.split_whitespace().collect();
        let (from, to, status) = match parts.as_slice() {
            [from, to] => (*from, *to, 301),
            [from, to, status] => (
                *from,
                *to,
                status
                    .parse::<u16>()
                    .map_err(|_| format!("{REDIRECTS_FILE} line {}: bad status", n + 1))?,
            ),
            _ => {
                return Err(format!(
                    "{REDIRECTS_FILE} line {}: `from to [status]`",
                    n + 1
                ));
            }
        };
        if !from.starts_with('/') || !matches!(status, 200 | 301 | 302 | 303 | 307 | 308) {
            return Err(format!(
                "{REDIRECTS_FILE} line {}: a path from `/` and a status of 200, 301, 302, 303, 307 or 308",
                n + 1
            ));
        }
        if status == 200 && !to.starts_with('/') {
            return Err(format!(
                "{REDIRECTS_FILE} line {}: a 200 serves a path of the site",
                n + 1
            ));
        }
        out.push(Redirect {
            from: from.to_owned(),
            to: to.to_owned(),
            status,
        });
    }
    Ok(out)
}

/// `ever-headers.txt`: `path Name: value` per line, `#` comments.
pub(crate) fn parse_headers(text: &str) -> Result<Vec<HeaderRule>, String> {
    let mut out = Vec::new();
    for (n, line) in text.lines().enumerate() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let bad = || format!("{HEADERS_FILE} line {}: `path Name: value`", n + 1);
        let (path, rest) = line.split_once(char::is_whitespace).ok_or_else(bad)?;
        let (name, value) = rest.trim().split_once(':').ok_or_else(bad)?;
        let name = HeaderName::try_from(name.trim()).map_err(|_| bad())?;
        let value = HeaderValue::try_from(value.trim()).map_err(|_| bad())?;
        if !path.starts_with('/') {
            return Err(bad());
        }
        out.push(HeaderRule {
            path: path.to_owned(),
            name,
            value,
        });
    }
    Ok(out)
}

/// `%xx` decoded; `None` for a malformed escape or bytes that are not UTF-8.
fn percent_decode(path: &str) -> Option<String> {
    let bytes = path.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' {
            let hex = path.get(i + 1..i + 3)?;
            if !hex.bytes().all(|b| b.is_ascii_hexdigit()) {
                return None;
            }
            out.push(u8::from_str_radix(hex, 16).ok()?);
            i += 3;
        } else {
            out.push(bytes[i]);
            i += 1;
        }
    }
    String::from_utf8(out).ok()
}

/// The request path, decoded and checked: no `..`, no backslash, no NUL, no hidden segment
/// (`.well-known` excepted).
fn clean(path: &str) -> Option<String> {
    let decoded = percent_decode(path)?;
    if !decoded.starts_with('/') || decoded.contains(['\\', '\0']) {
        return None;
    }
    let ok = decoded
        .split('/')
        .all(|s| s != ".." && s != "." && (!s.starts_with('.') || s == ".well-known"));
    ok.then_some(decoded)
}

/// A file name with a content hash in it (`index-B2x9fQ1a.js`, `main.3f2a1b9c.css`): the part of
/// the stem after its last `-` or `.`, at least 8 letters, digits or `_`, with a digit and a letter.
fn hashed(name: &str) -> bool {
    let Some((stem, _ext)) = name.rsplit_once('.') else {
        return false;
    };
    let part = stem.rsplit(['-', '.']).next().unwrap_or("");
    part.len() >= 8
        && part.len() <= 64
        && part != stem
        && part.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
        && part.chars().any(|c| c.is_ascii_digit())
        && part.chars().any(|c| c.is_ascii_alphabetic())
}

fn is_html(path: &Path) -> bool {
    path.extension()
        .and_then(|e| e.to_str())
        .is_some_and(|e| e.eq_ignore_ascii_case("html") || e.eq_ignore_ascii_case("htm"))
}

impl Site {
    /// The site of `dir`, reading its redirects and headers files.
    ///
    /// # Errors
    /// A redirects or headers file that is there but does not parse.
    pub(crate) fn load(dir: PathBuf, spa: bool, immutable: Vec<String>) -> Result<Self, String> {
        let read = |name: &str| std::fs::read_to_string(dir.join(name)).ok();
        let redirects = read(REDIRECTS_FILE)
            .map(|t| parse_redirects(&t))
            .transpose()?
            .unwrap_or_default();
        let headers = read(HEADERS_FILE)
            .map(|t| parse_headers(&t))
            .transpose()?
            .unwrap_or_default();
        Ok(Self {
            dir,
            spa,
            immutable,
            redirects,
            headers,
        })
    }

    /// The file of a clean path: itself, its `index.html`, or `<path>.html`.
    fn resolve(&self, path: &str) -> Option<PathBuf> {
        let rel = path.trim_start_matches('/');
        if rel == REDIRECTS_FILE || rel == HEADERS_FILE {
            return None;
        }
        // Only names inside the folder: no root, drive or prefix (`C:` on Windows) to join onto.
        if !Path::new(rel)
            .components()
            .all(|c| matches!(c, std::path::Component::Normal(_)))
        {
            return None;
        }
        let file = self.dir.join(rel);
        if file.is_file() {
            return Some(file);
        }
        let index = file.join("index.html");
        if index.is_file() {
            return Some(index);
        }
        let page = self.dir.join(format!("{}.html", rel.trim_end_matches('/')));
        (!rel.is_empty() && page.is_file()).then_some(page)
    }

    /// The redirect rule for `path`, with `:splat` filled in.
    fn redirect(&self, path: &str) -> Option<(String, u16)> {
        self.redirects.iter().find_map(|r| {
            let splat = match r.from.strip_suffix('*') {
                Some(prefix) => path.strip_prefix(prefix)?,
                None if r.from == path => "",
                None => return None,
            };
            Some((r.to.replace(":splat", splat), r.status))
        })
    }

    fn cache_control(&self, path: &str, file: &Path) -> &'static str {
        if is_html(file) {
            NO_CACHE
        } else if self.immutable.iter().any(|p| matches(p, path))
            || file
                .file_name()
                .and_then(|n| n.to_str())
                .is_some_and(hashed)
        {
            IMMUTABLE
        } else {
            REVALIDATE
        }
    }

    fn finish(&self, path: &str, cache: &'static str, mut response: Response) -> Response {
        let headers = response.headers_mut();
        headers.insert(header::CACHE_CONTROL, HeaderValue::from_static(cache));
        for rule in self.headers.iter().filter(|r| matches(&r.path, path)) {
            headers.insert(rule.name.clone(), rule.value.clone());
        }
        response
    }

    /// A page read whole, with `status` (the SPA shell, the 404 page).
    async fn page(&self, file: &Path, status: StatusCode, head: bool) -> Option<Response> {
        let bytes = tokio::fs::read(file).await.ok()?;
        let mut response = Response::new(if head {
            Body::empty()
        } else {
            Body::from(bytes)
        });
        *response.status_mut() = status;
        response.headers_mut().insert(
            header::CONTENT_TYPE,
            HeaderValue::from_static("text/html; charset=utf-8"),
        );
        Some(response)
    }

    async fn file(&self, file: &Path, req: Request) -> Response {
        let compressed = ["br", "gz"].iter().any(|ext| {
            let mut name = file.as_os_str().to_owned();
            name.push(".");
            name.push(ext);
            Path::new(&name).is_file()
        });
        let mut response = match ServeFile::new(file)
            .precompressed_br()
            .precompressed_gzip()
            .oneshot(req)
            .await
        {
            Ok(r) => r.map(Body::new),
            Err(never) => match never {},
        };
        if compressed {
            response
                .headers_mut()
                .insert(header::VARY, HeaderValue::from_static("accept-encoding"));
        }
        response
    }
}

/// The client wants a page (a single-page app's route), not a missing asset.
fn wants_page(path: &str, headers: &HeaderMap) -> bool {
    let last = path.rsplit('/').next().unwrap_or("");
    !last.contains('.')
        || headers
            .get(header::ACCEPT)
            .and_then(|v| v.to_str().ok())
            .is_some_and(|v| v.contains("text/html"))
}

async fn serve(State(site): State<Arc<Site>>, req: Request) -> Response {
    let head = req.method() == Method::HEAD;
    if !head && req.method() != Method::GET {
        return (
            StatusCode::METHOD_NOT_ALLOWED,
            [(header::ALLOW, "GET, HEAD")],
        )
            .into_response();
    }
    let Some(mut path) = clean(req.uri().path()) else {
        return StatusCode::BAD_REQUEST.into_response();
    };
    if let Some((to, status)) = site.redirect(&path) {
        if status == 200 {
            match clean(&to) {
                Some(p) => path = p,
                None => return StatusCode::BAD_REQUEST.into_response(),
            }
        } else {
            let location = match req.uri().query() {
                Some(q) if !to.contains('?') => format!("{to}?{q}"),
                _ => to,
            };
            let status = StatusCode::from_u16(status).unwrap_or(StatusCode::MOVED_PERMANENTLY);
            let response = match HeaderValue::try_from(location) {
                Ok(l) => (status, [(header::LOCATION, l)]).into_response(),
                Err(_) => StatusCode::BAD_REQUEST.into_response(),
            };
            return site.finish(&path, NO_CACHE, response);
        }
    }
    if let Some(file) = site.resolve(&path) {
        let cache = site.cache_control(&path, &file);
        let response = site.file(&file, req).await;
        return site.finish(&path, cache, response);
    }
    if site.spa
        && wants_page(&path, req.headers())
        && let Some(r) = site
            .page(&site.dir.join("index.html"), StatusCode::OK, head)
            .await
    {
        return site.finish(&path, NO_CACHE, r);
    }
    let response = match site
        .page(&site.dir.join("404.html"), StatusCode::NOT_FOUND, head)
        .await
    {
        Some(r) => r,
        None => (StatusCode::NOT_FOUND, "Not Found").into_response(),
    };
    site.finish(&path, NO_CACHE, response)
}

/// The server of `site`.
pub(crate) fn router(site: Site) -> Router {
    Router::new().fallback(serve).with_state(Arc::new(site))
}

/// Runs `ever-one static` with `env`; the exit code.
#[allow(clippy::print_stderr, reason = "a command line error is printed")]
pub(crate) async fn run(env: &BTreeMap<String, String>) -> i32 {
    let get = |k: &str| env.get(k).filter(|v| !v.is_empty());
    let dir = PathBuf::from(get("EVER_STATIC_DIR").map_or("/srv", String::as_str));
    let spa = match get("EVER_STATIC_NOT_FOUND").map(String::as_str) {
        None | Some("page") => false,
        Some("spa") => true,
        Some(other) => {
            eprintln!("EVER_STATIC_NOT_FOUND is `spa` or `page`, not `{other}`");
            return 2;
        }
    };
    let immutable = get("EVER_STATIC_IMMUTABLE")
        .map(|v| v.split_whitespace().map(str::to_owned).collect())
        .unwrap_or_default();
    let port = match get("PORT").map_or(Ok(8080), |p| p.parse::<u16>()) {
        Ok(p) => p,
        Err(e) => {
            eprintln!("PORT: {e}");
            return 2;
        }
    };
    if !dir.is_dir() {
        eprintln!("{}: not a folder", dir.display());
        return 2;
    }
    let site = match Site::load(dir, spa, immutable) {
        Ok(s) => s,
        Err(e) => {
            eprintln!("{e}");
            return 2;
        }
    };
    let listener = match tokio::net::TcpListener::bind(("0.0.0.0", port)).await {
        Ok(l) => l,
        Err(e) => {
            eprintln!("listen on {port}: {e}");
            return 2;
        }
    };
    tracing::info!(port, "ever-one static: serving");
    match axum::serve(listener, router(site))
        .with_graceful_shutdown(crate::app::shutdown_signal())
        .await
    {
        Ok(()) => 0,
        Err(e) => {
            eprintln!("{e}");
            1
        }
    }
}

#[cfg(test)]
#[allow(
    clippy::unwrap_used,
    clippy::expect_used,
    reason = "assertions in tests are the point"
)]
mod tests {
    use axum::body::{Body, to_bytes};
    use axum::http::{Request, StatusCode, header};
    use tower::ServiceExt as _;

    use super::{Site, hashed, parse_headers, parse_redirects, router};

    /// A folder removed when dropped.
    struct TempDir(std::path::PathBuf);

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    /// A built single-page app: `index.html`, a hashed asset (and its `.br`), a `404.html`, the
    /// redirects and headers files.
    fn site(spa: bool) -> (TempDir, Site) {
        static NEXT: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
        let n = NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let dir = TempDir(
            std::env::temp_dir().join(format!("ever-one-static-{}-{n}", std::process::id())),
        );
        let p = dir.0.as_path();
        std::fs::create_dir_all(p.join("assets")).unwrap();
        std::fs::create_dir_all(p.join("docs")).unwrap();
        std::fs::write(p.join("index.html"), "<h1>app</h1>").unwrap();
        std::fs::write(p.join("404.html"), "<h1>lost</h1>").unwrap();
        std::fs::write(p.join("about.html"), "<h1>about</h1>").unwrap();
        std::fs::write(p.join("docs/index.html"), "<h1>docs</h1>").unwrap();
        std::fs::write(p.join("robots.txt"), "User-agent: *").unwrap();
        std::fs::write(p.join("assets/index-B2x9fQ1a.js"), "console.log(1)").unwrap();
        std::fs::write(p.join("assets/index-B2x9fQ1a.js.br"), "brotli").unwrap();
        std::fs::write(p.join(".env"), "SECRET=1").unwrap();
        std::fs::write(
            p.join(super::REDIRECTS_FILE),
            "# moved\n/old /new 301\n/blog/* /posts/:splat 302\n/app/* /index.html 200\n",
        )
        .unwrap();
        std::fs::write(
            p.join(super::HEADERS_FILE),
            "/* X-Frame-Options: DENY\n/assets/* Access-Control-Allow-Origin: *\n",
        )
        .unwrap();
        let site = Site::load(p.to_path_buf(), spa, vec![]).unwrap();
        (dir, site)
    }

    async fn get(
        site: &Site,
        path: &str,
        accept: Option<(&str, &str)>,
    ) -> (StatusCode, axum::http::HeaderMap, String) {
        let mut req = Request::get(path);
        if let Some((k, v)) = accept {
            req = req.header(k, v);
        }
        let res = router(site.clone())
            .oneshot(req.body(Body::empty()).unwrap())
            .await
            .unwrap();
        let status = res.status();
        let headers = res.headers().clone();
        let body = to_bytes(res.into_body(), 1 << 20).await.unwrap();
        (status, headers, String::from_utf8_lossy(&body).into_owned())
    }

    fn cache(h: &axum::http::HeaderMap) -> &str {
        h.get(header::CACHE_CONTROL).unwrap().to_str().unwrap()
    }

    /// A-H11-18: SPA fallback, the custom 404, immutable hashed assets, `no-cache` HTML, the
    /// redirects file.
    #[tokio::test]
    async fn a_static_site_is_served_as_the_spec_says() {
        let (_dir, spa) = site(true);
        let (status, h, body) = get(&spa, "/", None).await;
        assert_eq!((status, body.as_str()), (StatusCode::OK, "<h1>app</h1>"));
        assert_eq!(cache(&h), "no-cache");
        assert_eq!(h.get("x-frame-options").unwrap(), "DENY");
        // A client-side route answers the app; a missing asset does not.
        let (status, h, body) = get(&spa, "/projects/42", None).await;
        assert_eq!((status, body.as_str()), (StatusCode::OK, "<h1>app</h1>"));
        assert_eq!(cache(&h), "no-cache");
        let (status, _, body) = get(&spa, "/assets/missing.js", None).await;
        assert_eq!(
            (status, body.as_str()),
            (StatusCode::NOT_FOUND, "<h1>lost</h1>")
        );
        // Hashed assets are immutable for a year, and served precompressed when accepted.
        let (status, h, body) = get(&spa, "/assets/index-B2x9fQ1a.js", None).await;
        assert_eq!((status, body.as_str()), (StatusCode::OK, "console.log(1)"));
        assert_eq!(cache(&h), "public, max-age=31536000, immutable");
        assert_eq!(h.get("access-control-allow-origin").unwrap(), "*");
        let (_, h, body) = get(
            &spa,
            "/assets/index-B2x9fQ1a.js",
            Some(("accept-encoding", "br, gzip")),
        )
        .await;
        assert_eq!(body, "brotli");
        assert_eq!(h.get(header::CONTENT_ENCODING).unwrap(), "br");
        assert_eq!(h.get(header::VARY).unwrap(), "accept-encoding");
        // Other files revalidate; pages resolve without `.html` and to a folder's index.
        let (_, h, _) = get(&spa, "/robots.txt", None).await;
        assert_eq!(cache(&h), "public, max-age=0, must-revalidate");
        assert_eq!(get(&spa, "/about", None).await.2, "<h1>about</h1>");
        assert_eq!(get(&spa, "/docs/", None).await.2, "<h1>docs</h1>");
        // Redirects, with the splat and the query; a 200 serves another path.
        let (status, h, _) = get(&spa, "/old", None).await;
        assert_eq!(status, StatusCode::MOVED_PERMANENTLY);
        assert_eq!(h.get(header::LOCATION).unwrap(), "/new");
        let (status, h, _) = get(&spa, "/blog/2026/hello?ref=x", None).await;
        assert_eq!(status, StatusCode::FOUND);
        assert_eq!(h.get(header::LOCATION).unwrap(), "/posts/2026/hello?ref=x");
        assert_eq!(get(&spa, "/app/anything", None).await.2, "<h1>app</h1>");
        // Never served: the config files, hidden files, a way out of the folder.
        for path in ["/ever-redirects.txt", "/ever-headers.txt", "/.env"] {
            assert_ne!(get(&spa, path, None).await.0, StatusCode::OK, "{path}");
        }
        assert_eq!(
            get(&spa, "/%2e%2e/etc/passwd", None).await.0,
            StatusCode::BAD_REQUEST
        );
        assert_eq!(get(&spa, "/%+f", None).await.0, StatusCode::BAD_REQUEST);
        // A file outside the folder named by its absolute path (a drive on Windows) is not served.
        let outside = TempDir(
            std::env::temp_dir().join(format!("ever-one-static-outside-{}", std::process::id())),
        );
        std::fs::create_dir_all(&outside.0).unwrap();
        std::fs::write(outside.0.join("secret.txt"), "outside").unwrap();
        let abs = outside
            .0
            .join("secret.txt")
            .to_string_lossy()
            .replace('\\', "/");
        let path = format!("/{}", abs.trim_start_matches('/')).replace(' ', "%20");
        let (_, _, body) = get(&spa, &path, None).await;
        assert_ne!(body, "outside", "{path}");
    }

    #[tokio::test]
    async fn without_spa_a_missing_page_is_the_sites_404() {
        let (_dir, site) = site(false);
        let (status, h, body) = get(&site, "/projects/42", None).await;
        assert_eq!(
            (status, body.as_str()),
            (StatusCode::NOT_FOUND, "<h1>lost</h1>")
        );
        assert_eq!(cache(&h), "no-cache");
        let res = router(site)
            .oneshot(Request::post("/").body(Body::empty()).unwrap())
            .await
            .unwrap();
        assert_eq!(res.status(), StatusCode::METHOD_NOT_ALLOWED);
    }

    #[test]
    fn hashed_names_and_bad_rule_lines() {
        for name in [
            "index-B2x9fQ1a.js",
            "main.3f2a1b9c.css",
            "chunk-AB12cd34.mjs",
        ] {
            assert!(hashed(name), "{name}");
        }
        for name in [
            "index.js",
            "favicon.ico",
            "logo-dark.svg",
            "12345678.png",
            "readme-abcdefgh.md",
        ] {
            assert!(!hashed(name), "{name}");
        }
        assert!(parse_redirects("old /new").is_err());
        assert!(parse_redirects("/old /new 404").is_err());
        assert!(parse_redirects("/a https://elsewhere.example/ 200").is_err());
        assert!(parse_headers("/x NoColon").is_err());
        assert!(parse_headers("x Name: v").is_err());
    }
}
