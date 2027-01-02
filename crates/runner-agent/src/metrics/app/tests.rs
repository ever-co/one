use std::collections::BTreeMap;
use std::fmt::Write as _;

use ever_one_node_proto::runtime::{LABEL_METRICS, MetricsEndpoint};

use super::{DROPPED, MAX_SERIES, Scraper, parse, read, series_name};
use crate::metrics::Target;

/// A scrape fixture: comments, a histogram, escapes, a timestamp, non-finite and broken lines.
const FIXTURE: &str = r#"# HELP http_requests_total The requests.
# TYPE http_requests_total counter
http_requests_total{method="GET",code="200"} 1027 1395066363000
http_requests_total{method="POST",code="500"} 3
process:open_fds 12
weird_label{path="C:\\dir\"q\"",msg="a\nb"} 1.5e3
rpc_duration_seconds_bucket{le="+Inf"} 2693
rpc_duration_seconds_sum 1.7560473e+07
temperature NaN
pressure +Inf
broken{unterminated="x 1

"#;

#[test]
fn the_text_format_parses() {
    let lines = parse(FIXTURE);
    let names: Vec<&str> = lines.iter().map(|(n, _, _)| n.as_str()).collect();
    assert_eq!(
        names,
        [
            "http_requests_total",
            "http_requests_total",
            "process:open_fds",
            "weird_label",
            "rpc_duration_seconds_bucket",
            "rpc_duration_seconds_sum",
        ],
        "comments, non-finite values and broken lines are left out"
    );
    assert_eq!(lines[0].1["method"], "GET");
    assert!(
        (lines[0].2 - 1027.0).abs() < 1e-9,
        "the timestamp is not the value"
    );
    assert_eq!(lines[3].1["path"], r#"C:\dir"q""#);
    assert_eq!(lines[3].1["msg"], "a\nb");
    assert!((lines[3].2 - 1500.0).abs() < 1e-9);
    assert_eq!(lines[4].1["le"], "+Inf");
}

#[test]
fn a_name_is_prefixed_and_lowered() {
    assert_eq!(
        series_name("http_requests_total").as_deref(),
        Some("app_http_requests_total")
    );
    assert_eq!(
        series_name("process:open_fds").as_deref(),
        Some("app_process_open_fds")
    );
    assert_eq!(series_name("Go_GC").as_deref(), Some("app_go_gc"));
    assert_eq!(series_name("bad-name"), None);
    assert_eq!(series_name(""), None);
}

fn target(id: &str) -> Target {
    Target {
        id: id.into(),
        labels: BTreeMap::from([
            ("scope".to_owned(), "env_1/res_1".to_owned()),
            ("process".to_owned(), "web".to_owned()),
            ("replica".to_owned(), "0".to_owned()),
        ]),
        metrics: Some((
            "ever-env_1".into(),
            MetricsEndpoint {
                port: 9100,
                path: "/metrics".into(),
            },
        )),
    }
}

#[test]
fn a_replicas_series_carry_its_labels_and_its_own() {
    let mut scraper = Scraper::default();
    let text = "jobs{queue=\"mail\",process=\"theirs\",resource=\"res_other\"} 4\n";
    let (points, dropped) = scraper.points(&target("c1"), text, 30_000);
    assert_eq!(dropped, 0);
    let p = &points[0];
    assert_eq!((p.name.as_str(), p.subject.as_str()), ("app_jobs", "c1"));
    assert_eq!(p.labels["scope"], "env_1/res_1");
    assert_eq!(p.labels["process"], "web", "One's own label wins");
    assert_eq!(p.labels["exported_process"], "theirs");
    assert_eq!(p.labels["exported_resource"], "res_other");
    assert!(!p.labels.contains_key("resource"));
    assert_eq!(p.labels["queue"], "mail");
    assert!(p.minute.is_none(), "a reading, aggregated by the ring");
}

#[test]
fn a_replica_keeps_its_first_two_hundred_series() {
    let mut scraper = Scraper::default();
    let lines = |from: usize, to: usize| {
        (from..to).fold(String::new(), |mut out, n| {
            let _ = writeln!(out, "s_{n} 1");
            out
        })
    };
    let (points, dropped) = scraper.points(&target("c1"), &lines(0, 250), 30_000);
    assert_eq!((points.len(), dropped), (MAX_SERIES, 50));
    // The next reading shows the newer series first: the kept ones stay, the new ones go.
    let (points, dropped) =
        scraper.points(&target("c1"), &(lines(200, 260) + &lines(0, 200)), 60_000);
    assert_eq!((points.len(), dropped), (MAX_SERIES, 60));
    assert!(points.iter().all(|p| {
        let n: usize = p.name["app_s_".len()..].parse().unwrap();
        n < 200
    }));
    // Another replica has its own two hundred.
    let (points, _) = scraper.points(&target("c2"), &lines(300, 310), 60_000);
    assert_eq!(points.len(), 10);
    // A series with too many labels of its own, or a name the catalogue refuses, is dropped.
    let many = (0..11).fold(String::new(), |mut out, n| {
        let _ = write!(out, "l{n}=\"v\",");
        out
    });
    let (points, dropped) = scraper.points(&target("c3"), &format!("wide{{{many}}} 1\n"), 0);
    assert_eq!((points.len(), dropped), (0, 1));
}

#[test]
fn drops_are_reported_once_an_hour_per_replica() {
    let mut scraper = Scraper::default();
    let t = target("c1");
    assert!(scraper.report(&t, 0, 0).is_none(), "nothing dropped");
    let event = scraper.report(&t, 7, 1_000).expect("a report");
    assert_eq!(event.kind, DROPPED);
    assert_eq!(event.data["dropped"], 7);
    assert_eq!(event.data["kept"], MAX_SERIES);
    assert_eq!(event.data["scope"], "env_1/res_1");
    assert_eq!(event.data["process"], "web");
    assert!(scraper.report(&t, 7, 1_000 + 3_599_000).is_none());
    assert!(scraper.report(&t, 7, 1_000 + 3_600_000).is_some());
    assert!(scraper.report(&target("c2"), 1, 1_000).is_some());
}

#[test]
fn the_label_names_the_network_and_the_endpoint() {
    let endpoint = MetricsEndpoint {
        port: 9100,
        path: "/m:x".into(),
    };
    let label = endpoint.label("ever-env_1");
    assert_eq!(label, "ever-env_1:9100/m:x");
    assert_eq!(
        MetricsEndpoint::parse_label(&label),
        Some(("ever-env_1".to_owned(), endpoint))
    );
    for bad in [
        "", "net", "net:", ":9100/m", "net:0/m", "net:x/m", "net:9100",
    ] {
        assert_eq!(MetricsEndpoint::parse_label(bad), None, "{bad}");
    }
    let mut c = crate::engine::Container {
        id: "c1".into(),
        name: "n".into(),
        labels: BTreeMap::from([
            ("ever.managed".to_owned(), "true".to_owned()),
            ("ever.environment".to_owned(), "env_1".to_owned()),
            ("ever.resource".to_owned(), "res_1".to_owned()),
        ]),
        state: "running".into(),
        exit_code: None,
        image: "i".into(),
        networks: Vec::new(),
    };
    assert_eq!(crate::metrics::target_of(&c).unwrap().metrics, None);
    c.labels.insert(LABEL_METRICS.to_owned(), label);
    assert_eq!(
        crate::metrics::target_of(&c)
            .unwrap()
            .metrics
            .unwrap()
            .1
            .port,
        9100
    );
}

/// Answers each connection with `status` and `body`, once per connection.
async fn server(status: &'static str, body: String) -> String {
    server_with(status, "", body).await
}

/// [`server`] with `extra`, header lines that each end in `\r\n`.
async fn server_with(status: &'static str, extra: &str, body: String) -> String {
    use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let extra = extra.to_owned();
    tokio::spawn(async move {
        while let Ok((mut stream, _)) = listener.accept().await {
            let body = body.clone();
            let extra = extra.clone();
            tokio::spawn(async move {
                let mut ask = [0u8; 1024];
                let _ = stream.read(&mut ask).await;
                let head = format!(
                    "HTTP/1.1 {status}\r\n{extra}content-type: text/plain\r\ncontent-length: {}\r\nconnection: close\r\n\r\n",
                    body.len()
                );
                let _ = stream.write_all(head.as_bytes()).await;
                let _ = stream.write_all(body.as_bytes()).await;
            });
        }
    });
    port.to_string()
}

#[tokio::test]
async fn a_replica_is_read_over_http() {
    let client = super::client().unwrap();
    let endpoint = |port: &str| MetricsEndpoint {
        port: port.parse().unwrap(),
        path: "/metrics".into(),
    };
    let port = server("200 OK", FIXTURE.to_owned()).await;
    let text = read(&client, "127.0.0.1", &endpoint(&port)).await.unwrap();
    assert_eq!(parse(&text).len(), 6);
    let port = server("503 Service Unavailable", String::new()).await;
    let why = read(&client, "127.0.0.1", &endpoint(&port))
        .await
        .unwrap_err();
    assert!(why.contains("503"), "{why}");
    let port = server("200 OK", "x".repeat(super::MAX_BODY + 1)).await;
    let why = read(&client, "127.0.0.1", &endpoint(&port))
        .await
        .unwrap_err();
    assert!(why.contains("over"), "{why}");
    // A replica that redirects elsewhere (here, to one whose series would parse) is not
    // followed: its answer is the redirect, an error status.
    let other = server("200 OK", FIXTURE.to_owned()).await;
    let location = format!("location: http://127.0.0.1:{other}/metrics\r\n");
    let port = server_with("302 Found", &location, String::new()).await;
    let why = read(&client, "127.0.0.1", &endpoint(&port))
        .await
        .unwrap_err();
    assert!(why.contains("302"), "{why}");
}
