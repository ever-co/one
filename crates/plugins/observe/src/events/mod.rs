//! The events timeline (spec 037 / H16 decision 31): what happened to a
//! workspace's resources and nodes, in order, from the outbox events other plugins already emit.
//!
//! - A durable consumer, `observe.events`, takes each event of [`CATALOGUE`] once
//!   (`source_event_id` is the outbox event's id), at its outbox time, into `p_observe.events`.
//!   The workspace is the topic's (`<prefix>:<workspace>`); an event of no workspace (a staff
//!   topic) is passed over.
//! - Each kind keeps its severity, a title made from its fields, and only the fields its
//!   [`Entry::detail`] lists: whatever else an event carries never reaches the timeline.
//! - Each new row is told on `observe:<workspace>` as `observe.event` ([`FIELDS`]).
//! - It is not the audit log (H23): no producer names who caused an event yet, so `actor` and
//!   `audit_id` stay empty until they do.
//! - Rows older than [`KEEP_DAYS`] are deleted with the metrics rollups, in slices.

use async_trait::async_trait;
use ever_one_core::{Event, OneError, PendingEvent, WorkspaceId};
use ever_one_plugin_api::EventConsumer;
use serde_json::{Map, Value, json};
use sqlx::PgPool;

pub(crate) mod api;

/// How long the timeline keeps an event.
pub const KEEP_DAYS: i64 = 90;

/// The consumer's name (its cursor).
pub const CONSUMER: &str = "observe.events";

/// The fields an `observe.event` carries (the topic's allow-list).
pub(crate) const FIELDS: &[&str] = &[
    "workspace_id",
    "id",
    "occurred_at",
    "kind",
    "severity",
    "title",
    "detail",
    "project",
    "environment",
    "resource",
    "node",
    "source",
];

/// One kind of event the timeline keeps.
#[derive(Debug, Clone, Copy)]
pub struct Entry {
    /// The outbox event type.
    pub event_type: &'static str,
    /// `info`, `success`, `warning` or `critical`; `*` reads the event's own `severity`.
    pub severity: &'static str,
    /// The title, with `{field}` taken from the event.
    pub title: &'static str,
    /// The fields the detail keeps.
    pub detail: &'static [&'static str],
}

const fn entry(
    event_type: &'static str,
    severity: &'static str,
    title: &'static str,
    detail: &'static [&'static str],
) -> Entry {
    Entry {
        event_type,
        severity,
        title,
        detail,
    }
}

const DEPLOY: &[&str] = &[
    "id",
    "release_id",
    "status",
    "trigger",
    "phase",
    "commit_short",
];
const BUILD: &[&str] = &[
    "id",
    "status",
    "deployment_id",
    "error",
    "strategy",
    "duration_ms",
];
const RESOURCE: &[&str] = &["id", "kind", "name"];
const PROGRAM: &[&str] = &["id", "kind", "label", "status", "attempt"];
const ALERT: &[&str] = &[
    "rule_id",
    "rule",
    "severity",
    "state",
    "summary",
    "value",
    "threshold",
];
const UPTIME: &[&str] = &[
    "check_id",
    "check",
    "kind",
    "target",
    "state",
    "cause",
    "incident_id",
];
const CERTIFICATE: &[&str] = &["host", "name", "not_after", "days_left"];
const DOMAIN: &[&str] = &["name", "host"];
const JOB: &[&str] = &[
    "job_id",
    "run_id",
    "exit_code",
    "reason",
    "consecutive_failures",
];
const VARIABLES: &[&str] = &["names", "scope", "change"];
const SECRET: &[&str] = &["name", "environment", "backend"];
const NODE: &[&str] = &["target", "server"];

/// The event types the timeline keeps.
pub const CATALOGUE: &[Entry] = &[
    entry("deployment.started", "info", "Deploy started", DEPLOY),
    entry(
        "deployment.succeeded",
        "success",
        "Deploy succeeded",
        DEPLOY,
    ),
    entry("deployment.failed", "critical", "Deploy failed", DEPLOY),
    entry("deployment.rolled_back", "warning", "Rolled back", DEPLOY),
    entry(
        "deployment.rollback_failed",
        "critical",
        "Rollback failed",
        DEPLOY,
    ),
    entry("deployment.canceled", "info", "Deploy canceled", DEPLOY),
    entry("build.failed", "warning", "Build failed", BUILD),
    entry("resource.created", "info", "{name} created", RESOURCE),
    entry("resource.deleted", "warning", "{name} deleted", RESOURCE),
    entry("resource.restored", "info", "{name} restored", RESOURCE),
    entry("program.overdue", "warning", "{label} is overdue", PROGRAM),
    entry(
        "program.needs_human",
        "critical",
        "{label} needs a person",
        PROGRAM,
    ),
    entry("program.recovered", "success", "{label} recovered", PROGRAM),
    entry("alert.firing", "*", "{rule} is firing", ALERT),
    entry("alert.resolved", "success", "{rule} resolved", ALERT),
    entry("alert.flapping", "warning", "{rule} is flapping", ALERT),
    entry("uptime.down", "critical", "{check} is down", UPTIME),
    entry("uptime.up", "success", "{check} is up again", UPTIME),
    entry(
        "certificate.issued",
        "info",
        "Certificate issued for {host}",
        CERTIFICATE,
    ),
    entry(
        "certificate.expiring",
        "warning",
        "Certificate of {host} expiring",
        CERTIFICATE,
    ),
    entry("domain.attached", "info", "{name} attached", DOMAIN),
    entry("domain.detached", "info", "{name} detached", DOMAIN),
    entry("job.failed", "warning", "A job failed", JOB),
    entry("job.missed", "warning", "A job missed its run", JOB),
    entry("job.recovered", "success", "A job recovered", JOB),
    entry("variables.changed", "info", "Variables changed", VARIABLES),
    entry("secret.set", "info", "Secret {name} set", SECRET),
    entry("secret.deleted", "info", "Secret {name} deleted", SECRET),
    entry("compute.node_linked", "info", "A node linked", NODE),
];

