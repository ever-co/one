//! Searching hosting lines (spec 037 / H16 decision 8): the query grammar, a page of a
//! project's or a resource's stored lines newest first (keyset by `(ts, id)`, at most
//! [`MAX_PAGE`]), and the volume histogram.
//!
//! The grammar (`q`): words (prefix full text over the kept bodies), `"phrases"`, `-word`,
//! `level>=warn` (or `level:error`), `source:runtime`, `process:web`, `replica:2`,
//! `release:rel_…`, `stream:stderr`, `node:srv_…`, `status:5xx` (or `status:404`),
//! `path:/api/*`. No regular expressions. An unknown field or a bad value is refused.

use std::collections::HashMap;

use axum::extract::{Query, State};
use axum::{Json, Router, routing::get};
use ever_one_core::{OneError, WorkspaceId};
use ever_one_http_api::{ApiError, ApiResult, CurrentPrincipal};
use ever_one_logs_api::{Level, Source};
use ever_one_resources_api::slots::ScopeOf;
use ever_one_tenancy::ScopeFilter;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sqlx::Row;
use time::OffsetDateTime;
use time::format_description::well_known::Rfc3339;

use crate::Deps;

/// The most lines one page holds.
pub(crate) const MAX_PAGE: i64 = 500;

/// The smallest and largest histogram buckets, in seconds.
const MIN_BUCKET_S: i64 = 60;
const MAX_BUCKETS: i64 = 1_440;

/// The fields `q` filters on.
const FIELDS: &[&str] = &[
    "level", "source", "process", "replica", "release", "stream", "node", "status", "path",
];

/// A parsed `q`.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub(crate) struct Search {
    /// The full-text query (tsquery syntax, lexemes already normalised), when there are words.
    pub(crate) text: Option<String>,
    pub(crate) min_rank: Option<i16>,
    pub(crate) level: Option<String>,
    pub(crate) source: Option<String>,
    /// A `LIKE` pattern over `process_key` (`<process>/<replica>`).
    pub(crate) process_key: Option<String>,
    pub(crate) release: Option<String>,
    pub(crate) stream: Option<String>,
    pub(crate) node: Option<String>,
    /// A `LIKE` pattern over `attributes->>'status'`.
    pub(crate) status: Option<String>,
    /// A `LIKE` pattern over `route`.
    pub(crate) path: Option<String>,
}

/// The lexemes of `word` as the `simple` configuration makes them: lower case, split on
/// anything that is not a letter or a digit.
fn lexemes(word: &str) -> Vec<String> {
    word.split(|c: char| !c.is_alphanumeric())
        .filter(|w| !w.is_empty())
        .map(str::to_lowercase)
        .collect()
}

/// `text` with `LIKE`'s own characters escaped.
fn like_escaped(text: &str) -> String {
    text.replace('\\', "\\\\")
        .replace('%', "\\%")
        .replace('_', "\\_")
}

/// Splits `q` into terms; a `"…"` is one term (its quotes kept), `-"…"` too.
fn terms(q: &str) -> Result<Vec<String>, String> {
    let mut out = Vec::new();
    let mut current = String::new();
    let mut quoted = false;
    for c in q.chars() {
        match c {
            '"' => {
                current.push(c);
                quoted = !quoted;
            }
            c if c.is_whitespace() && !quoted => {
                if !current.is_empty() {
                    out.push(std::mem::take(&mut current));
                }
            }
            c => current.push(c),
        }
    }
    if quoted {
        return Err("a phrase is not closed".into());
    }
    if !current.is_empty() {
        out.push(current);
    }
    Ok(out)
}

