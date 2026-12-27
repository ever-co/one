//! `ever-one-logs-api` — the log record every surface shares (rules R78, R79, R106).
//!
//! [`LogEntry`] is framework 050's `LogEntry` (`RenderTrace` + `level`, `source`, `deploymentId`,
//! provenance), serialised the way the framework does (camelCase), so the page, the live tail and
//! `0 logs --json` read one shape. Runtimes and builds write through the [`LogSinks`] slot the
//! `logs` plugin fills, so `hosting` and runners never depend on that plugin.
//!
//! A record from a hosted workload (spec 037 / H16 decision 1) also says where it ran:
//! [`Hosting`] (`resourceId`, `processKey`, `releaseId`, `targetId`, `nodeId`, `stream`). Every
//! field is optional and absent from the wire when unset, so a Zero record reads and writes back
//! byte for byte as before (a golden test holds this).
//!
//! [`address`]: how a workspace's `request` records keep the client's address (spec 037 / H16
//! decision 21), read through the [`address::ClientAddresses`] slot.
//!
//! [`count`]: counting a workspace's stored lines for another plugin (an alert's `log` rule,
//! spec 037 / H16 decision 25), through the [`count::LogCounts`] slot.

#![cfg_attr(
    test,
    allow(
        clippy::unwrap_used,
        clippy::expect_used,
        clippy::panic,
        reason = "assertions in tests are the point; a failed expect IS the test failing"
    )
)]

/// Log drains (spec 037 / H16 decision 11).
pub mod address;
pub mod count;
pub mod drain;

use std::collections::BTreeMap;
use std::sync::{Arc, PoisonError};

use async_trait::async_trait;
use ever_one_core::{OneError, WorkspaceId};
use ever_one_project_registry_api::ProjectRef;
use serde::{Deserialize, Deserializer, Serialize};
use serde_json::Value;
use time::OffsetDateTime;

/// Severity, lowest first (a query's level is a minimum).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Level {
    /// Debug.
    Debug,
    /// Info.
    Info,
    /// Warning.
    Warn,
    /// Error.
    Error,
}

impl Level {
    /// The wire name.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Debug => "debug",
            Self::Info => "info",
            Self::Warn => "warn",
            Self::Error => "error",
        }
    }

    /// Parses a wire name.
    #[must_use]
    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "debug" => Some(Self::Debug),
            "info" => Some(Self::Info),
            "warn" | "warning" => Some(Self::Warn),
            "error" => Some(Self::Error),
            _ => None,
        }
    }

    /// A number that orders levels in SQL.
    #[must_use]
    pub const fn rank(self) -> i16 {
        match self {
            Self::Debug => 10,
            Self::Info => 20,
            Self::Warn => 30,
            Self::Error => 40,
        }
    }
}

/// Where a record came from.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Source {
    /// A request the runtime served.
    Request,
    /// A build or re-bake.
    Build,
    /// The runtime itself.
    Runtime,
    /// The console (never persisted, R79).
    Console,
    /// The platform.
    System,
}

impl Source {
    /// The wire name.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Request => "request",
            Self::Build => "build",
            Self::Runtime => "runtime",
            Self::Console => "console",
            Self::System => "system",
        }
    }

    /// Parses a wire name.
    #[must_use]
    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "request" => Some(Self::Request),
            "build" => Some(Self::Build),
            "runtime" => Some(Self::Runtime),
            "console" => Some(Self::Console),
            "system" => Some(Self::System),
            _ => None,
        }
    }

    /// R79: whether a message body from this source may ever be stored.
    #[must_use]
    pub const fn may_keep_body(self) -> bool {
        matches!(
            self,
            Self::Request | Self::Build | Self::Runtime | Self::System
        )
    }
}

/// What produced a render (Zero `RenderTrace.provenance`).
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Provenance {
    /// Model.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    /// Model version.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub version: Option<String>,
    /// Seed (a number or a string, as the framework wrote it).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub seed: Option<Value>,
    /// Data version.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub data_version: Option<String>,
}

