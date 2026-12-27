//! Hosting log lines (spec 037 / H16 decisions 5, 7 and 9): the records that carry a
//! `resourceId` go to `p_logs.lines`, partitioned by retention class, under the
//! installation's body mode and the workspace's narrowing, and within the workspace's rate.
//!
//! - **Bodies (R79, decision 5).** `ONE_LOGS_RETAIN_BODIES` is `0`, `1` or `hosting`; `hosting`
//!   keeps the bodies of hosting records and never a Zero record's (the plugin's settings say the
//!   same with `retain_bodies` and `retain_hosting_bodies`). A workspace's `retain_bodies = off`
//!   narrows either to none. Content is refused in every mode, as for Zero records.
//! - **Retention (decision 7).** A class is the days its lines are kept (7, 14, 30,
//!   90, 365), one partition each; `logs.prune` deletes each class's expired lines in slices.
//!   Day partitions (dropped whole) wait for a way to run DDL as the schema's owner in the role
//!   modes.
//! - **Rate (decision 9).** At most `lines_per_minute` lines per workspace per minute on this
//!   replica of the server; the lines over it are dropped and, once the minute is over, replaced
//!   by one `system` record per project ("N lines dropped: rate limit").

use std::collections::BTreeMap;
use std::sync::Mutex;

use ever_one_core::{OneError, WorkspaceId};
use ever_one_logs_api::{Level, LogEntry, Source};
use ever_one_project_registry_api::ProjectRef;
use serde_json::{Value, json};
use time::{Duration, OffsetDateTime};

/// The retention classes, in days.
pub(crate) const CLASSES: [i16; 5] = [7, 14, 30, 90, 365];

/// Which bodies the installation keeps (decision 5).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub(crate) enum Bodies {
    /// None.
    #[default]
    Off,
    /// Every record's the source may keep.
    On,
    /// Only hosting records' (those with a `resourceId`).
    Hosting,
}

impl Bodies {
    /// Reads `0`, `1`, `hosting` (and `true`/`false`, which a stored setting may hold).
    #[must_use]
    pub(crate) fn parse(text: &str) -> Option<Self> {
        match text.trim().to_ascii_lowercase().as_str() {
            "0" | "false" | "off" | "" => Some(Self::Off),
            "1" | "true" | "on" => Some(Self::On),
            "hosting" => Some(Self::Hosting),
            _ => None,
        }
    }
}

/// The class a retention of `days` falls in: the smallest that keeps them, at most a year.
#[must_use]
pub(crate) fn class_of(days: i64) -> i16 {
    CLASSES
        .iter()
        .copied()
        .find(|c| i64::from(*c) >= days)
        .unwrap_or(365)
}

/// Lines deleted per statement by the prune: short transactions while ingest goes on.
const PRUNE_SLICE: i64 = 5_000;

/// Deletes each class's lines older than the class at `now`, in slices; how many went.
///
/// # Errors
/// Storage failures.
pub(crate) async fn delete_expired(
    pool: &ever_one_db::PgPool,
    now: OffsetDateTime,
) -> Result<u64, OneError> {
    let mut gone = 0;
    for class in CLASSES {
        let before = now - Duration::days(i64::from(class));
        // At most 200 slices an hour per class: a backlog drains over the next runs.
        for _ in 0..200 {
            let done = sqlx::query(
                "DELETE FROM p_logs.lines
                  WHERE retention_class = $1 AND (ts, id) IN (
                        SELECT ts, id FROM p_logs.lines
                         WHERE retention_class = $1 AND ts < $2
                         ORDER BY ts LIMIT $3)",
            )
            .bind(class)
            .bind(before)
            .bind(PRUNE_SLICE)
            .execute(pool)
            .await
            .map_err(super::pg)?
            .rows_affected();
            gone += done;
            if done == 0 {
                break;
            }
        }
    }
    Ok(gone)
}

/// How many lines a workspace sent in one minute, and what was dropped of them by project.
#[derive(Debug, Default)]
struct Minute {
    at: i64,
    used: u64,
    dropped: BTreeMap<String, u64>,
}

/// The per-workspace rate (decision 9), on this replica of the server.
#[derive(Debug, Default)]
pub(crate) struct RateLimiter {
    minutes: Mutex<BTreeMap<WorkspaceId, Minute>>,
}

/// What the rate let through, and the drop records of minutes that are over.
#[derive(Debug, Default)]
pub(crate) struct Admitted {
    /// How many of the batch's lines may be kept (the first ones).
    pub(crate) keep: usize,
    /// The earlier minutes' drops, by project: (project, minute start, how many).
    pub(crate) dropped: Vec<(String, OffsetDateTime, u64)>,
}