/// Parses `q`.
///
/// # Errors
/// An unknown field, a bad value, an unclosed phrase.
pub(crate) fn parse(q: &str) -> Result<Search, String> {
    let mut search = Search::default();
    let mut text: Vec<String> = Vec::new();
    let (mut process, mut replica): (Option<String>, Option<u32>) = (None, None);
    for term in terms(q)? {
        let (negated, body) = match term.strip_prefix('-') {
            Some(rest) if !rest.is_empty() => (true, rest),
            _ => (false, term.as_str()),
        };
        let field = body.starts_with("level>=")
            || body
                .split_once(':')
                .is_some_and(|(f, _)| FIELDS.contains(&f));
        if negated && field {
            return Err(format!("a field cannot be negated: {term:?}"));
        }
        if let Some(phrase) = body.strip_prefix('"').and_then(|b| b.strip_suffix('"')) {
            let words = lexemes(phrase);
            if !words.is_empty() {
                let joined = words.join(" <-> ");
                text.push(if negated {
                    format!("!({joined})")
                } else {
                    format!("({joined})")
                });
            }
            continue;
        }
        if let Some(level) = body.strip_prefix("level>=") {
            let level = Level::parse(level).ok_or_else(|| format!("unknown level {level:?}"))?;
            search.min_rank = Some(level.rank());
            continue;
        }
        if !negated && let Some((field, value)) = body.split_once(':') {
            match field {
                "level" => {
                    let level =
                        Level::parse(value).ok_or_else(|| format!("unknown level {value:?}"))?;
                    search.level = Some(level.as_str().to_owned());
                }
                "source" => {
                    let source =
                        Source::parse(value).ok_or_else(|| format!("unknown source {value:?}"))?;
                    search.source = Some(source.as_str().to_owned());
                }
                "process" => process = Some(value.to_owned()),
                "replica" => {
                    replica = Some(
                        value
                            .parse()
                            .map_err(|_| format!("a replica is a number, not {value:?}"))?,
                    );
                }
                "release" => search.release = Some(value.to_owned()),
                "stream" => match value {
                    "stdout" | "stderr" => search.stream = Some(value.to_owned()),
                    _ => return Err(format!("a stream is stdout or stderr, not {value:?}")),
                },
                "node" => search.node = Some(value.to_owned()),
                "status" => search.status = Some(status_pattern(value)?),
                "path" => search.path = Some(like_escaped(value).replace('*', "%")),
                _ => return Err(format!("unknown field {field:?}")),
            }
            continue;
        }
        let words = lexemes(body);
        for w in words {
            text.push(if negated {
                format!("!{w}:*")
            } else {
                format!("{w}:*")
            });
        }
    }
    search.process_key = match (process, replica) {
        (None, None) => None,
        (Some(p), None) => Some(format!("{}/%", like_escaped(&p))),
        (None, Some(r)) => Some(format!("%/{r}")),
        (Some(p), Some(r)) => Some(format!("{}/{r}", like_escaped(&p))),
    };
    // A query of negations alone matches nothing in full text: it needs one positive term.
    if !text.is_empty() {
        if text.iter().all(|t| t.starts_with('!')) {
            return Err("a search needs one word that is not negated".into());
        }
        search.text = Some(text.join(" & "));
    }
    Ok(search)
}

/// `5xx` → `5__`, `404` → `404`.
fn status_pattern(value: &str) -> Result<String, String> {
    let bytes = value.as_bytes();
    let ok = bytes.len() == 3
        && (b'1'..=b'5').contains(&bytes[0])
        && bytes[1..]
            .iter()
            .all(|b| b.is_ascii_digit() || *b == b'x' || *b == b'X');
    if !ok {
        return Err(format!("a status is like 5xx or 404, not {value:?}"));
    }
    Ok(value.replace(['x', 'X'], "_"))
}

/// A search request: where, what and when.
#[derive(Debug, Default, Deserialize)]
pub(crate) struct LinesQuery {
    project: Option<String>,
    resource: Option<String>,
    q: Option<String>,
    since: Option<String>,
    until: Option<String>,
    limit: Option<i64>,
    cursor: Option<String>,
    interval: Option<String>,
    format: Option<String>,
}

#[derive(Debug, Serialize)]
pub(crate) struct LinesPage {
    items: Vec<Value>,
    next_cursor: Option<String>,
}

/// The routes, under `/v1/logs`.
pub(crate) fn routes() -> Router<Deps> {
    Router::new()
        .route("/lines", get(lines))
        .route("/lines/histogram", get(histogram))
        .route("/export", get(export))
}