/// One record.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LogEntry {
    /// The platform's id (absent on ingest).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub id: Option<String>,
    /// Request id.
    #[serde(default)]
    pub request_id: String,
    /// Route.
    #[serde(default)]
    pub route: String,
    /// `static`, `cached`, `template-fill`, `synthesis` (or empty for non-request records).
    #[serde(default)]
    pub tier: String,
    /// Whether the cache answered.
    #[serde(default)]
    pub cache_hit: bool,
    /// What produced it.
    #[serde(default)]
    pub provenance: Provenance,
    /// When.
    #[serde(with = "time::serde::rfc3339")]
    pub timestamp: OffsetDateTime,
    /// Severity.
    pub level: Level,
    /// Origin.
    pub source: Source,
    /// The deployment that served it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub deployment_id: Option<String>,
    /// The environment.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub env: Option<String>,
    /// The message (kept only under R79's rules).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub message: Option<String>,
    /// Extra facts.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub attributes: Option<BTreeMap<String, Value>>,
    /// Replay keys (Zero `ProvenanceKeys`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub replay: Option<Value>,
    /// How the request was served below its normal path; `None` when clean, never empty. Normalised
    /// as it is read ([`normalize_degradation_value`]): a malformed value is dropped, never a
    /// reason to refuse the record.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "lenient_degradation"
    )]
    pub degradation: Option<Vec<Degradation>>,
    /// Where a hosted workload's record ran (spec 037 / H16); empty for a Zero record.
    #[serde(flatten, default)]
    pub hosting: Hosting,
}

/// Which stream a hosted process wrote a line to.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Stream {
    /// Standard output.
    Stdout,
    /// Standard error.
    Stderr,
}

impl Stream {
    /// The wire name.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Stdout => "stdout",
            Self::Stderr => "stderr",
        }
    }
}

/// Where a hosted workload's record ran (spec 037 / H16 decision 1). Every field is optional and
/// left out of the wire when unset.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Hosting {
    /// The resource (`res_…`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resource_id: Option<String>,
    /// The process and replica (`web/0`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub process_key: Option<String>,
    /// The release it ran (`rel_…`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub release_id: Option<String>,
    /// The compute target (`tgt_…`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target_id: Option<String>,
    /// The node (`srv_…`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub node_id: Option<String>,
    /// The stream a process wrote it to.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stream: Option<Stream>,
}

impl Hosting {
    /// Whether nothing is set (a Zero record's).
    #[must_use]
    pub fn is_empty(&self) -> bool {
        *self == Self::default()
    }
}

// ── degradation ─────────────────────────────────────────────────────────────

/// The kinds the framework's runtime signals today. The set is open: an unknown kind that passes
/// [`is_degradation_kind`] is kept and shown verbatim.
pub const DEGRADATION_KINDS: &[&str] = &[
    "safe-template",
    "claims-stripped",
    "heal-fallback",
    "skeleton",
    "offline-agent",
];

/// The longest `detail` stored, in characters (Zero's `MAX_DEGRADATION_DETAIL`). A sink cuts to
/// it only after judging the whole text (R79), as Zero's sink cuts only after masking; the
/// normaliser keeps a detail whole.
pub const MAX_DEGRADATION_DETAIL: usize = 200;

/// The most degradations one record keeps (Zero sets none; there are five kinds today).
pub const MAX_DEGRADATIONS: usize = 16;

/// The longest kind, in characters (Zero's kind pattern `^[a-z0-9][a-z0-9-]{0,63}$`).
const MAX_DEGRADATION_KIND: usize = 64;

/// One way a request was served below its normal path (Zero `LogDegradation`): a machine `kind`
/// and an optional short note. The framework masks `detail` like `message`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Degradation {
    /// `safe-template`, `claims-stripped`, `heal-fallback`, `skeleton`, `offline-agent`, or a
    /// newer kind.
    pub kind: String,
    /// A short free-text note (kept only under R79's rules).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
}

/// Whether `kind` is a degradation kind Zero would keep: lowercase letters, digits and `-`,
/// starting with a letter or digit, at most 64 long.
#[must_use]
pub fn is_degradation_kind(kind: &str) -> bool {
    kind.len() <= MAX_DEGRADATION_KIND
        && kind
            .bytes()
            .next()
            .is_some_and(|b| b.is_ascii_lowercase() || b.is_ascii_digit())
        && kind
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
}