impl RateLimiter {
    /// Admits `lines` lines of project `project` (its id) for `workspace` at `now` under `limit` lines a minute
    /// (`None`: no limit).
    pub(crate) fn admit(
        &self,
        workspace: WorkspaceId,
        project: &str,
        lines: usize,
        limit: Option<u64>,
        now: OffsetDateTime,
    ) -> Admitted {
        let minute = now.unix_timestamp().div_euclid(60);
        let mut minutes = self
            .minutes
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let state = minutes.entry(workspace).or_default();
        let mut out = Admitted::default();
        if state.at != minute {
            let at = OffsetDateTime::from_unix_timestamp(state.at * 60).unwrap_or(now);
            for (p, n) in std::mem::take(&mut state.dropped) {
                out.dropped.push((p, at, n));
            }
            state.at = minute;
            state.used = 0;
        }
        let asked = u64::try_from(lines).unwrap_or(u64::MAX);
        let room = limit.map_or(asked, |l| l.saturating_sub(state.used));
        let keep = asked.min(room);
        state.used += keep;
        if keep < asked {
            *state.dropped.entry(project.to_owned()).or_insert(0) += asked - keep;
        }
        out.keep = usize::try_from(keep).unwrap_or(lines);
        out
    }

    /// The drops of every minute that is over at `now` (the hourly flush).
    pub(crate) fn flush(
        &self,
        now: OffsetDateTime,
    ) -> Vec<(WorkspaceId, String, OffsetDateTime, u64)> {
        let minute = now.unix_timestamp().div_euclid(60);
        let mut minutes = self
            .minutes
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let mut out = Vec::new();
        for (ws, state) in minutes.iter_mut() {
            if state.at == minute {
                continue;
            }
            let at = OffsetDateTime::from_unix_timestamp(state.at * 60).unwrap_or(now);
            for (p, n) in std::mem::take(&mut state.dropped) {
                out.push((*ws, p, at, n));
            }
        }
        minutes.retain(|_, s| s.at == minute || !s.dropped.is_empty());
        out
    }
}

/// The record that stands for a minute's dropped lines (decision 9): platform text, no body of
/// anyone's, so it is kept whatever the body mode.
#[must_use]
pub(crate) fn dropped_record(at: OffsetDateTime, count: u64) -> LogEntry {
    LogEntry {
        id: None,
        request_id: String::new(),
        route: String::new(),
        tier: String::new(),
        cache_hit: false,
        provenance: ever_one_logs_api::Provenance::default(),
        timestamp: at,
        level: Level::Warn,
        source: Source::System,
        deployment_id: None,
        env: None,
        message: Some(format!("{count} lines dropped: rate limit")),
        attributes: Some(BTreeMap::from([
            ("dropped".to_owned(), json!(count)),
            ("reason".to_owned(), json!("rate_limit")),
        ])),
        replay: None,
        degradation: None,
        hosting: ever_one_logs_api::Hosting::default(),
    }
}

/// A workspace's `retain_bodies` narrowing: `true` when it is `off`.
///
/// # Errors
/// Storage failures.
pub(crate) async fn bodies_off(
    pool: &ever_one_db::PgPool,
    workspace: WorkspaceId,
) -> Result<bool, OneError> {
    let mode: Option<String> =
        sqlx::query_scalar("SELECT retain_bodies FROM p_logs.settings WHERE workspace_id = $1")
            .bind(workspace.to_string())
            .fetch_optional(pool)
            .await
            .map_err(super::pg)?;
    Ok(mode.as_deref() == Some("off"))
}

/// One statement's worth of hosting lines (each row names its project: a drop record may be
/// another project's).
#[derive(Default)]
struct LineRows {
    id: Vec<String>,
    ts: Vec<OffsetDateTime>,
    project_id: Vec<String>,
    environment_id: Vec<Option<String>>,
    resource_id: Vec<Option<String>>,
    process_key: Vec<Option<String>>,
    release_id: Vec<Option<String>>,
    target_id: Vec<Option<String>>,
    node_id: Vec<Option<String>>,
    deployment_id: Vec<Option<String>>,
    stream: Vec<Option<&'static str>>,
    level: Vec<&'static str>,
    level_rank: Vec<i16>,
    source: Vec<&'static str>,
    route: Vec<String>,
    request_id: Vec<String>,
    attributes: Vec<Option<Value>>,
    message: Vec<Option<String>>,
}