/// The filters every search binds, in this order, from `$1`. Every statement here is this text
/// and other constants: no value is spliced in, every one is bound (`AssertSqlSafe` below).
pub(crate) const FILTERS: &str = "workspace_id = $1
            AND ($2::text IS NULL OR project_id = $2)
            AND ($3::text IS NULL OR resource_id = $3)
            AND ($4::timestamptz IS NULL OR ts >= $4)
            AND ($5::timestamptz IS NULL OR ts < $5)
            AND ($6::text IS NULL OR (message IS NOT NULL AND search @@ to_tsquery('simple', $6)))
            AND ($7::smallint IS NULL OR level_rank >= $7)
            AND ($8::text IS NULL OR level = $8)
            AND ($9::text IS NULL OR source = $9)
            AND ($10::text IS NULL OR process_key LIKE $10)
            AND ($11::text IS NULL OR release_id = $11)
            AND ($12::text IS NULL OR stream = $12)
            AND ($13::text IS NULL OR node_id = $13)
            AND ($14::text IS NULL OR attributes->>'status' LIKE $14)
            AND ($15::text IS NULL OR route LIKE $15)";

/// Who reads what: the workspace, the project and resource asked for, and the scope filter.
struct Scope {
    workspace: WorkspaceId,
    project_id: Option<String>,
    resource_id: Option<String>,
    filter: ScopeFilter,
    passes: HashMap<String, bool>,
}

impl Scope {
    async fn open(
        deps: &Deps,
        p: &ever_one_core::Principal,
        q: &LinesQuery,
    ) -> ApiResult<(Self, Search, Option<OffsetDateTime>, Option<OffsetDateTime>)> {
        let (access, _, project) = crate::reader(deps, p, q.project.as_deref()).await?;
        let filter = deps
            .tenancy
            .visible(p, access.workspace, "logs:read")
            .await?;
        let search = parse(q.q.as_deref().unwrap_or("")).map_err(ApiError::invalid)?;
        let since = crate::parse_time(q.since.as_deref());
        let until = crate::parse_time(q.until.as_deref());
        if let (Some(s), Some(u)) = (since, until)
            && s > u
        {
            return Err(ApiError::invalid("since is after until"));
        }
        Ok((
            Self {
                workspace: access.workspace,
                project_id: project.map(|p| p.id),
                resource_id: q.resource.clone().filter(|r| !r.is_empty()),
                filter,
                passes: HashMap::new(),
            },
            search,
            since,
            until,
        ))
    }

    /// Whether a line of `resource` may be shown (one catalog read per resource).
    async fn passes(&mut self, deps: &Deps, resource: Option<&str>) -> Result<bool, OneError> {
        if matches!(self.filter, ScopeFilter::All) {
            return Ok(true);
        }
        let Some(resource) = resource else {
            return Ok(false);
        };
        if let Some(passes) = self.passes.get(resource) {
            return Ok(*passes);
        }
        let passes = deps
            .catalog
            .access_scope(self.workspace, ScopeOf::Resource(resource))
            .await?
            .is_some_and(|scope| self.filter.matches(&scope));
        self.passes.insert(resource.to_owned(), passes);
        Ok(passes)
    }
}

macro_rules! bind_filters {
    ($query:expr, $scope:expr, $search:expr, $since:expr, $until:expr) => {
        $query
            .bind($scope.workspace.to_string())
            .bind($scope.project_id.as_deref())
            .bind($scope.resource_id.as_deref())
            .bind($since)
            .bind($until)
            .bind($search.text.as_deref())
            .bind($search.min_rank)
            .bind($search.level.as_deref())
            .bind($search.source.as_deref())
            .bind($search.process_key.as_deref())
            .bind($search.release.as_deref())
            .bind($search.stream.as_deref())
            .bind($search.node.as_deref())
            .bind($search.status.as_deref())
            .bind($search.path.as_deref())
    };
}

