//! An uptime check's definition (spec 037 / H16 decisions 29-30): its kind and what the kind
//! reads, where it runs (its vantage points), its timing, and its row.
//!
//! The kinds that reach something (`http`, `tcp`, `tls`, `dns`) are `crates/outbound::probe`'s,
//! shared with the nodes' `probe.run`; this module adds the `heartbeat`. Where a check may reach
//! depends on its vantage points: with One (`one`) among them, public addresses only (`localhost`
//! on a loopback installation); from nodes only, the workspace's own network, but never a
//! link-local or metadata address.
//!
//! - `http`: an URL, `GET`, `HEAD` or `POST`, headers (sealed, never shown again, sent from One
//!   only), the statuses that pass (`200-399` unless set), and text the first MiB of the answer
//!   must or must not hold. At most 5 redirects, each checked like the first URL.
//! - `tcp`: a host and port that accept a connection.
//! - `tls`: a host and port (443) whose certificate chain is valid and not expired; within 14 days
//!   of its end the run passes with a warning.
//! - `dns`: a name that resolves (A/AAAA), optionally to one of the expected addresses.
//! - `heartbeat`: calls to `POST /v1/observe/heartbeat/{token}`; down when none came within the
//!   interval (plus the timeout). It runs at One only.

use std::collections::BTreeMap;

pub use ever_one_outbound::probe::{Dns, Http, Method, Reach, Target, Tcp, Tls, statuses};
use serde_json::Value;
use sqlx::Row;
use time::OffsetDateTime;

/// The most checks a workspace keeps (the largest plan's quota until H24 sets them per plan).
pub const MAX_CHECKS: i64 = 1_000;
/// The shortest and longest interval, in seconds.
pub const INTERVALS: std::ops::RangeInclusive<u32> = 30..=3_600;
/// The longest timeout, in seconds.
pub const MAX_TIMEOUT_S: u32 = 30;
/// The most failed runs in a row a check waits for before it is down.
pub const MAX_THRESHOLD: u32 = 10;
/// The most headers an http check sends.
pub const MAX_HEADERS: usize = 20;
/// The most vantage points a check runs at.
pub const MAX_VANTAGES: usize = 5;

/// The vantage point of One's probe role.
pub const ONE: &str = "one";

/// A check's kind and what it reads.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Kind {
    /// Something a probe reaches (`http`, `tcp`, `tls`, `dns`).
    Probe(Target),
    /// Calls to the check's heartbeat address.
    Heartbeat,
}

impl Kind {
    /// The kind's name.
    #[must_use]
    pub const fn name(&self) -> &'static str {
        match self {
            Self::Probe(Target::Http(_)) => "http",
            Self::Probe(Target::Tcp(_)) => "tcp",
            Self::Probe(Target::Tls(_)) => "tls",
            Self::Probe(Target::Dns(_)) => "dns",
            Self::Heartbeat => "heartbeat",
        }
    }

    /// What it reads, as stored.
    #[must_use]
    pub fn config(&self) -> Value {
        match self {
            Self::Probe(t) => serde_json::to_value(t)
                .ok()
                .and_then(|v| v.get("config").cloned())
                .unwrap_or_default(),
            Self::Heartbeat => Value::Object(serde_json::Map::new()),
        }
    }

    /// What it is pointed at, for a list: the URL, `host:port`, the name, or `heartbeat`.
    #[must_use]
    pub fn target(&self) -> String {
        match self {
            Self::Probe(Target::Http(c)) => c.url.clone(),
            Self::Probe(Target::Tcp(Tcp { host, port }) | Target::Tls(Tls { host, port })) => {
                format!("{host}:{port}")
            }
            Self::Probe(Target::Dns(c)) => c.name.clone(),
            Self::Heartbeat => "heartbeat".into(),
        }
    }

    /// Whether it is an http check.
    #[must_use]
    pub const fn is_http(&self) -> bool {
        matches!(self, Self::Probe(Target::Http(_)))
    }

    /// The kind `kind` reading `config`, checked for `reach`.
    ///
    /// # Errors
    /// What is wrong with it, for the caller.
    pub fn parse(kind: &str, config: Value, reach: Reach) -> Result<Self, String> {
        if kind == "heartbeat" {
            if config.as_object().is_some_and(|o| !o.is_empty()) {
                return Err("a heartbeat check reads nothing: its config is `{}`".into());
            }
            return Ok(Self::Heartbeat);
        }
        if !matches!(kind, "http" | "tcp" | "tls" | "dns") {
            return Err(format!("no check kind {kind:?}"));
        }
        let mut wire = serde_json::json!({ "kind": kind });
        wire["config"] = config;
        let target: Target = serde_json::from_value(wire).map_err(|e| e.to_string())?;
        ever_one_outbound::probe::check(&target, reach)?;
        Ok(Self::Probe(target))
    }
}

