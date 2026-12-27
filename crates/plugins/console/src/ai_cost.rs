//! AI cost from a console session (rule R110) and bring-your-own-key (R124).
//!
//! `0` exports its agent spans as OTLP/JSON to `OTEL_EXPORTER_OTLP_TRACES_ENDPOINT` (spec 007
//! decision 9). Each session gets its own endpoint, carrying a write-only token (hashed at rest)
//! because the framework sent no auth headers from the environment when this was built. Every
//! `agent.generate` span's `cost.usd` is counted once and published as `console.ai_usage`, which
//! billing meters as AI at cost (spec 001 D18) — unless the session runs on the team's own model
//! key, which the team pays for directly.
//!
//! **This is self-reported.** The cost comes from the program, so a project that does not export
//! spans is not metered, and the numbers are capped rather than trusted. Metering at the source
//! needs a platform model gateway the framework can be pointed at; that is Zero-side work
//! (decision 9).

use axum::Json;
use axum::body::Bytes;
use axum::extract::{Path, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use ever_one_core::PendingEvent;
use ever_one_db::OutboxWriter;
use serde_json::{Value, json};
use sqlx::Row;

use crate::Deps;

/// The env var that carries a model key, the team's when it brings its own (R124).
pub(crate) const BYOK_SECRET: &str = "OPENROUTER_API_KEY";
/// The span the framework names its model call, and the attribute carrying its cost.
const GENERATE_SPAN: &str = "agent.generate";
const COST_ATTRIBUTE: &str = "cost.usd";
/// Spans read from one export (a larger batch is cut, never refused).
const MAX_SPANS: usize = 1000;
/// The most one span may claim (USD 10) and one export may add (USD 100), in micro-USD: the cost
/// is the program's own report, so it is bounded, never trusted outright.
#[cfg(test)]
const MAX_SPAN_MICRO: i64 = 10_000_000;
const MAX_SPAN_MICRO_F: f64 = 10_000_000.0;
const MAX_EXPORT_MICRO: i64 = 100_000_000;
/// How long after a session ends its last spans are still accepted.
const LATE_MINUTES: i32 = 10;

/// One counted model call: a key that tells calls apart (and recognises the same export sent
/// again) and its cost in micro-USD.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Spent {
    pub(crate) key: String,
    pub(crate) micro: i64,
}

/// Every `agent.generate` span with a cost of at least one micro-dollar, keyed by trace, span and
/// timing: the framework derives span ids from the trace, so two calls can share one, while their
/// timings differ; the same export sent twice is the same key.
pub(crate) fn costs(export: &Value) -> Vec<Spent> {
    let mut out = Vec::new();
    let items = |v: Option<&Value>| v.and_then(Value::as_array).cloned().unwrap_or_default();
    for rs in items(export.get("resourceSpans")) {
        for scope in items(rs.get("scopeSpans")) {
            for span in items(scope.get("spans")) {
                if out.len() >= MAX_SPANS {
                    return out;
                }
                if span.get("name").and_then(Value::as_str) != Some(GENERATE_SPAN) {
                    continue;
                }
                let text = |k: &str| {
                    span.get(k)
                        .map(|v| v.as_str().map_or_else(|| v.to_string(), str::to_owned))
                        .unwrap_or_default()
                };
                let key = format!(
                    "{}/{}/{}/{}",
                    text("traceId"),
                    text("spanId"),
                    text("startTimeUnixNano"),
                    text("endTimeUnixNano")
                );
                let cost = items(span.get("attributes"))
                    .into_iter()
                    .find(|a| a.get("key").and_then(Value::as_str) == Some(COST_ATTRIBUTE))
                    .and_then(|a| a.get("value").cloned())
                    .and_then(|v| {
                        v.get("doubleValue")
                            .and_then(Value::as_f64)
                            .or_else(|| v.get("intValue").and_then(as_number))
                            .or_else(|| v.get("stringValue").and_then(Value::as_str)?.parse().ok())
                    });
                let Some(usd) = cost.filter(|c| c.is_finite() && *c > 0.0) else {
                    continue;
                };
                #[allow(
                    clippy::cast_possible_truncation,
                    reason = "clamped to MAX_SPAN_MICRO first"
                )]
                let micro = (usd * 1_000_000.0).round().min(MAX_SPAN_MICRO_F) as i64;
                if micro >= 1 {
                    out.push(Spent {
                        key: ever_one_auth::tokens::hash(&key),
                        micro,
                    });
                }
            }
        }
    }
    out
}

/// OTLP/JSON writes 64-bit integers as strings.
fn as_number(v: &Value) -> Option<f64> {
    v.as_f64().or_else(|| v.as_str()?.parse().ok())
}