/// Normalises degradations the way Zero's `normalizeLogDegradation` does, plus the platform's
/// list cap: a kind is trimmed (whitespace and U+FEFF, as JavaScript's `trim`) and lower-cased,
/// and kept only when [`is_degradation_kind`]; the first of a kind wins; an empty `detail` is
/// dropped, and any other is kept whole (a sink judges it, then cuts it to
/// [`MAX_DEGRADATION_DETAIL`]); at most [`MAX_DEGRADATIONS`] are kept. `None` when nothing
/// survives, so a clean record carries no field at all.
#[must_use]
pub fn normalize_degradation(
    items: impl IntoIterator<Item = Degradation>,
) -> Option<Vec<Degradation>> {
    let mut out: Vec<Degradation> = Vec::new();
    for item in items {
        if out.len() == MAX_DEGRADATIONS {
            break;
        }
        let kind = item
            .kind
            .trim_matches(|c: char| c.is_whitespace() || c == '\u{feff}')
            .to_lowercase();
        if !is_degradation_kind(&kind) || out.iter().any(|d| d.kind == kind) {
            continue;
        }
        let detail = item.detail.filter(|d| !d.is_empty());
        out.push(Degradation { kind, detail });
    }
    (!out.is_empty()).then_some(out)
}

/// [`normalize_degradation`] over raw JSON, which never fails: an array of `{ kind, detail? }`
/// objects or bare kind strings (as Zero accepts); anything else, and any malformed item, is
/// dropped.
#[must_use]
pub fn normalize_degradation_value(value: &Value) -> Option<Vec<Degradation>> {
    let items = value.as_array()?;
    normalize_degradation(items.iter().filter_map(|item| match item {
        Value::String(kind) => Some(Degradation {
            kind: kind.clone(),
            detail: None,
        }),
        Value::Object(o) => Some(Degradation {
            kind: o.get("kind")?.as_str()?.to_owned(),
            detail: o.get("detail").and_then(Value::as_str).map(str::to_owned),
        }),
        _ => None,
    }))
}

/// Reads `degradation` without ever refusing the record over it (Zero's `isLogEntry` does not).
fn lenient_degradation<'de, D: Deserializer<'de>>(
    deserializer: D,
) -> Result<Option<Vec<Degradation>>, D::Error> {
    Ok(Option::<Value>::deserialize(deserializer)?
        .as_ref()
        .and_then(normalize_degradation_value))
}

/// Where records go.
#[async_trait]
pub trait LogSink: Send + Sync {
    /// Stores (within the platform's rules) and fans out records of one project.
    ///
    /// # Errors
    /// Storage failures.
    async fn write(
        &self,
        workspace: WorkspaceId,
        project: &ProjectRef,
        entries: Vec<LogEntry>,
    ) -> Result<(), OneError>;

    /// A fresh token a runtime of `project` / `environment` ingests with (only its hash is
    /// stored by the sink).
    ///
    /// # Errors
    /// Storage failures.
    async fn ingest_token(
        &self,
        project: &ProjectRef,
        environment: &str,
    ) -> Result<String, OneError>;

    /// Revokes a token [`LogSink::ingest_token`] minted: the runtime holding it gets 401 from then
    /// on (its site was removed, or the token was replaced).
    ///
    /// # Errors
    /// Storage failures.
    async fn revoke_ingest_token(&self, token: &str) -> Result<(), OneError>;
}

/// The slot the `logs` plugin fills.
#[derive(Clone, Default)]
pub struct LogSinks {
    inner: ever_one_core::BoundSlot<dyn LogSink>,
}

ever_one_core::single_provider_slot!(LogSinks, inner, dyn LogSink);

impl std::fmt::Debug for LogSinks {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("LogSinks").finish_non_exhaustive()
    }
}

impl LogSinks {
    /// An empty slot.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Installs the sink.
    ///
    /// # Errors
    /// `not-the-provider` (forbidden) through a copy the server bound to a plugin that does not
    /// provide the slot; the provider is unchanged.
    pub fn install(&self, sink: Arc<dyn LogSink>) -> Result<(), ever_one_core::OneError> {
        self.inner.install(sink)
    }