/// The catalogue's entry for `event_type`.
#[must_use]
pub fn entry_of(event_type: &str) -> Option<&'static Entry> {
    CATALOGUE.iter().find(|e| e.event_type == event_type)
}

/// A row of the timeline, made from an outbox event.
#[derive(Debug, Clone, PartialEq)]
pub struct Row {
    /// The workspace.
    pub workspace: WorkspaceId,
    /// The kind (the event type).
    pub kind: String,
    /// `info`, `success`, `warning` or `critical`.
    pub severity: String,
    /// The title.
    pub title: String,
    /// The allow-listed fields.
    pub detail: Value,
    /// Its project, environment, resource and node, when it names them.
    pub project: Option<String>,
    /// Its environment.
    pub environment: Option<String>,
    /// Its resource.
    pub resource: Option<String>,
    /// Its node.
    pub node: Option<String>,
    /// The topic's prefix (the plugin's area).
    pub source: String,
}

/// The first of `keys` that `data` holds as text.
fn text(data: &Value, keys: &[&str]) -> Option<String> {
    keys.iter()
        .find_map(|k| data.get(*k).and_then(Value::as_str))
        .filter(|v| !v.is_empty() && v.len() <= 200)
        .map(str::to_owned)
}

/// `template` with each `{field}` taken from `data` (a field it lacks is left blank).
#[must_use]
pub fn title(template: &str, data: &Value) -> String {
    let mut out = String::new();
    let mut rest = template;
    while let Some(open) = rest.find('{') {
        out.push_str(&rest[..open]);
        let Some(close) = rest[open..].find('}') else {
            out.push_str(&rest[open..]);
            return out;
        };
        let key = &rest[open + 1..open + close];
        match data.get(key) {
            Some(Value::String(s)) => out.push_str(s),
            Some(v @ (Value::Number(_) | Value::Bool(_))) => out.push_str(&v.to_string()),
            _ => {}
        }
        rest = &rest[open + close + 1..];
    }
    out.push_str(rest);
    out.chars().take(300).collect::<String>().trim().to_owned()
}

/// The timeline's row of `event`, when its type is in the catalogue and its topic names a
/// workspace.
#[must_use]
pub fn row_of(event: &Event) -> Option<Row> {
    let entry = entry_of(&event.event_type)?;
    let (source, rest) = event.topic.split_once(':')?;
    let workspace: WorkspaceId = rest.split(':').next()?.parse().ok()?;
    let data = &event.data;
    let severity = match entry.severity {
        "*" => match data.get("severity").and_then(Value::as_str) {
            Some(s @ ("info" | "warning" | "critical")) => s.to_owned(),
            _ => "warning".to_owned(),
        },
        s => s.to_owned(),
    };
    let detail: Map<String, Value> = entry
        .detail
        .iter()
        .filter_map(|k| data.get(*k).map(|v| ((*k).to_owned(), v.clone())))
        .collect();
    // A resource's own events name it by `id`.
    let resource = if event.event_type.starts_with("resource.") {
        text(data, &["id"])
    } else {
        text(data, &["resource_id", "resource"])
    };
    Some(Row {
        workspace,
        kind: event.event_type.clone(),
        severity,
        title: title(entry.title, data),
        detail: Value::Object(detail),
        project: text(data, &["project_id", "project"]),
        environment: text(data, &["environment_id", "environment"]),
        resource,
        node: text(data, &["node", "server"]),
        source: source.to_owned(),
    })
}