async fn lines(
    State(deps): State<Deps>,
    CurrentPrincipal(p): CurrentPrincipal,
    Query(q): Query<LinesQuery>,
) -> ApiResult<Json<LinesPage>> {
    let (mut scope, search, since, until) = Scope::open(&deps, &p, &q).await?;
    let limit = q.limit.unwrap_or(100).clamp(1, MAX_PAGE);
    let cursor = q.cursor.as_deref().and_then(crate::decode_cursor);
    let sql = format!(
        "SELECT * FROM p_logs.lines WHERE {FILTERS}
            AND ($16::timestamptz IS NULL OR (ts, id) < ($16, $17))
          ORDER BY ts DESC, id DESC LIMIT $18"
    );
    let rows = bind_filters!(
        sqlx::query(sqlx::AssertSqlSafe(sql.clone())),
        scope,
        search,
        since,
        until
    )
    .bind(cursor.as_ref().map(|c| c.0))
    .bind(cursor.as_ref().map(|c| c.1.clone()))
    .bind(limit + 1)
    .fetch_all(&deps.pool)
    .await
    .map_err(crate::api)?;
    let more = i64::try_from(rows.len()).unwrap_or(i64::MAX) > limit;
    let mut items = Vec::new();
    let mut last = None;
    for row in rows.iter().take(usize::try_from(limit).unwrap_or(0)) {
        let ts: OffsetDateTime = row.try_get("ts").map_err(crate::api)?;
        let id: String = row.try_get("id").map_err(crate::api)?;
        last = Some((ts, id));
        let resource: Option<String> = row.try_get("resource_id").map_err(crate::api)?;
        if !scope.passes(&deps, resource.as_deref()).await? {
            continue;
        }
        items.push(line_json(row).map_err(crate::api)?);
    }
    let next_cursor = more
        .then_some(last)
        .flatten()
        .map(|(ts, id)| crate::encode_cursor(ts, &id));
    Ok(Json(LinesPage { items, next_cursor }))
}

/// One stored line as the API shows it.
fn line_json(r: &sqlx::postgres::PgRow) -> Result<Value, sqlx::Error> {
    let ts: OffsetDateTime = r.try_get("ts")?;
    Ok(json!({
        "id": r.try_get::<String, _>("id")?,
        "timestamp": ts.format(&Rfc3339).unwrap_or_default(),
        "level": r.try_get::<String, _>("level")?,
        "source": r.try_get::<String, _>("source")?,
        "environmentId": r.try_get::<Option<String>, _>("environment_id")?,
        "resourceId": r.try_get::<Option<String>, _>("resource_id")?,
        "processKey": r.try_get::<Option<String>, _>("process_key")?,
        "releaseId": r.try_get::<Option<String>, _>("release_id")?,
        "targetId": r.try_get::<Option<String>, _>("target_id")?,
        "nodeId": r.try_get::<Option<String>, _>("node_id")?,
        "stream": r.try_get::<Option<String>, _>("stream")?,
        "route": r.try_get::<String, _>("route")?,
        "requestId": r.try_get::<String, _>("request_id")?,
        "attributes": r.try_get::<Option<Value>, _>("attributes")?,
        "message": r.try_get::<Option<String>, _>("message")?,
    }))
}

/// `1m`, `5m`, `1h`, `1d` → seconds.
fn interval_s(text: &str) -> Option<i64> {
    let unit = text.chars().last()?;
    let n = &text[..text.len() - unit.len_utf8()];
    let n: i64 = n.parse().ok().filter(|n| *n > 0)?;
    let unit = match unit {
        's' => 1,
        'm' => 60,
        'h' => 3_600,
        'd' => 86_400,
        _ => return None,
    };
    n.checked_mul(unit)
}