/// `POST /v1/console/otlp/{token}/v1/traces`: one session's agent spans (R110).
pub(crate) async fn ingest(
    State(deps): State<Deps>,
    Path(token): Path<String>,
    body: Bytes,
) -> Response {
    // The token first: nothing is parsed for a caller that is not a live session.
    let session = sqlx::query(
        "SELECT id, workspace_id, byok FROM p_console.sessions
          WHERE otlp_hash = $1
            AND (state <> 'ended' OR ended_at > now() - make_interval(mins => $2))",
    )
    .bind(ever_one_auth::tokens::hash(&token))
    .bind(LATE_MINUTES)
    .fetch_optional(&deps.pool)
    .await;
    let Ok(Some(row)) = session else {
        return StatusCode::UNAUTHORIZED.into_response();
    };
    let Ok(export) = serde_json::from_slice::<Value>(&body) else {
        return (StatusCode::BAD_REQUEST, "an OTLP/JSON trace export").into_response();
    };
    let id: String = row.try_get("id").unwrap_or_default();
    let workspace: String = row.try_get("workspace_id").unwrap_or_default();
    let byok: bool = row.try_get("byok").unwrap_or(false);
    let spans = costs(&export);
    if !spans.is_empty()
        && let Err(error) = record(&deps, &id, &workspace, byok, &spans).await
    {
        tracing::warn!(session = %id, %error, "console: AI cost not recorded");
        // A sender that retries is safe: what was counted is not counted again.
        return StatusCode::SERVICE_UNAVAILABLE.into_response();
    }
    Json(json!({ "partialSuccess": {} })).into_response()
}

/// Counts each call once (one statement for the batch), and publishes the new cost for billing,
/// capped per export, unless the team pays its own provider (BYOK).
async fn record(
    deps: &Deps,
    session: &str,
    workspace: &str,
    byok: bool,
    spans: &[Spent],
) -> Result<(), sqlx::Error> {
    let keys: Vec<&str> = spans.iter().map(|s| s.key.as_str()).collect();
    let micros: Vec<i64> = spans.iter().map(|s| s.micro).collect();
    let mut tx = deps.pool.begin().await?;
    let counted: Vec<i64> = sqlx::query_scalar(
        "INSERT INTO p_console.ai_spans (session_id, span_id, cost_micro_usd)
         SELECT $1, k, c FROM unnest($2::text[], $3::bigint[]) AS t(k, c)
         ON CONFLICT DO NOTHING
         RETURNING cost_micro_usd",
    )
    .bind(session)
    .bind(&keys)
    .bind(&micros)
    .fetch_all(&mut *tx)
    .await?;
    let reported: i64 = counted.iter().fold(0, |sum, c| sum.saturating_add(*c));
    let fresh = reported.min(MAX_EXPORT_MICRO);
    if fresh < reported {
        tracing::warn!(%session, reported, "console: an export claimed more than the cap; capped");
    }
    if fresh > 0 && !byok {
        let id = format!("{session}:{}", ulid::Ulid::new().to_string().to_lowercase());
        OutboxWriter::append(
            &mut tx,
            &PendingEvent::new(
                format!("console:{workspace}"),
                "console.ai_usage",
                json!({ "id": id, "workspace_id": workspace, "session_id": session,
                        "cost_micro_usd": fresh }),
            ),
        )
        .await
        .map_err(|e| sqlx::Error::Protocol(e.to_string()))?;
    }
    tx.commit().await
}

/// Whether `key`, as the session ends up with it, is the team's own (BYOK): it came from the
/// project's declared secrets rather than the installation's pass-through.
pub(crate) fn is_teams_key(declared: &[(String, String)]) -> bool {
    declared
        .iter()
        .any(|(var, value)| var == BYOK_SECRET && !value.trim().is_empty())
}

#[cfg(test)]
mod tests {
    use super::{MAX_SPAN_MICRO, costs, is_teams_key};
    use serde_json::json;

    fn span(id: &str, end: &str, value: &serde_json::Value) -> serde_json::Value {
        json!({ "name": "agent.generate", "traceId": "t", "spanId": id,
                "startTimeUnixNano": "1", "endTimeUnixNano": end,
                "attributes": [{ "key": "cost.usd", "value": value }] })
    }

    #[test]
    fn agent_spans_with_a_cost_are_counted() {
        let export = json!({ "resourceSpans": [{ "scopeSpans": [{ "spans": [
            span("a1", "10", &json!({ "doubleValue": 0.0123 })),
            span("a2", "10", &json!({ "stringValue": "0.5" })),
            span("a3", "10", &json!({ "doubleValue": 0.0 })),
            span("a4", "10", &json!({ "doubleValue": 1e-12 })),
            span("a5", "10", &json!({ "doubleValue": 1e300 })),
            { "name": "render", "spanId": "r1",
              "attributes": [{ "key": "cost.usd", "value": { "doubleValue": 9.0 } }] },
            { "name": "agent.generate", "spanId": "a6", "attributes": [] }
        ] }] }] });
        let micros: Vec<i64> = costs(&export).into_iter().map(|s| s.micro).collect();
        assert_eq!(
            micros,
            [12_300, 500_000, MAX_SPAN_MICRO],
            "zero, dust and other spans out; a huge claim capped"
        );
        assert!(costs(&json!({})).is_empty());
    }

    #[test]
    fn two_calls_sharing_a_span_id_are_two_calls() {
        let export = json!({ "resourceSpans": [{ "scopeSpans": [{ "spans": [
            span("same", "10", &json!({ "doubleValue": 0.1 })),
            span("same", "20", &json!({ "doubleValue": 0.1 })),
        ] }] }] });
        let spent = costs(&export);
        assert_eq!(spent.len(), 2);
        assert_ne!(spent[0].key, spent[1].key, "their timings tell them apart");
        assert_eq!(
            costs(&export),
            spent,
            "the same export twice is the same keys"
        );
    }

    #[test]
    fn only_a_declared_key_is_the_teams() {
        assert!(is_teams_key(&[(
            "OPENROUTER_API_KEY".into(),
            "sk-or-x".into()
        )]));
        assert!(!is_teams_key(&[("OTHER".into(), "x".into())]));
        assert!(!is_teams_key(&[]));
    }
}
