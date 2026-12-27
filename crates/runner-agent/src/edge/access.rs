//! Access logs (spec 027 / H06 decision 3a): Caddy writes one JSON line per request to a unix
//! socket the agent listens on; the agent keeps the fields One needs, drops the query string and
//! every header, and ships each line in its log batches (spec H16 stores and searches them).

use std::time::Duration;

use serde::{Deserialize, Serialize};
use serde_json::Value;

/// One request, as the agent ships it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AccessLine {
    /// When it was answered (ms since the Unix epoch).
    pub at_ms: u64,
    /// The route (`<resource>/<route>`); empty for the edge's own 404.
    pub route: String,
    /// The host asked for, without a port.
    pub host: String,
    /// `GET`, `POST`, …
    pub method: String,
    /// The path, never its query string.
    pub path: String,
    /// The status answered.
    pub status: u16,
    /// The bytes of the answer's body.
    pub bytes: u64,
    /// How long it took (ms).
    pub duration_ms: u64,
    /// The upstream that answered (`host:port`); empty when the edge answered itself.
    pub upstream: String,
    /// The client's address as the edge resolved it (decision 11).
    pub client: String,
    /// The host of the `Referer` header (never its path or query; spec 037 / H16 decision 21);
    /// empty without one.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub referrer: String,
    /// The client's family from its `User-Agent` (`Chrome`, `curl`, `bot`, …), never the header
    /// itself; empty without one.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub ua_family: String,
}

/// The family of a `User-Agent` header: a browser, a tool, `bot` for crawlers, `other` for the
/// rest; empty for none.
#[must_use]
pub fn ua_family(user_agent: &str) -> &'static str {
    let ua = user_agent.to_ascii_lowercase();
    if ua.trim().is_empty() {
        return "";
    }
    let has = |needle: &str| ua.contains(needle);
    if has("bot") || has("crawler") || has("spider") || has("slurp") {
        "bot"
    } else if has("curl/") {
        "curl"
    } else if has("wget/") {
        "wget"
    } else if has("python") {
        "python"
    } else if has("go-http-client") {
        "go"
    } else if has("edg/") || has("edge/") {
        "Edge"
    } else if has("opr/") || has("opera") {
        "Opera"
    } else if has("firefox/") || has("fxios/") {
        "Firefox"
    } else if has("chrome/") || has("crios/") || has("chromium/") {
        "Chrome"
    } else if has("safari/") {
        "Safari"
    } else {
        "other"
    }
}

/// Which access lines leave the node as `request` records, per route (spec 037 / H16 decision
/// 21): every one of a `full` route, none of an `off` one; of a `sampled` one, every answer of
/// 400 or more, the first 10 of each second and one in ten of the rest.
#[derive(Debug, Default)]
pub struct Sampler {
    /// Per route: the second (since the Unix epoch) and the requests counted in it.
    seconds: std::collections::HashMap<String, (u64, u64)>,
}

/// Requests a second a sampled route ships in full.
const SAMPLED_IN_FULL: u64 = 10;

impl Sampler {
    /// Whether `line`, of a route whose setting is `mode`, is shipped.
    pub fn keep(&mut self, line: &AccessLine, mode: ever_one_edge_api::AccessLog) -> bool {
        use ever_one_edge_api::AccessLog;
        match mode {
            AccessLog::Full => return true,
            AccessLog::Off => return false,
            AccessLog::Sampled => {}
        }
        let second = line.at_ms / 1_000;
        if self.seconds.len() > 1_000 {
            self.seconds.retain(|_, (s, _)| *s >= second);
        }
        let (at, n) = self
            .seconds
            .entry(line.route.clone())
            .or_insert((second, 0));
        if *at != second {
            *at = second;
            *n = 0;
        }
        *n += 1;
        line.status >= 400 || *n <= SAMPLED_IN_FULL || (*n - SAMPLED_IN_FULL).is_multiple_of(10)
    }
}

/// The log source the lines carry in log batches.
pub const SOURCE: &str = "edge";

fn millis(seconds: f64) -> u64 {
    Duration::try_from_secs_f64(seconds)
        .ok()
        .and_then(|d| u64::try_from(d.as_millis()).ok())
        .unwrap_or(0)
}

fn text(v: &Value) -> String {
    v.as_str().unwrap_or_default().to_owned()
}

/// The host without a `:port`.
fn bare_host(host: &str) -> &str {
    match host.rsplit_once(':') {
        Some((name, port)) if !name.contains(':') && port.bytes().all(|b| b.is_ascii_digit()) => {
            name
        }
        _ => host,
    }
}