impl LineRows {
    fn push(&mut self, id: String, project: &str, e: &LogEntry) {
        self.id.push(id);
        self.ts.push(e.timestamp);
        self.project_id.push(project.to_owned());
        self.environment_id.push(e.env.clone());
        self.resource_id.push(e.hosting.resource_id.clone());
        self.process_key.push(e.hosting.process_key.clone());
        self.release_id.push(e.hosting.release_id.clone());
        self.target_id.push(e.hosting.target_id.clone());
        self.node_id.push(e.hosting.node_id.clone());
        self.deployment_id.push(e.deployment_id.clone());
        self.stream
            .push(e.hosting.stream.map(ever_one_logs_api::Stream::as_str));
        self.level.push(e.level.as_str());
        self.level_rank.push(e.level.rank());
        self.source.push(e.source.as_str());
        self.route.push(e.route.clone());
        self.request_id.push(e.request_id.clone());
        self.attributes.push(
            e.attributes
                .as_ref()
                .and_then(|a| serde_json::to_value(a).ok()),
        );
        self.message.push(e.message.clone());
    }

    fn is_empty(&self) -> bool {
        self.id.is_empty()
    }

    async fn insert(
        self,
        tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
        workspace: WorkspaceId,
        class: i16,
    ) -> Result<(), OneError> {
        sqlx::query(
            "INSERT INTO p_logs.lines
                (id, retention_class, ts, workspace_id, project_id, environment_id, resource_id,
                 process_key, release_id, target_id, node_id, deployment_id, stream, level,
                 level_rank, source, route, request_id, attributes, message)
             SELECT r.id, $1, r.ts, $2, r.project_id, r.environment_id, r.resource_id,
                    r.process_key, r.release_id, r.target_id, r.node_id, r.deployment_id,
                    r.stream, r.level, r.level_rank, r.source, r.route, r.request_id,
                    r.attributes, r.message
               FROM UNNEST($3::text[], $4::timestamptz[], $5::text[], $6::text[], $7::text[],
                           $8::text[], $9::text[], $10::text[], $11::text[], $12::text[],
                           $13::text[], $14::text[], $15::smallint[], $16::text[], $17::text[],
                           $18::text[], $19::jsonb[], $20::text[])
                 AS r(id, ts, project_id, environment_id, resource_id, process_key, release_id,
                      target_id, node_id, deployment_id, stream, level, level_rank, source,
                      route, request_id, attributes, message)",
        )
        .bind(class)
        .bind(workspace.to_string())
        .bind(self.id)
        .bind(self.ts)
        .bind(self.project_id)
        .bind(self.environment_id)
        .bind(self.resource_id)
        .bind(self.process_key)
        .bind(self.release_id)
        .bind(self.target_id)
        .bind(self.node_id)
        .bind(self.deployment_id)
        .bind(self.stream)
        .bind(self.level)
        .bind(self.level_rank)
        .bind(self.source)
        .bind(self.route)
        .bind(self.request_id)
        .bind(self.attributes)
        .bind(self.message)
        .execute(&mut **tx)
        .await
        .map_err(super::pg)?;
        Ok(())
    }
}

/// The class a deployment's hosting lines are kept in.
fn class_of_settings(settings: &super::Settings) -> i16 {
    class_of(
        settings
            .hosting_retention_days
            .unwrap_or(settings.retention_days),
    )
}

