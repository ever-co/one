//! Source reads (spec 037 / H16 decision 6): a hosted resource's lines read from where
//! they run, through its target's `logs` verb (on nodes the engine's own log files). Nothing is
//! stored and nothing goes through the outbox (Q-H16-2: a read, streamed as its own response).
//!
//! - `GET /v1/logs/resources/{id}/range`: one page (`tail`, or `after` a cursor; `limit` ≤
//!   10,000), oldest first, with the cursor to read on from.
//! - `GET /v1/logs/resources/{id}/follow`: an SSE response of its own. Each line is one `line`
//!   event whose id is its cursor; a reader resumes with `Last-Event-ID` (or `after`). Lines
//!   wait in a buffer of [`FOLLOW_BUFFER`]: a reader that falls that far behind gets what the
//!   buffer holds, then a `dropped` event with the cursor to resume from, and the response ends.
//!
//! The reader needs `logs:read` where the resource is (its environment's access scope).

use std::convert::Infallible;
use std::sync::Arc;

use axum::extract::{Path, Query, State};
use axum::http::HeaderMap;
use axum::response::IntoResponse;
use axum::response::sse::{Event, KeepAlive, Sse};
use axum::{Json, Router, routing::get};
use ever_one_deploy_api::workload_target::{
    LogLine, LogQuery, Subject, TargetCx, TargetDirectory, TargetError, TargetRow, WorkloadTarget,
    WorkloadTargets,
};
use ever_one_http_api::{ApiError, ApiResult, CurrentPrincipal};
use ever_one_resources_api::slots::{ResourceSpecs, ScopeOf};
use ever_one_tenancy::{Access, ScopeFilter};
use serde::{Deserialize, Serialize};
use tokio::sync::mpsc;
use tokio_stream::wrappers::ReceiverStream;

use crate::Deps;

/// The lines a follow holds for a slow reader before it drops the reader.
pub(crate) const FOLLOW_BUFFER: usize = 1_024;

/// The slots a source read goes through.
#[derive(Clone, Default)]
pub(crate) struct Sources {
    pub(crate) specs: ResourceSpecs,
    pub(crate) directory: TargetDirectory,
    pub(crate) targets: WorkloadTargets,
}

/// A source read's query.
#[derive(Debug, Default, Deserialize)]
pub(crate) struct SourceQuery {
    process: Option<String>,
    replica: Option<u32>,
    after: Option<String>,
    tail: Option<u32>,
    limit: Option<u32>,
}

/// A page of a source read.
#[derive(Debug, Serialize)]
pub(crate) struct SourcePage {
    lines: Vec<LogLine>,
    /// The last line's cursor (the one asked after when there is none).
    cursor: Option<String>,
}

/// The routes, under `/v1/logs`.
pub(crate) fn routes() -> Router<Deps> {
    Router::new()
        .route("/resources/{id}/range", get(range))
        .route("/resources/{id}/follow", get(follow))
}

/// Where `resource`'s lines are read, for the principal `p`.
async fn open(
    deps: &Deps,
    p: &ever_one_core::Principal,
    resource: &str,
) -> ApiResult<(Arc<dyn WorkloadTarget>, TargetRow, Subject)> {
    let access = Access::require_anywhere(&deps.pool, &deps.tenancy, p, "logs:read").await?;
    let not_found = || ApiError::from(ever_one_core::OneError::not_found("resource"));
    let snapshot = deps
        .sources
        .specs
        .get(resource)
        .await?
        .filter(|s| !s.deleted && s.workspace == access.workspace)
        .ok_or_else(not_found)?;
    // Decision 10 of spec 044: a resource outside every scope the principal reaches is not found.
    let filter = deps
        .tenancy
        .visible(p, access.workspace, "logs:read")
        .await?;
    if let ScopeFilter::Only(_) = &filter {
        let scope = deps
            .catalog
            .access_scope(access.workspace, ScopeOf::Resource(&snapshot.id))
            .await?;
        if !scope.is_some_and(|s| filter.matches(&s)) {
            return Err(not_found());
        }
    }
    let placement = snapshot
        .placement
        .as_ref()
        .ok_or_else(|| ApiError::conflict("the resource is not placed on a target"))?;
    let target = deps
        .sources
        .directory
        .resolve(&placement.target)
        .await?
        .ok_or_else(|| ApiError::conflict("the resource's target is gone"))?;
    let adapter = deps
        .sources
        .targets
        .get(target.kind)
        .ok_or_else(|| ApiError::conflict("no adapter reads this target's logs"))?;
    let subject = Subject::new(
        snapshot.workspace,
        snapshot.project_id.clone(),
        snapshot.environment_id.clone(),
        snapshot.id.clone(),
    );
    Ok((adapter, target, subject))
}