/// Where checks at `vantages` may reach: public addresses when One is among them, the
/// workspace's own network from nodes only.
#[must_use]
pub fn reach_of(vantages: &[String], loopback: bool) -> Reach {
    if vantages.iter().any(|v| v == ONE) {
        Reach::Public { loopback }
    } else {
        Reach::Private
    }
}

/// What is wrong with a check's vantage points (before the nodes are looked up): 1 to
/// [`MAX_VANTAGES`] of `one` and node target ids, each once.
///
/// # Errors
/// What is wrong with them.
pub fn check_vantages(vantages: &[String]) -> Result<(), String> {
    if vantages.is_empty() || vantages.len() > MAX_VANTAGES {
        return Err(format!(
            "a check runs at 1 to {MAX_VANTAGES} vantage points"
        ));
    }
    let mut seen: Vec<&String> = vantages.iter().collect();
    seen.sort();
    seen.dedup();
    if seen.len() != vantages.len() {
        return Err("a vantage point is named twice".into());
    }
    for v in vantages {
        let node = v.starts_with("tgt_")
            && v.len() <= 64
            && v.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_');
        if v != ONE && !node {
            return Err(format!(
                "{v:?} is not a vantage point: `one` or a node target's id"
            ));
        }
    }
    Ok(())
}

/// A check as it runs.
#[derive(Debug, Clone)]
pub struct Check {
    /// Its id.
    pub id: String,
    /// Its workspace.
    pub workspace: String,
    /// Its project, when it has one.
    pub project: Option<String>,
    /// Its resource, when it has one.
    pub resource: Option<String>,
    /// Its name.
    pub name: String,
    /// What it reads.
    pub kind: Kind,
    /// Its sealed headers.
    pub sealed: Option<String>,
    /// How often it runs.
    pub interval_s: u32,
    /// How long a run waits.
    pub timeout_s: u32,
    /// The failed runs in a row before it is down.
    pub failure_threshold: u32,
    /// Where it runs: `one` and node target ids.
    pub vantages: Vec<String>,
    /// `unknown`, `up` or `down`.
    pub state: String,
    /// Failed runs in a row so far.
    pub failures: u32,
    /// The last heartbeat.
    pub last_beat_at: Option<OffsetDateTime>,
    /// When it was made.
    pub created_at: OffsetDateTime,
    /// Made by the sweep of production routes.
    pub auto: bool,
}

fn seconds(r: &sqlx::postgres::PgRow, c: &str) -> Result<u32, String> {
    r.try_get::<i32, _>(c)
        .map(|v| u32::try_from(v.max(0)).unwrap_or(0))
        .map_err(|e| e.to_string())
}

impl Check {
    /// The check of a stored row; `loopback` says whether One reaches `localhost`. `None` (with a
    /// warning) for one that no longer reads.
    #[must_use]
    pub fn from_row(r: &sqlx::postgres::PgRow, loopback: bool) -> Option<Self> {
        let id: String = r.try_get("id").ok()?;
        let read = || -> Result<Self, String> {
            let text = |c: &str| r.try_get::<String, _>(c).map_err(|e| e.to_string());
            let opt = |c: &str| r.try_get::<Option<String>, _>(c).map_err(|e| e.to_string());
            let vantages: Vec<String> = serde_json::from_value(
                r.try_get::<Value, _>("vantages")
                    .map_err(|e| e.to_string())?,
            )
            .map_err(|e| e.to_string())?;
            Ok(Self {
                id: id.clone(),
                workspace: text("workspace_id")?,
                project: opt("project_id")?,
                resource: opt("resource_id")?,
                name: text("name")?,
                kind: Kind::parse(
                    &text("kind")?,
                    r.try_get::<Value, _>("config").map_err(|e| e.to_string())?,
                    reach_of(&vantages, loopback),
                )?,
                sealed: opt("secret_sealed")?,
                interval_s: seconds(r, "interval_s")?,
                timeout_s: seconds(r, "timeout_s")?,
                failure_threshold: seconds(r, "failure_threshold")?,
                vantages,
                state: text("state")?,
                failures: seconds(r, "failures")?,
                last_beat_at: r.try_get("last_beat_at").map_err(|e| e.to_string())?,
                created_at: r.try_get("created_at").map_err(|e| e.to_string())?,
                auto: r.try_get("auto").map_err(|e| e.to_string())?,
            })
        };
        read()
            .inspect_err(
                |e| tracing::warn!(check = %id, error = %e, "an uptime check does not read"),
            )
            .ok()
    }
}