async fn histogram(
    State(deps): State<Deps>,
    CurrentPrincipal(p): CurrentPrincipal,
    Query(q): Query<LinesQuery>,
) -> ApiResult<Json<Value>> {
    let (scope, search, since, until) = Scope::open(&deps, &p, &q).await?;
    // A histogram reads a whole range: only where every line may be shown, or one resource.
    if !matches!(scope.filter, ScopeFilter::All) && scope.resource_id.is_none() {
        return Err(ApiError::invalid(
            "name a resource: your access reaches part of this workspace",
        ));
    }
    let mut scope = scope;
    if let Some(resource) = scope.resource_id.clone()
        && !scope.passes(&deps, Some(&resource)).await?
    {
        return Err(OneError::not_found("resource").into());
    }
    let until = until.unwrap_or_else(OffsetDateTime::now_utc);
    let since = since.unwrap_or(until - time::Duration::hours(1));
    let span = (until - since).whole_seconds().max(1);
    let asked = q.interval.as_deref().map_or(Some(60), interval_s);
    let step = asked
        .ok_or_else(|| ApiError::invalid("an interval is like 1m, 5m, 1h"))?
        .max(MIN_BUCKET_S)
        .max(span / MAX_BUCKETS);
    let sql = format!(
        "SELECT to_timestamp((floor(extract(epoch FROM ts) / $16::bigint) * $16::bigint)::double precision) AS bucket,
                count(*) AS lines, count(*) FILTER (WHERE level_rank >= 30) AS problems
           FROM p_logs.lines WHERE {FILTERS}
          GROUP BY 1 ORDER BY 1"
    );
    let rows = bind_filters!(
        sqlx::query(sqlx::AssertSqlSafe(sql.clone())),
        scope,
        search,
        Some(since),
        Some(until)
    )
    .bind(step)
    .fetch_all(&deps.pool)
    .await
    .map_err(crate::api)?;
    let mut buckets = Vec::new();
    for row in rows {
        let at: OffsetDateTime = row.try_get("bucket").map_err(crate::api)?;
        buckets.push(json!({
            "at": at.format(&Rfc3339).unwrap_or_default(),
            "lines": row.try_get::<i64, _>("lines").map_err(crate::api)?,
            "problems": row.try_get::<i64, _>("problems").map_err(crate::api)?,
        }));
    }
    Ok(Json(json!({ "interval_s": step, "buckets": buckets })))
}

/// The most an export streams.
const MAX_EXPORT_BYTES: usize = 1 << 30;

/// Lines an export reads at a time.
const EXPORT_PAGE: i64 = 1_000;

/// One line of an export: a JSON object, or `<ts> <level> <process> <message>`.
fn export_line(row: &sqlx::postgres::PgRow, ndjson: bool) -> Result<String, sqlx::Error> {
    let value = line_json(row)?;
    if ndjson {
        return Ok(format!("{value}\n"));
    }
    let text = |key: &str| value[key].as_str().unwrap_or("").to_owned();
    // A folded record's continuation lines stay with it, indented.
    Ok(format!(
        "{} {} {} {}\n",
        text("timestamp"),
        text("level"),
        text("processKey"),
        text("message").replace('\n', "\n  ")
    ))
}

/// `GET /v1/logs/export?format=ndjson|text`: the lines a search finds, oldest first, at
/// most 1 GiB, streamed a page at a time. A scope that reaches part of the workspace exports
/// one resource.
async fn export(
    State(deps): State<Deps>,
    CurrentPrincipal(p): CurrentPrincipal,
    Query(q): Query<LinesQuery>,
) -> ApiResult<axum::response::Response> {
    let ndjson = match q.format.as_deref().unwrap_or("ndjson") {
        "ndjson" => true,
        "text" => false,
        _ => return Err(ApiError::invalid("format is ndjson or text")),
    };
    let (mut scope, search, since, until) = Scope::open(&deps, &p, &q).await?;
    if !matches!(scope.filter, ScopeFilter::All) {
        let Some(resource) = scope.resource_id.clone() else {
            return Err(ApiError::invalid(
                "name a resource: your access reaches part of this workspace",
            ));
        };
        if !scope.passes(&deps, Some(&resource)).await? {
            return Err(OneError::not_found("resource").into());
        }
    }
    let (tx, rx) = tokio::sync::mpsc::channel::<Result<String, std::io::Error>>(4);
    tokio::spawn(async move {
        let sql = format!(
            "SELECT * FROM p_logs.lines WHERE {FILTERS}
                AND ($16::timestamptz IS NULL OR (ts, id) > ($16, $17))
              ORDER BY ts, id LIMIT $18"
        );
        let mut after: Option<(OffsetDateTime, String)> = None;
        let mut sent = 0_usize;
        loop {
            let rows = match bind_filters!(
                sqlx::query(sqlx::AssertSqlSafe(sql.clone())),
                scope,
                search,
                since,
                until
            )
            .bind(after.as_ref().map(|a| a.0))
            .bind(after.as_ref().map(|a| a.1.clone()))
            .bind(EXPORT_PAGE)
            .fetch_all(&deps.pool)
            .await
            {
                Ok(rows) => rows,
                Err(e) => {
                    let _ = tx.send(Err(std::io::Error::other(e.to_string()))).await;
                    return;
                }
            };
            let mut chunk = String::new();
            for row in &rows {
                let (Ok(ts), Ok(id)) = (row.try_get("ts"), row.try_get::<String, _>("id")) else {
                    return;
                };
                after = Some((ts, id));
                let Ok(line) = export_line(row, ndjson) else {
                    return;
                };
                if sent + chunk.len() + line.len() > MAX_EXPORT_BYTES {
                    let _ = tx.send(Ok(chunk)).await;
                    return;
                }
                chunk.push_str(&line);
            }
            sent += chunk.len();
            if !chunk.is_empty() && tx.send(Ok(chunk)).await.is_err() {
                return;
            }
            if i64::try_from(rows.len()).unwrap_or(0) < EXPORT_PAGE {
                return;
            }
        }
    });
    let body = axum::body::Body::from_stream(tokio_stream::wrappers::ReceiverStream::new(rx));
    let (kind, name) = if ndjson {
        ("application/x-ndjson", "logs.ndjson")
    } else {
        ("text/plain; charset=utf-8", "logs.txt")
    };
    axum::response::Response::builder()
        .header(axum::http::header::CONTENT_TYPE, kind)
        .header(
            axum::http::header::CONTENT_DISPOSITION,
            format!("attachment; filename=\"{name}\""),
        )
        .body(body)
        .map_err(|_| ApiError::internal())
}