    /// Writes through the sink; without one, records are dropped (logs are off).
    ///
    /// # Errors
    /// The sink's.
    pub async fn write(
        &self,
        workspace: WorkspaceId,
        project: &ProjectRef,
        entries: Vec<LogEntry>,
    ) -> Result<(), OneError> {
        let sink = self
            .inner
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .clone();
        match sink {
            Some(sink) if !entries.is_empty() => sink.write(workspace, project, entries).await,
            _ => Ok(()),
        }
    }

    /// Revokes an ingest token (nothing to do when no sink is installed).
    ///
    /// # Errors
    /// The sink's storage failures.
    pub async fn revoke_ingest_token(&self, token: &str) -> Result<(), OneError> {
        let sink = self
            .inner
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .clone();
        match sink {
            Some(sink) => sink.revoke_ingest_token(token).await,
            None => Ok(()),
        }
    }

    /// An ingest token for a runtime; `None` when logs are off.
    ///
    /// # Errors
    /// The sink's.
    pub async fn ingest_token(
        &self,
        project: &ProjectRef,
        environment: &str,
    ) -> Result<Option<String>, OneError> {
        let sink = self
            .inner
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .clone();
        match sink {
            Some(sink) => sink.ingest_token(project, environment).await.map(Some),
            None => Ok(None),
        }
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, reason = "tests")]

    use serde_json::json;

    use super::{
        DEGRADATION_KINDS, Degradation, Level, LogEntry, MAX_DEGRADATION_DETAIL, MAX_DEGRADATIONS,
        Source, is_degradation_kind, normalize_degradation, normalize_degradation_value,
    };

    fn kind(kind: &str) -> Degradation {
        Degradation {
            kind: kind.into(),
            detail: None,
        }
    }

    /// A-H16-1: a Zero record reads and writes back byte for byte, with no hosting field; a hosted
    /// record carries them in camelCase.
    #[test]
    fn a_zero_record_serialises_unchanged_and_a_hosted_one_says_where_it_ran() {
        let golden = r#"{"requestId":"r1","route":"/jobs","tier":"cached","cacheHit":true,"provenance":{"model":"m","version":"1","seed":42},"timestamp":"2026-10-20T10:00:00Z","level":"warn","source":"request","deploymentId":"dpl_1","env":"production","message":"slow","attributes":{"ms":812},"degradation":[{"kind":"skeleton"}]}"#;
        let e: LogEntry = serde_json::from_str(golden).unwrap();
        assert!(e.hosting.is_empty());
        assert_eq!(serde_json::to_string(&e).unwrap(), golden);

        let hosted = LogEntry {
            hosting: super::Hosting {
                resource_id: Some("res_web".into()),
                process_key: Some("web/0".into()),
                release_id: Some("rel_1".into()),
                target_id: Some("tgt_1".into()),
                node_id: Some("srv_1".into()),
                stream: Some(super::Stream::Stderr),
            },
            source: Source::Runtime,
            ..e
        };
        let wire = serde_json::to_value(&hosted).unwrap();
        assert_eq!(wire["resourceId"], "res_web");
        assert_eq!(wire["processKey"], "web/0");
        assert_eq!(wire["releaseId"], "rel_1");
        assert_eq!(wire["targetId"], "tgt_1");
        assert_eq!(wire["nodeId"], "srv_1");
        assert_eq!(wire["stream"], "stderr");
        let back: LogEntry = serde_json::from_value(wire).unwrap();
        assert_eq!(back, hosted);
    }

    #[test]
    fn a_framework_record_parses_unchanged() {
        let json = r#"{"requestId":"r1","route":"/jobs","tier":"cached","cacheHit":true,
            "provenance":{"model":"m","version":"1","seed":42},"timestamp":"2026-10-20T10:00:00Z",
            "level":"warn","source":"request","deploymentId":"dpl_1"}"#;
        let e: LogEntry = serde_json::from_str(json).unwrap();
        assert_eq!(e.level, Level::Warn);
        assert_eq!(e.source, Source::Request);
        assert!(e.cache_hit);
        let back = serde_json::to_value(&e).unwrap();
        assert_eq!(back["deploymentId"], "dpl_1");
        assert_eq!(back["provenance"]["seed"], 42);
        // A clean record carries no degradation, and writes none back.
        assert_eq!(e.degradation, None);
        assert!(back.get("degradation").is_none(), "{back}");
    }

    #[test]
    fn a_degraded_framework_record_keeps_its_degradation() {
        let json = r#"{"requestId":"r2","route":"/jobs","tier":"template-fill","cacheHit":false,
            "provenance":{},"timestamp":"2026-10-20T10:00:00Z","level":"warn","source":"request",
            "degradation":[{"kind":"safe-template","detail":"plan failed validation"},
                           {"kind":"skeleton"}]}"#;
        let e: LogEntry = serde_json::from_str(json).unwrap();
        assert_eq!(
            e.degradation,
            Some(vec![
                Degradation {
                    kind: "safe-template".into(),
                    detail: Some("plan failed validation".into()),
                },
                kind("skeleton"),
            ])
        );
        let back = serde_json::to_value(&e).unwrap();
        assert_eq!(
            back["degradation"],
            json!([{ "kind": "safe-template", "detail": "plan failed validation" },
                   { "kind": "skeleton" }])
        );
    }

    #[test]
    fn a_malformed_degradation_never_loses_the_record() {
        for bad in [
            json!(null),
            json!([]),
            json!("skeleton"),
            json!({ "kind": "skeleton" }),
            json!([{ "kind": 7 }, { "detail": "no kind" }, 3, null, { "kind": "Not A Kind" }]),
        ] {
            let record = json!({ "timestamp": "2026-10-20T10:00:00Z", "level": "info",
                                 "source": "request", "degradation": bad });
            let e: LogEntry = serde_json::from_value(record).unwrap();
            assert_eq!(e.degradation, None, "{bad}");
        }
        // Bare kind strings are kinds, as Zero reads them.
        assert_eq!(
            normalize_degradation_value(&json!(["skeleton", { "kind": "heal-fallback" }])),
            Some(vec![kind("skeleton"), kind("heal-fallback")])
        );
    }

    #[test]
    fn degradation_is_normalised_like_zero() {
        // Kinds are trimmed and lower-cased; the first of a kind wins; bad kinds are dropped.
        let got = normalize_degradation([
            Degradation {
                kind: " Safe-Template ".into(),
                detail: Some("first".into()),
            },
            Degradation {
                kind: "safe-template".into(),
                detail: Some("second".into()),
            },
            kind("-leading-dash"),
            kind("under_score"),
            kind(""),
            kind("ünïcode"),
            kind(&"x".repeat(65)),
            kind("new-kind-2"),
            // JavaScript's `trim` takes a byte-order mark too.
            kind("\u{feff}Heal-Fallback\n"),
        ])
        .unwrap();
        assert_eq!(
            got,
            vec![
                Degradation {
                    kind: "safe-template".into(),
                    detail: Some("first".into()),
                },
                kind("new-kind-2"),
                kind("heal-fallback"),
            ]
        );
        assert!(is_degradation_kind(&"x".repeat(64)));
        assert!(DEGRADATION_KINDS.iter().all(|k| is_degradation_kind(k)));
        // Nothing left is `None`, never an empty list.
        assert_eq!(normalize_degradation([kind("BAD KIND")]), None);
        assert_eq!(normalize_degradation(Vec::new()), None);
    }

    #[test]
    fn degradation_lists_are_capped_and_details_kept_whole() {
        // The sink judges a detail whole (R79) and cuts it after, so the normaliser never cuts.
        let long = "é".repeat(MAX_DEGRADATION_DETAIL + 50);
        let got = normalize_degradation([
            Degradation {
                kind: "heal-fallback".into(),
                detail: Some(long.clone()),
            },
            Degradation {
                kind: "skeleton".into(),
                detail: Some(String::new()),
            },
        ])
        .unwrap();
        assert_eq!(got[0].detail.as_deref(), Some(long.as_str()));
        assert_eq!(got[1].detail, None, "an empty detail is no detail");
        let many = (0..40).map(|i| kind(&format!("kind-{i}")));
        let got = normalize_degradation(many).unwrap();
        assert_eq!(got.len(), MAX_DEGRADATIONS);
        assert_eq!(got[0].kind, "kind-0");
    }

    #[test]
    fn console_bodies_are_never_kept() {
        assert!(!Source::Console.may_keep_body());
        assert!(Source::Build.may_keep_body());
        assert!(Level::Error > Level::Warn);
    }
}