/// Keeps `event` once; the `observe.event` to tell when it was new.
///
/// # Errors
/// The database's failures.
pub async fn keep(pool: &PgPool, event: &Event) -> Result<(), OneError> {
    let Some(row) = row_of(event) else {
        return Ok(());
    };
    let id = format!("evt_{}", ulid::Ulid::new().to_string().to_lowercase());
    let mut tx = pool.begin().await.map_err(crate::pg)?;
    let inserted: Option<String> = sqlx::query_scalar(
        "INSERT INTO p_observe.events (id, occurred_at, workspace_id, project_id, environment_id,
                resource_id, node_id, kind, severity, title, detail, source, source_event_id)
         VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13)
         ON CONFLICT (source_event_id) DO NOTHING RETURNING id",
    )
    .bind(&id)
    .bind(event.ts)
    .bind(row.workspace.to_string())
    .bind(&row.project)
    .bind(&row.environment)
    .bind(&row.resource)
    .bind(&row.node)
    .bind(&row.kind)
    .bind(&row.severity)
    .bind(&row.title)
    .bind(&row.detail)
    .bind(&row.source)
    .bind(event.id.to_string())
    .fetch_optional(&mut *tx)
    .await
    .map_err(crate::pg)?;
    if inserted.is_some() {
        let told = PendingEvent::new(
            format!("observe:{}", row.workspace),
            "observe.event",
            json!({
                "workspace_id": row.workspace.to_string(),
                "id": id,
                "occurred_at": event.ts.unix_timestamp(),
                "kind": row.kind,
                "severity": row.severity,
                "title": row.title,
                "detail": row.detail,
                "project": row.project,
                "environment": row.environment,
                "resource": row.resource,
                "node": row.node,
                "source": row.source,
            }),
        );
        ever_one_db::OutboxWriter::append(&mut tx, &told)
            .await
            .map_err(OneError::from)?;
    }
    tx.commit().await.map_err(crate::pg)?;
    Ok(())
}

/// The durable consumer.
pub(crate) struct Consumer(pub(crate) PgPool);

#[async_trait]
impl EventConsumer for Consumer {
    fn name(&self) -> &'static str {
        CONSUMER
    }

    fn wants(&self, event_type: &str) -> bool {
        entry_of(event_type).is_some()
    }

    async fn handle(&self, event: &Event) -> Result<(), OneError> {
        keep(&self.0, event).await
    }
}

#[cfg(test)]
mod tests {
    use ever_one_core::{Event, WorkspaceId};
    use serde_json::json;

    use super::{CATALOGUE, FIELDS, entry_of, row_of, title};

    fn event(topic: &str, event_type: &str, data: serde_json::Value) -> Event {
        let mut wire = json!({
            "id": ulid::Ulid::new().to_string(), "seq": 1, "topic": topic,
            "type": event_type, "ts": "2026-12-01T10:00:00Z",
        });
        wire["data"] = data;
        serde_json::from_value(wire).unwrap()
    }

    #[test]
    fn an_event_keeps_its_subject_and_its_allow_listed_fields_only() {
        let ws = WorkspaceId::new();
        let e = event(
            &format!("deployments:{ws}"),
            "deployment.started",
            json!({ "id": "dep_1", "resource_id": "res_1", "project_id": "prj_1",
                    "environment_id": "env_1", "status": "running", "planted": "never kept" }),
        );
        let row = row_of(&e).unwrap();
        assert_eq!(row.workspace, ws);
        assert_eq!(
            (row.kind.as_str(), row.severity.as_str()),
            ("deployment.started", "info")
        );
        assert_eq!(row.title, "Deploy started");
        assert_eq!(row.resource.as_deref(), Some("res_1"));
        assert_eq!(row.source, "deployments");
        assert_eq!(row.detail, json!({ "id": "dep_1", "status": "running" }));
        assert!(!row.detail.to_string().contains("planted"));
        // A resource names itself by `id`; an alert's severity is its own.
        let created = row_of(&event(
            &format!("resources:{ws}"),
            "resource.created",
            json!({ "id": "res_9", "name": "web", "kind": "app" }),
        ))
        .unwrap();
        assert_eq!(
            (created.resource.as_deref(), created.title.as_str()),
            (Some("res_9"), "web created")
        );
        let firing = row_of(&event(
            &format!("observe:{ws}"),
            "alert.firing",
            json!({ "rule": "CPU", "severity": "critical", "resource": "res_9" }),
        ))
        .unwrap();
        assert_eq!(
            (firing.severity.as_str(), firing.title.as_str()),
            ("critical", "CPU is firing")
        );
        // Not in the catalogue, or of no workspace: passed over.
        assert!(
            row_of(&event(
                &format!("deployments:{ws}"),
                "deployment.queued",
                json!({})
            ))
            .is_none()
        );
        assert!(row_of(&event("programs-staff", "program.overdue", json!({}))).is_none());
    }

    #[test]
    fn titles_take_their_fields_and_the_catalogue_is_unique() {
        assert_eq!(
            title("{check} is down", &json!({ "check": "api" })),
            "api is down"
        );
        assert_eq!(title("{missing} gone", &json!({})), "gone");
        assert_eq!(title("A {n} b", &json!({ "n": 3 })), "A 3 b");
        let mut types: Vec<&str> = CATALOGUE.iter().map(|e| e.event_type).collect();
        types.sort_unstable();
        types.dedup();
        assert_eq!(types.len(), CATALOGUE.len());
        assert!(
            entry_of("observe.event").is_none(),
            "the timeline never reads its own events"
        );
        assert!(FIELDS.contains(&"detail"));
    }
}