/// The host of a `Referer` URL, in lower case and without a port or credentials; empty when it
/// names none.
fn referrer_host(referer: &str) -> String {
    let Some((_, rest)) = referer.split_once("://") else {
        return String::new();
    };
    let authority = rest.split(['/', '?', '#']).next().unwrap_or_default();
    let host = authority.rsplit_once('@').map_or(authority, |(_, h)| h);
    let host = if host.starts_with('[') {
        host.split_inclusive(']').next().unwrap_or_default()
    } else {
        bare_host(host)
    };
    if host.len() > 253 {
        return String::new();
    }
    host.to_ascii_lowercase()
}

/// The request in one of Caddy's JSON log lines; `None` for any other line.
#[must_use]
pub fn parse(raw: &str) -> Option<AccessLine> {
    let v: Value = serde_json::from_str(raw).ok()?;
    if !v["logger"].as_str()?.starts_with("http.log.access") {
        return None;
    }
    let request = &v["request"];
    let uri = request["uri"].as_str().unwrap_or("/");
    let path = uri.split(['?', '#']).next().unwrap_or("/");
    let client = request["client_ip"]
        .as_str()
        .or_else(|| request["remote_ip"].as_str())
        .unwrap_or_default();
    Some(AccessLine {
        at_ms: millis(v["ts"].as_f64().unwrap_or(0.0)),
        route: text(&v["route"]),
        host: bare_host(request["host"].as_str().unwrap_or_default()).to_owned(),
        method: text(&request["method"]),
        path: if path.is_empty() { "/" } else { path }.to_owned(),
        status: v["status"]
            .as_u64()
            .and_then(|s| u16::try_from(s).ok())
            .unwrap_or(0),
        bytes: v["size"].as_u64().unwrap_or(0),
        duration_ms: millis(v["duration"].as_f64().unwrap_or(0.0)),
        upstream: text(&v["upstream"]),
        client: client.to_owned(),
        referrer: request["headers"]["Referer"][0]
            .as_str()
            .map(referrer_host)
            .unwrap_or_default(),
        ua_family: request["headers"]["User-Agent"][0]
            .as_str()
            .map(ua_family)
            .unwrap_or_default()
            .to_owned(),
    })
}

/// `line` as a log batch line.
#[must_use]
pub fn log_line(line: &AccessLine) -> ever_one_node_proto::frame::LogLine {
    ever_one_node_proto::frame::LogLine {
        at_ms: line.at_ms,
        source: SOURCE.into(),
        stream: ever_one_node_proto::frame::Stream::Stdout,
        text: serde_json::to_string(line).unwrap_or_default(),
        workload: None,
    }
}