/// Stores a batch of hosting lines (decisions 3, 5, 7, 9): within the workspace's rate, bodies
/// under R79 and the workspace's narrowing, cut at 8 KiB with `attributes.truncated`, into the
/// workspace's class; then one `logs.appended { project, count }` on the project's topic
/// (the lines themselves stay off the hub). Lines older than their class or more than a day
/// ahead are not kept.
///
/// # Errors
/// Storage failures.
pub(crate) async fn store(
    deps: &super::Deps,
    workspace: WorkspaceId,
    project: &ProjectRef,
    entries: Vec<LogEntry>,
) -> Result<(), OneError> {
    let now = OffsetDateTime::now_utc();
    let settings = &deps.settings;
    let class = class_of_settings(settings);
    let admitted = deps.rate.admit(
        workspace,
        &project.id,
        entries.len(),
        settings.lines_per_minute,
        now,
    );
    // Best-effort drains take the admitted lines before the body rules (decision 11).
    deps.drains
        .feed(
            &deps.pool,
            workspace,
            &project.id,
            &entries[..admitted.keep.min(entries.len())],
        )
        .await;
    let narrowed = bodies_off(&deps.pool, workspace).await?;
    let oldest = now - Duration::days(i64::from(class));
    let newest = now + Duration::days(1);
    let mut rows = LineRows::default();
    let mut count = 0_u64;
    for mut e in entries.into_iter().take(admitted.keep) {
        if e.timestamp < oldest || e.timestamp > newest {
            continue;
        }
        super::scrub_nuls(&mut e);
        let long = e
            .message
            .as_ref()
            .is_some_and(|m| m.len() > super::MAX_MESSAGE);
        let message = if narrowed {
            None
        } else {
            super::kept_message(settings, &e)
        };
        e.degradation = None;
        if long && message.is_some() {
            e.attributes
                .get_or_insert_with(BTreeMap::new)
                .insert("truncated".to_owned(), json!(true));
        }
        e.message = message;
        rows.push(super::line_id(), &project.id, &e);
        count += 1;
    }
    for (p, at, n) in admitted.dropped {
        let mut record = dropped_record(at, n);
        record.timestamp = at.max(oldest);
        rows.push(super::line_id(), &p, &record);
    }
    if rows.is_empty() {
        return Ok(());
    }
    let mut tx = deps.pool.begin().await.map_err(super::pg)?;
    rows.insert(&mut tx, workspace, class).await?;
    if count > 0 {
        ever_one_db::OutboxWriter::append(
            &mut tx,
            &ever_one_core::PendingEvent::new(
                format!("logs:{workspace}:{}", project.id),
                "logs.appended",
                json!({ "project": project.slug, "count": count }),
            ),
        )
        .await
        .map_err(OneError::from)?;
    }
    tx.commit().await.map_err(super::pg)?;
    Ok(())
}

/// The hourly part of `logs.prune` for hosting lines: expired lines deleted (decision 7), and the
/// rate's drops of minutes that are over written down (decision 9); how many lines went.
///
/// # Errors
/// Storage failures.
pub(crate) async fn prune(deps: &super::Deps, now: OffsetDateTime) -> Result<u64, OneError> {
    let dropped = delete_expired(&deps.pool, now).await?;
    let class = class_of_settings(&deps.settings);
    for (workspace, project, at, n) in deps.rate.flush(now) {
        let mut rows = LineRows::default();
        let record = dropped_record(at, n);
        rows.push(super::line_id(), &project, &record);
        let mut tx = deps.pool.begin().await.map_err(super::pg)?;
        rows.insert(&mut tx, workspace, class).await?;
        tx.commit().await.map_err(super::pg)?;
    }
    Ok(dropped)
}

#[cfg(test)]
mod tests {
    use ever_one_core::WorkspaceId;
    use time::macros::datetime;

    use super::{Bodies, RateLimiter, class_of};

    #[test]
    fn the_body_modes_read_and_allow() {
        assert_eq!(Bodies::parse("0"), Some(Bodies::Off));
        assert_eq!(Bodies::parse("1"), Some(Bodies::On));
        assert_eq!(Bodies::parse("hosting"), Some(Bodies::Hosting));
        assert_eq!(Bodies::parse("maybe"), None);
    }

    #[test]
    fn a_retention_falls_in_its_class() {
        assert_eq!(class_of(1), 7);
        assert_eq!(class_of(7), 7);
        assert_eq!(class_of(8), 14);
        assert_eq!(class_of(30), 30);
        assert_eq!(class_of(91), 365);
        assert_eq!(class_of(1000), 365);
    }

    #[test]
    fn the_rate_drops_past_the_limit_and_reports_after_the_minute() {
        let rate = RateLimiter::default();
        let ws = WorkspaceId::new();
        let shop = "prj_1";
        let at = datetime!(2026-11-23 10:00:05 UTC);
        assert_eq!(rate.admit(ws, shop, 4, Some(10), at).keep, 4);
        let second = rate.admit(ws, shop, 10, Some(10), at);
        assert_eq!(second.keep, 6);
        assert!(
            second.dropped.is_empty(),
            "reported once the minute is over"
        );
        let other = WorkspaceId::new();
        assert_eq!(
            rate.admit(other, shop, 10, Some(10), at).keep,
            10,
            "per workspace"
        );
        let next = rate.admit(ws, shop, 1, Some(10), datetime!(2026-11-23 10:01:00 UTC));
        assert_eq!(next.keep, 1);
        assert_eq!(next.dropped.len(), 1);
        assert_eq!(next.dropped[0].2, 4);
        assert_eq!(next.dropped[0].1, datetime!(2026-11-23 10:00 UTC));
        assert_eq!(rate.admit(ws, shop, 1000, None, at).keep, 1000, "no limit");
    }
}