#[cfg(test)]
mod tests {
    use super::{interval_s, parse, status_pattern};

    #[test]
    fn every_operator_of_the_grammar_parses() {
        let s = parse(
            r#"timeout "connection reset" -health level>=warn source:runtime process:web replica:2 release:rel_1 stream:stderr node:srv_1 status:5xx path:/api/*"#,
        )
        .unwrap();
        assert_eq!(
            s.text.as_deref(),
            Some("timeout:* & (connection <-> reset) & !health:*")
        );
        assert_eq!(s.min_rank, Some(30));
        assert_eq!(s.source.as_deref(), Some("runtime"));
        assert_eq!(s.process_key.as_deref(), Some("web/2"));
        assert_eq!(s.release.as_deref(), Some("rel_1"));
        assert_eq!(s.stream.as_deref(), Some("stderr"));
        assert_eq!(s.node.as_deref(), Some("srv_1"));
        assert_eq!(s.status.as_deref(), Some("5__"));
        assert_eq!(s.path.as_deref(), Some("/api/%"));
        assert_eq!(
            parse("level:error").unwrap().level.as_deref(),
            Some("error")
        );
        assert_eq!(
            parse("process:my_app").unwrap().process_key.as_deref(),
            Some("my\\_app/%")
        );
        assert_eq!(
            parse("replica:0").unwrap().process_key.as_deref(),
            Some("%/0")
        );
        assert_eq!(parse("").unwrap(), super::Search::default());
    }

    #[test]
    fn words_are_lexemes_and_nothing_reaches_the_query_syntax() {
        let s = parse("Fra-1 a&b !x (y) 'z' 你好").unwrap();
        assert_eq!(
            s.text.as_deref(),
            Some("fra:* & 1:* & a:* & b:* & x:* & y:* & z:* & 你好:*")
        );
    }

    #[test]
    fn bad_queries_are_refused() {
        for q in [
            "level>=loud",
            "colour:red",
            "replica:two",
            "stream:stdin",
            "status:9xx",
            "status:50",
            "\"open",
            "-alone",
            "source:somewhere",
            "-level:error",
            "-level>=warn",
        ] {
            assert!(parse(q).is_err(), "{q}");
        }
        assert!(status_pattern("404").is_ok());
    }

    #[test]
    fn intervals_read_as_seconds() {
        assert_eq!(interval_s("1m"), Some(60));
        assert_eq!(interval_s("5m"), Some(300));
        assert_eq!(interval_s("1h"), Some(3_600));
        assert_eq!(interval_s("0m"), None);
        assert_eq!(interval_s("m"), None);
        assert_eq!(interval_s(""), None);
        assert_eq!(interval_s("1你"), None);
    }
}
