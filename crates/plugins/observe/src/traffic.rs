//! `GET /v1/observe/traffic/top` (spec 037 / H16 decision 21): one host's most asked
//! paths, most frequent referrer hosts or countries over a range, summed from the hours the
//! store keeps (the hour `from` falls in counts). Reading needs `observe:read` anywhere in the
//! workspace; a store never answers with another workspace's hosts.

use axum::extract::{Query, State};
use axum::{Json, Router, routing::get};
use ever_one_core::{OneError, WorkspaceId};
use ever_one_http_api::{ApiResult, CurrentPrincipal};
use ever_one_metrics_api::traffic::MAX_TOP;
use ever_one_metrics_api::{TopKind, TopQuery, TopRow};
use ever_one_tenancy::Access;
use serde::{Deserialize, Serialize};
use time::OffsetDateTime;
use time::format_description::well_known::Rfc3339;

use crate::Deps;

/// The range read when none is given.
const DEFAULT_RANGE: time::Duration = time::Duration::hours(24);

/// The keys answered when no limit is given.
const DEFAULT_LIMIT: usize = 20;

/// The route, under `/v1/observe`.
pub(crate) fn routes() -> Router<Deps> {
    Router::new().route("/traffic/top", get(top))
}

/// What a top list asks for (the REST query and the action's input).
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Ask {
    host: String,
    #[serde(default)]
    kind: Option<String>,
    #[serde(default)]
    from: Option<String>,
    #[serde(default)]
    to: Option<String>,
    #[serde(default)]
    limit: Option<usize>,
}

/// The answer.
#[derive(Debug, Serialize)]
struct Answer {
    host: String,
    kind: TopKind,
    #[serde(with = "time::serde::rfc3339")]
    from: OffsetDateTime,
    #[serde(with = "time::serde::rfc3339")]
    to: OffsetDateTime,
    items: Vec<TopRow>,
}

fn moment(name: &str, value: Option<&str>) -> Result<Option<OffsetDateTime>, OneError> {
    value
        .map(|v| {
            OffsetDateTime::parse(v, &Rfc3339)
                .map_err(|_| OneError::invalid(format!("invalid-{name}: an RFC 3339 time")))
        })
        .transpose()
}

/// The query `ask` makes of `workspace` at `now`.
fn query_of(workspace: WorkspaceId, ask: &Ask, now: OffsetDateTime) -> Result<TopQuery, OneError> {
    let kind = match ask.kind.as_deref() {
        None => TopKind::Path,
        Some(k) => TopKind::parse(k)
            .ok_or_else(|| OneError::invalid("invalid-kind: `path`, `referrer` or `country`"))?,
    };
    let to = moment("to", ask.to.as_deref())?.unwrap_or(now);
    let from = moment("from", ask.from.as_deref())?.unwrap_or(to - DEFAULT_RANGE);
    Ok(TopQuery {
        workspace,
        host: ask.host.trim().to_ascii_lowercase(),
        kind,
        from,
        to,
        limit: ask
            .limit
            .unwrap_or(DEFAULT_LIMIT)
            .min(MAX_TOP.saturating_add(1)),
    })
}

async fn top(
    State(deps): State<Deps>,
    CurrentPrincipal(p): CurrentPrincipal,
    Query(ask): Query<Ask>,
) -> ApiResult<Json<Answer>> {
    let access = Access::require_anywhere(&deps.pool, &deps.tenancy, &p, "observe:read").await?;
    Ok(Json(top_in(&deps, access.workspace, &ask).await?))
}

/// One host's top list of `workspace` (the REST route's and the action's).
///
/// # Errors
/// A bad query; the store's failures.
async fn top_in(deps: &Deps, workspace: WorkspaceId, ask: &Ask) -> Result<Answer, OneError> {
    let query = query_of(workspace, ask, OffsetDateTime::now_utc())?;
    query.validate()?;
    let items = deps.stores.top(&query).await?;
    Ok(Answer {
        host: query.host,
        kind: query.kind,
        from: query.from,
        to: query.to,
        items,
    })
}

/// [`top_in`] as JSON, for the action.
///
/// # Errors
/// As [`top_in`].
pub(crate) async fn top_value(
    deps: &Deps,
    workspace: WorkspaceId,
    ask: &Ask,
) -> Result<serde_json::Value, OneError> {
    serde_json::to_value(top_in(deps, workspace, ask).await?).map_err(OneError::internal)
}

#[cfg(test)]
mod tests {
    use time::macros::datetime;

    use super::{Ask, TopKind, query_of};

    fn ask(host: &str) -> Ask {
        Ask {
            host: host.into(),
            kind: None,
            from: None,
            to: None,
            limit: None,
        }
    }

    #[test]
    fn an_ask_becomes_a_query() {
        let ws = ever_one_core::WorkspaceId::new();
        let now = datetime!(2026-11-29 12:00 UTC);
        let q = query_of(ws, &ask(" Shop.Example.com "), now).unwrap();
        assert_eq!(q.host, "shop.example.com");
        assert_eq!(q.kind, TopKind::Path);
        assert_eq!((q.from, q.to), (datetime!(2026-11-28 12:00 UTC), now));
        assert_eq!(q.limit, 20);
        let q = query_of(
            ws,
            &Ask {
                kind: Some("country".into()),
                from: Some("2026-11-29T10:00:00Z".into()),
                limit: Some(5),
                ..ask("a.test")
            },
            now,
        )
        .unwrap();
        assert_eq!(
            (q.kind, q.from, q.limit),
            (TopKind::Country, datetime!(2026-11-29 10:00 UTC), 5)
        );
        assert!(
            query_of(
                ws,
                &Ask {
                    kind: Some("ip".into()),
                    ..ask("a.test")
                },
                now
            )
            .is_err()
        );
        assert!(
            query_of(
                ws,
                &Ask {
                    from: Some("yesterday".into()),
                    ..ask("a.test")
                },
                now
            )
            .is_err()
        );
        let wide = query_of(
            ws,
            &Ask {
                limit: Some(10_000),
                ..ask("a.test")
            },
            now,
        )
        .unwrap();
        assert!(wide.validate().is_err(), "past 50 is refused, not cut");
    }
}