fn target_error(e: TargetError) -> ApiError {
    match e {
        TargetError::Unsupported(why) => ApiError::conflict(why),
        TargetError::Invalid(why) => ApiError::invalid(why),
        other => ApiError::upstream(other.to_string()),
    }
}

fn log_query(q: SourceQuery, after: Option<String>, follow: bool) -> LogQuery {
    LogQuery {
        process: q.process,
        replica: q.replica,
        after: after.or(q.after),
        tail: q.tail,
        // A follow reads as long as it may, then the reader resumes from its last cursor.
        limit: q.limit.or(follow.then_some(LogQuery::MAX_LIMIT)),
        follow,
    }
}

async fn range(
    State(deps): State<Deps>,
    CurrentPrincipal(p): CurrentPrincipal,
    Path(id): Path<String>,
    Query(q): Query<SourceQuery>,
) -> ApiResult<Json<SourcePage>> {
    let (adapter, target, subject) = open(&deps, &p, &id).await?;
    let asked_after = q.after.clone();
    let lines = adapter
        .logs(
            &TargetCx::new(),
            &target,
            &subject,
            log_query(q, None, false),
        )
        .await
        .map_err(target_error)?
        .collect()
        .await
        .map_err(target_error)?;
    let cursor = lines.last().map(|l| l.cursor.clone()).or(asked_after);
    Ok(Json(SourcePage { lines, cursor }))
}

async fn follow(
    State(deps): State<Deps>,
    CurrentPrincipal(p): CurrentPrincipal,
    Path(id): Path<String>,
    headers: HeaderMap,
    Query(q): Query<SourceQuery>,
) -> ApiResult<axum::response::Response> {
    let (adapter, target, subject) = open(&deps, &p, &id).await?;
    let resumed = headers
        .get("last-event-id")
        .and_then(|v| v.to_str().ok())
        .filter(|v| !v.is_empty())
        .map(str::to_owned);
    let mut stream = adapter
        .logs(
            &TargetCx::new(),
            &target,
            &subject,
            log_query(q, resumed, true),
        )
        .await
        .map_err(target_error)?;
    let (tx, rx) = mpsc::channel::<Result<Event, Infallible>>(FOLLOW_BUFFER + 1);
    tokio::spawn(async move {
        let mut last: Option<String> = None;
        while let Some(next) = stream.next().await {
            let event = match next {
                Ok(line) => {
                    let cursor = line.cursor.clone();
                    let event = Event::default()
                        .event("line")
                        .id(cursor.clone())
                        .json_data(&line)
                        .unwrap_or_default();
                    last = Some(cursor);
                    event
                }
                Err(e) => Event::default().event("error").data(e.to_string()),
            };
            // One place is kept for the `dropped` event.
            if tx.capacity() <= 1 {
                let _ = tx.try_send(Ok(dropped(last.as_deref())));
                return;
            }
            if tx.try_send(Ok(event)).is_err() {
                return;
            }
        }
    });
    Ok(Sse::new(ReceiverStream::new(rx))
        .keep_alive(KeepAlive::default())
        .into_response())
}

/// The event that tells a slow reader where to resume.
fn dropped(cursor: Option<&str>) -> Event {
    Event::default()
        .event("dropped")
        .data(serde_json::json!({ "cursor": cursor }).to_string())
}

#[cfg(test)]
mod tests {
    use super::{SourceQuery, log_query};

    #[test]
    fn a_resumed_follow_reads_after_the_last_event_id() {
        let q = SourceQuery {
            after: Some("old".into()),
            tail: Some(10),
            ..SourceQuery::default()
        };
        let query = log_query(q, Some("resumed".into()), true);
        assert_eq!(query.after.as_deref(), Some("resumed"));
        assert!(query.follow);
        assert_eq!(
            query.limit,
            Some(ever_one_deploy_api::workload_target::LogQuery::MAX_LIMIT)
        );
        let plain = log_query(SourceQuery::default(), None, false);
        assert_eq!((plain.after, plain.follow), (None, false));
    }
}
