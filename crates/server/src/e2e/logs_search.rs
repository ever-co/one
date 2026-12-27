//! Spec 037 / H16 (A-H16-6 on the operators): searching a project's stored hosting lines. Every
//! operator of the grammar narrows to the lines it names; pages are keyset by `(ts, id)` with no
//! line twice; the histogram counts what the page reads; a bad query is refused.

use axum::http::{Method, StatusCode};
use ever_one_logs_api::{Hosting, Level, LogEntry, LogSinks, Provenance, Source, Stream};
use ever_one_project_registry_api::ProjectDirectory;
use serde_json::{Value, json};
use time::{Duration, OffsetDateTime};

use super::{App, app_with, logs_project};

/// A line of `resource`'s `process`/`replica`.
struct Line {
    resource: &'static str,
    process: &'static str,
    level: Level,
    stream: Stream,
    message: &'static str,
    route: &'static str,
    status: Option<&'static str>,
}

fn entry(line: &Line, ago_s: i64) -> LogEntry {
    LogEntry {
        id: None,
        request_id: String::new(),
        route: line.route.to_owned(),
        tier: String::new(),
        cache_hit: false,
        provenance: Provenance::default(),
        timestamp: OffsetDateTime::now_utc() - Duration::seconds(ago_s),
        level: line.level,
        source: if line.status.is_some() {
            Source::Request
        } else {
            Source::Runtime
        },
        deployment_id: None,
        env: None,
        message: Some(line.message.to_owned()),
        attributes: line
            .status
            .map(|s| [("status".to_owned(), json!(s))].into_iter().collect()),
        replay: None,
        degradation: None,
        hosting: Hosting {
            resource_id: Some(line.resource.to_owned()),
            process_key: Some(line.process.to_owned()),
            release_id: Some(format!("rel_{}", line.resource)),
            target_id: Some("tgt_1".into()),
            node_id: Some(format!("srv_{}", line.resource)),
            stream: Some(line.stream),
        },
    }
}

async fn write(app: &App, project_id: &str, entries: Vec<LogEntry>) {
    let resources = app.assembled.composition.host.resources();
    let project = resources
        .get::<ProjectDirectory>()
        .unwrap()
        .by_id(project_id)
        .await
        .unwrap();
    resources
        .get::<LogSinks>()
        .unwrap()
        .write(project.workspace, &project, entries)
        .await
        .unwrap();
}