/// An http check's headers: names of letters, digits and `-`, values of visible text, at most
/// [`MAX_HEADERS`]; `Host`, `Content-Length` and the hop-by-hop ones are One's.
///
/// # Errors
/// What is wrong with them.
pub fn check_headers(headers: &BTreeMap<String, String>) -> Result<(), String> {
    const RESERVED: [&str; 6] = [
        "host",
        "content-length",
        "connection",
        "transfer-encoding",
        "upgrade",
        "te",
    ];
    if headers.len() > MAX_HEADERS {
        return Err(format!("at most {MAX_HEADERS} headers"));
    }
    for (name, value) in headers {
        let lower = name.to_ascii_lowercase();
        if name.is_empty()
            || name.len() > 64
            || !name.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')
            || RESERVED.contains(&lower.as_str())
        {
            return Err(format!("{name:?} is not a header a check may send"));
        }
        if value.len() > 4_096 || value.bytes().any(|b| b < 0x20 || b == 0x7f) {
            return Err(format!("the value of {name:?} is not header text"));
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::{Kind, Reach, check_headers, check_vantages, reach_of};

    const ONE: Reach = Reach::Public { loopback: false };

    #[test]
    fn a_check_reads_only_what_its_kind_reads_and_reaches_what_its_vantages_may() {
        let http =
            Kind::parse("http", json!({ "url": "https://shop.example/health" }), ONE).unwrap();
        assert_eq!(http.name(), "http");
        assert_eq!(http.config()["expect"], "200-399");
        assert_eq!(http.target(), "https://shop.example/health");
        for (kind, config, why) in [
            ("http", json!({ "url": "https://10.0.0.5/" }), "url"),
            (
                "tcp",
                json!({ "host": "192.168.1.4", "port": 22 }),
                "public",
            ),
            ("heartbeat", json!({ "x": 1 }), "reads nothing"),
            ("ping", json!({}), "no check kind"),
            ("tcp", json!({ "host": "a.example" }), "missing field"),
        ] {
            let e = Kind::parse(kind, config, ONE).unwrap_err();
            assert!(e.contains(why), "{kind}: {e}");
        }
        // From nodes only: the workspace's own network.
        assert!(
            Kind::parse(
                "tcp",
                json!({ "host": "192.168.1.4", "port": 22 }),
                Reach::Private
            )
            .is_ok()
        );
        assert_eq!(
            Kind::parse("tls", json!({ "host": "a.example" }), ONE)
                .unwrap()
                .target(),
            "a.example:443"
        );
        assert_eq!(
            reach_of(&["one".into(), "tgt_a".into()], true),
            Reach::Public { loopback: true }
        );
        assert_eq!(reach_of(&["tgt_a".into()], true), Reach::Private);
    }

    #[test]
    fn vantages_and_headers_are_checked() {
        assert!(check_vantages(&["one".into(), "tgt_01abc".into()]).is_ok());
        for bad in [
            vec![],
            vec!["one".to_owned(), "one".to_owned()],
            vec!["srv_1".to_owned()],
            (0..6).map(|i| format!("tgt_{i}")).collect(),
        ] {
            assert!(check_vantages(&bad).is_err(), "{bad:?}");
        }
        let ok = [("Authorization".to_owned(), "Bearer x".to_owned())].into();
        assert!(check_headers(&ok).is_ok());
        for (name, value) in [("Host", "x"), ("X Y", "x"), ("X-A", "a\nb")] {
            let bad = [(name.to_owned(), value.to_owned())].into();
            assert!(check_headers(&bad).is_err(), "{name}");
        }
    }
}