/// Listens on `path` until `cancel`, handing every access line to `sink`. Caddy connects to it
/// (and again after either side restarts).
///
/// # Errors
/// The socket could not be bound.
#[cfg(unix)]
pub async fn listen<F>(
    path: std::path::PathBuf,
    sink: F,
    cancel: tokio_util::sync::CancellationToken,
) -> std::io::Result<()>
where
    F: Fn(AccessLine) + Send + Sync + 'static,
{
    use tokio::io::AsyncBufReadExt as _;

    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    // A socket left by an earlier agent would refuse the bind.
    let _ = std::fs::remove_file(&path);
    let listener = tokio::net::UnixListener::bind(&path)?;
    let sink = std::sync::Arc::new(sink);
    loop {
        tokio::select! {
            () = cancel.cancelled() => return Ok(()),
            accepted = listener.accept() => {
                let Ok((stream, _)) = accepted else {
                    continue;
                };
                let sink = sink.clone();
                tokio::spawn(async move {
                    let mut lines = tokio::io::BufReader::new(stream).lines();
                    while let Ok(Some(line)) = lines.next_line().await {
                        if let Some(access) = parse(&line) {
                            sink(access);
                        }
                    }
                });
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{log_line, parse};

    /// A line as Caddy 2.11 writes it, with the fields the routes append.
    const CADDY: &str = r#"{"level":"info","ts":1763112000.25,"logger":"http.log.access.edge","msg":"handled request","request":{"remote_ip":"10.1.2.3","remote_port":"51000","client_ip":"203.0.113.9","proto":"HTTP/1.1","method":"GET","host":"web.test:18080","uri":"/a/b?token=secret#x","headers":{"Authorization":["REDACTED"],"Cookie":["REDACTED"]}},"bytes_read":0,"user_id":"","duration":0.0125,"size":42,"status":200,"resp_headers":{},"route":"res_a/http","upstream":"10.0.0.2:8080"}"#;

    /// The query string and every header stay on the node; the rest is kept (decision 3a).
    #[test]
    fn an_access_line_keeps_what_one_needs_and_drops_the_query() {
        let line = parse(CADDY).unwrap();
        assert_eq!(line.path, "/a/b");
        assert_eq!(line.host, "web.test");
        assert_eq!(line.route, "res_a/http");
        assert_eq!(line.upstream, "10.0.0.2:8080");
        assert_eq!(line.client, "203.0.113.9");
        assert_eq!((line.status, line.bytes, line.duration_ms), (200, 42, 12));
        assert_eq!(line.at_ms, 1_763_112_000_250);
        let shipped = log_line(&line);
        assert_eq!(shipped.source, "edge");
        assert!(!shipped.text.contains("secret"));
        assert!(!shipped.text.contains("REDACTED"), "no headers");
    }

    /// Only the referrer's host leaves the node: never its path, query or credentials.
    #[test]
    fn a_referrer_is_its_host_only() {
        let with = |referer: &str| {
            CADDY.replace(
                r#""Cookie":["REDACTED"]"#,
                &format!(r#""Cookie":["REDACTED"],"Referer":["{referer}"]"#),
            )
        };
        let line = parse(&with("https://u:p@News.Example.org:8443/a?q=secret")).unwrap();
        assert_eq!(line.referrer, "news.example.org");
        assert!(!log_line(&line).text.contains("secret"));
        assert_eq!(
            parse(&with("http://[2001:db8::1]:80/x")).unwrap().referrer,
            "[2001:db8::1]"
        );
        assert_eq!(parse(&with("not a url")).unwrap().referrer, "");
        assert_eq!(parse(CADDY).unwrap().referrer, "", "no header");
        assert!(!log_line(&parse(CADDY).unwrap()).text.contains("referrer"));
    }

    /// The client's family, never its `User-Agent`.
    #[test]
    fn a_user_agent_is_its_family_only() {
        use super::ua_family;
        let chrome = "Mozilla/5.0 (X11; Linux x86_64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/131.0.0.0 Safari/537.36";
        assert_eq!(ua_family(chrome), "Chrome");
        assert_eq!(ua_family(&format!("{chrome} Edg/131.0.0.0")), "Edge");
        assert_eq!(
            ua_family(
                "Mozilla/5.0 (Macintosh) AppleWebKit/605.1.15 (KHTML, like Gecko) Version/18.1 Safari/605.1.15"
            ),
            "Safari"
        );
        assert_eq!(
            ua_family("Mozilla/5.0 (X11; rv:133.0) Gecko/20100101 Firefox/133.0"),
            "Firefox"
        );
        assert_eq!(ua_family("Mozilla/5.0 (compatible; Googlebot/2.1)"), "bot");
        assert_eq!(ua_family("curl/8.11.0"), "curl");
        assert_eq!(ua_family("something"), "other");
        assert_eq!(ua_family(""), "");
        let line = parse(&CADDY.replace(
            r#""Cookie":["REDACTED"]"#,
            r#""Cookie":["REDACTED"],"User-Agent":["curl/8.11.0 secret-build"]"#,
        ))
        .unwrap();
        assert_eq!(line.ua_family, "curl");
        assert!(!log_line(&line).text.contains("secret-build"));
    }

    /// A sampled route ships its errors, its first 10 requests a second and one in ten of the
    /// rest; `full` ships every one, `off` none.
    #[test]
    fn a_sampled_route_ships_what_it_should() {
        use ever_one_edge_api::AccessLog;
        let mut sampler = super::Sampler::default();
        let mut line = parse(CADDY).unwrap();
        let mut kept = 0;
        for i in 0..110 {
            line.at_ms = 1_763_112_000_000 + i;
            line.status = if i == 50 { 503 } else { 200 };
            kept += u32::from(sampler.keep(&line, AccessLog::Sampled));
        }
        // 10 in full, 100 past them: 10 of them, and the error.
        assert_eq!(kept, 10 + 10 + 1);
        line.at_ms = 1_763_112_001_000;
        line.status = 200;
        assert!(sampler.keep(&line, AccessLog::Sampled), "a new second");
        assert!(sampler.keep(&line, AccessLog::Full));
        line.status = 500;
        assert!(!sampler.keep(&line, AccessLog::Off));
    }

    /// Lines of other loggers, and what is not JSON, are not access lines.
    #[test]
    fn other_lines_are_skipped() {
        assert!(
            parse(r#"{"level":"info","logger":"tls.obtain","msg":"certificate obtained"}"#)
                .is_none()
        );
        assert!(parse("not json").is_none());
    }
}