fn messages(page: &Value) -> Vec<String> {
    page["items"]
        .as_array()
        .unwrap()
        .iter()
        .map(|i| i["message"].as_str().unwrap().to_owned())
        .collect()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn every_search_operator_narrows_and_pages_never_repeat_a_line() {
    let Some(app) = app_with(
        "http://localhost:8970",
        json!({ "logs": { "retain_hosting_bodies": true } }),
    )
    .await
    else {
        return;
    };
    let (mut alice, slug, project) = logs_project(&app, "search").await;
    let line = |resource, process, level, stream, message| Line {
        resource,
        process,
        level,
        stream,
        message,
        route: "",
        status: None,
    };
    let lines = [
        line(
            "a",
            "web/0",
            Level::Info,
            Stream::Stdout,
            "listening on 8080",
        ),
        line(
            "a",
            "web/1",
            Level::Warn,
            Stream::Stderr,
            "request timeout after 30s",
        ),
        line(
            "a",
            "worker/0",
            Level::Error,
            Stream::Stderr,
            "connection reset by peer",
        ),
        line("b", "web/0", Level::Info, Stream::Stdout, "GET /health 200"),
        line(
            "b",
            "web/0",
            Level::Error,
            Stream::Stderr,
            "timeouts piling up",
        ),
        Line {
            route: "/api/orders",
            status: Some("503"),
            ..line(
                "b",
                "web/0",
                Level::Warn,
                Stream::Stdout,
                "upstream unavailable",
            )
        },
    ];
    let entries = lines
        .iter()
        .enumerate()
        .map(|(n, l)| entry(l, 60 - i64::try_from(n).unwrap()))
        .collect();
    write(&app, &project, entries).await;

    let mut search = async |q: &str| {
        let path = format!(
            "/v1/logs/lines?project={slug}&q={}",
            q.replace(' ', "%20")
                .replace('"', "%22")
                .replace('/', "%2F")
                .replace('*', "%2A")
                .replace('>', "%3E")
                .replace('=', "%3D")
        );
        let (status, page) = alice.call(Method::GET, &path, None).await;
        assert_eq!(status, StatusCode::OK, "{q}: {page}");
        let mut found = messages(&page);
        found.sort();
        found
    };
    let sorted = |v: &[&str]| {
        let mut v: Vec<String> = v.iter().map(|s| (*s).to_owned()).collect();
        v.sort();
        v
    };
    assert_eq!(
        search("timeout").await,
        sorted(&["request timeout after 30s", "timeouts piling up"]),
        "words match by prefix"
    );
    assert_eq!(
        search("\"connection reset\"").await,
        sorted(&["connection reset by peer"])
    );
    assert_eq!(
        search("timeout -piling").await,
        sorted(&["request timeout after 30s"])
    );
    assert_eq!(search("level>=error").await.len(), 2);
    assert_eq!(search("level:warn").await.len(), 2);
    assert_eq!(search("process:web").await.len(), 5);
    assert_eq!(
        search("process:web replica:1").await,
        sorted(&["request timeout after 30s"])
    );
    assert_eq!(search("replica:0").await.len(), 5);
    assert_eq!(search("stream:stderr").await.len(), 3);
    assert_eq!(search("release:rel_a").await.len(), 3);
    assert_eq!(search("node:srv_b").await.len(), 3);
    assert_eq!(
        search("source:request").await,
        sorted(&["upstream unavailable"])
    );
    assert_eq!(
        search("status:5xx").await,
        sorted(&["upstream unavailable"])
    );
    assert_eq!(search("status:404").await.len(), 0);
    assert_eq!(
        search("path:/api/*").await,
        sorted(&["upstream unavailable"])
    );
    assert_eq!(search("").await.len(), 6, "no query: every line (control)");

    // Pages of two, newest first, each line once.
    let mut seen = Vec::new();
    let mut cursor: Option<String> = None;
    for _ in 0..4 {
        let path = match &cursor {
            Some(c) => format!("/v1/logs/lines?project={slug}&limit=2&cursor={c}"),
            None => format!("/v1/logs/lines?project={slug}&limit=2"),
        };
        let (status, page) = alice.call(Method::GET, &path, None).await;
        assert_eq!(status, StatusCode::OK, "{page}");
        seen.extend(messages(&page));
        cursor = page["next_cursor"].as_str().map(str::to_owned);
        if cursor.is_none() {
            break;
        }
    }
    assert_eq!(seen.len(), 6, "{seen:?}");
    assert_eq!(seen[0], "upstream unavailable", "newest first");
    let mut unique = seen.clone();
    unique.sort();
    unique.dedup();
    assert_eq!(unique.len(), 6, "no line twice");

    // The histogram counts the same lines.
    let (status, histogram) = alice
        .call(
            Method::GET,
            &format!("/v1/logs/lines/histogram?project={slug}&interval=1m"),
            None,
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{histogram}");
    let buckets = histogram["buckets"].as_array().unwrap();
    let total: i64 = buckets.iter().map(|b| b["lines"].as_i64().unwrap()).sum();
    let problems: i64 = buckets
        .iter()
        .map(|b| b["problems"].as_i64().unwrap())
        .sum();
    assert_eq!((total, problems), (6, 4), "{histogram}");

    // The export holds the stored lines, oldest first, in either format.
    let (status, headers, body) = alice
        .call_raw(
            Method::GET,
            &format!("/v1/logs/export?project={slug}&format=ndjson"),
            None,
        )
        .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(headers["content-type"], "application/x-ndjson");
    let exported: Vec<String> = String::from_utf8(body)
        .unwrap()
        .lines()
        .map(|l| {
            serde_json::from_str::<Value>(l).unwrap()["message"]
                .as_str()
                .unwrap()
                .to_owned()
        })
        .collect();
    let mut oldest_first = seen.clone();
    oldest_first.reverse();
    assert_eq!(
        exported, oldest_first,
        "the download equals the stored lines"
    );
    let (_, _, text) = alice
        .call_raw(
            Method::GET,
            &format!("/v1/logs/export?project={slug}&format=text&q=timeout"),
            None,
        )
        .await;
    let text = String::from_utf8(text).unwrap();
    assert_eq!(text.lines().count(), 2, "{text}");
    assert!(text.lines().all(|l| l.contains(" web/")), "{text}");

    // A bad query is refused, not guessed.
    for q in ["colour%3Ared", "level%3E%3Dloud", "%22open"] {
        let (status, _) = alice
            .call(
                Method::GET,
                &format!("/v1/logs/lines?project={slug}&q={q}"),
                None,
            )
            .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{q}");
    }
}
