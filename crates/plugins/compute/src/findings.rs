//! Debounced host findings (spec 025 decision 17a).
//!
//! The agent sends its probe readings every 10 seconds as a `probes` event. For each probe this
//! keeps the run of readings that did not pass (`p_compute.host_findings`) and counts a finding
//! after 5 readings over at least 30 seconds ([`ever_one_node_proto::probe::debounce`]). A
//! finding that counts makes the node target `degraded`; when it counts and when it clears, the
//! server's reconcile program (spec H05's, `servers.reconcile_program`) is signalled `checkup`
//! and a `compute.node_checkup` event is written for the notification surfaces. A flapping probe
//! never counts.

use std::collections::HashMap;

use ever_one_core::{OneError, PendingEvent};
use ever_one_db::OutboxWriter;
use ever_one_node_proto::NodeSink;
use ever_one_node_proto::doctor::Status;
use ever_one_node_proto::frame::Event;
use ever_one_node_proto::probe::{self, Change, Readings, Standing};
use serde_json::{Value, json};
use sqlx::Row as _;

use crate::{Deps, pg};

/// The signal a node's reconcile program receives.
pub(crate) const CHECKUP: &str = "checkup";

fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX))
}

fn status_of(text: &str) -> Status {
    serde_json::from_value(Value::String(text.to_owned())).unwrap_or(Status::Unknown)
}

fn text_of(status: Status) -> String {
    serde_json::to_value(status)
        .ok()
        .and_then(|v| v.as_str().map(str::to_owned))
        .unwrap_or_else(|| "unknown".to_owned())
}

/// The sink that takes `probes` events off every link.
pub(crate) struct Findings(pub(crate) Deps);

impl NodeSink for Findings {
    fn event(&self, server: &str, event: &Event) {
        if event.kind != probe::EVENT {
            return;
        }
        let Ok(readings) = serde_json::from_value::<Readings>(event.data.clone()) else {
            tracing::debug!(%server, "compute: a probes event that does not parse was left");
            return;
        };
        let (deps, server) = (self.0.clone(), server.to_owned());
        tokio::spawn(async move {
            if let Err(e) = apply(&deps, &server, &readings, now_ms()).await {
                tracing::warn!(%server, error = %e, "compute: probe readings were not recorded");
            }
        });
    }
}

/// What is kept for each probe of `server` that does not pass.
async fn standing(
    tx: &mut sqlx::PgConnection,
    server: &str,
) -> Result<HashMap<String, Standing>, OneError> {
    let mut out = HashMap::new();
    for r in sqlx::query(
        "SELECT probe, status, readings, counted,
                (extract(epoch FROM first_at) * 1000)::bigint AS first_ms,
                (extract(epoch FROM last_at) * 1000)::bigint AS last_ms
           FROM p_compute.host_findings WHERE server_id = $1",
    )
    .bind(server)
    .fetch_all(&mut *tx)
    .await
    .map_err(pg)?
    {
        let ms = |name: &str| -> Result<u64, OneError> {
            let v: i64 = r.try_get(name).map_err(pg)?;
            Ok(u64::try_from(v).unwrap_or(0))
        };
        out.insert(
            r.try_get("probe").map_err(pg)?,
            Standing {
                status: status_of(&r.try_get::<String, _>("status").map_err(pg)?),
                readings: u32::try_from(r.try_get::<i32, _>("readings").map_err(pg)?).unwrap_or(0),
                first_at_ms: ms("first_ms")?,
                last_at_ms: ms("last_ms")?,
                counted: r.try_get("counted").map_err(pg)?,
            },
        );
    }
    Ok(out)
}

/// Writes a probe's next standing (`None`: it passes, nothing is kept).
async fn keep(
    tx: &mut sqlx::PgConnection,
    server: &str,
    reading: &probe::Reading,
    next: Option<&Standing>,
) -> Result<(), OneError> {
    let Some(next) = next else {
        sqlx::query("DELETE FROM p_compute.host_findings WHERE server_id = $1 AND probe = $2")
            .bind(server)
            .bind(&reading.probe)
            .execute(&mut *tx)
            .await
            .map_err(pg)?;
        return Ok(());
    };
    sqlx::query(
        "INSERT INTO p_compute.host_findings
             (server_id, probe, status, readings, first_at, last_at, counted, detail)
         VALUES ($1, $2, $3, $4, to_timestamp($5::double precision / 1000),
                 to_timestamp($6::double precision / 1000), $7, $8)
         ON CONFLICT (server_id, probe) DO UPDATE
            SET status = EXCLUDED.status, readings = EXCLUDED.readings,
                first_at = EXCLUDED.first_at, last_at = EXCLUDED.last_at,
                counted = EXCLUDED.counted, detail = EXCLUDED.detail",
    )
    .bind(server)
    .bind(&reading.probe)
    .bind(text_of(next.status))
    .bind(i32::try_from(next.readings).unwrap_or(i32::MAX))
    .bind(i64::try_from(next.first_at_ms).unwrap_or(i64::MAX))
    .bind(i64::try_from(next.last_at_ms).unwrap_or(i64::MAX))
    .bind(next.counted)
    .bind(&reading.detail)
    .execute(&mut *tx)
    .await
    .map_err(pg)?;
    Ok(())
}

/// Tells the notification surfaces and the server's reconcile program that findings counted or
/// cleared.
async fn checkup(
    deps: &Deps,
    tx: &mut ever_one_db::Transaction<'_, ever_one_db::Postgres>,
    server: &str,
    workspace: &str,
    program: Option<&str>,
    changed: &[(&probe::Reading, Change)],
) -> Result<(), OneError> {
    for (reading, change) in changed {
        OutboxWriter::append(
            tx,
            &PendingEvent::new(
                format!("compute:{workspace}"),
                "compute.node_checkup",
                json!({
                    "server": server,
                    "probe": reading.probe,
                    "status": text_of(reading.status),
                    "change": if *change == Change::Counted { "counted" } else { "cleared" },
                    "detail": reading.detail,
                }),
            ),
        )
        .await
        .map_err(OneError::from)?;
    }
    sqlx::query("UPDATE p_compute.servers SET checkup_at = now() WHERE id = $1")
        .bind(server)
        .execute(&mut **tx)
        .await
        .map_err(pg)?;
    if let (Some(program), Some(programs)) = (program, deps.programs.as_ref()) {
        let id = ever_one_programs::ProgramId::parse(program)?;
        // In a savepoint: a program that cannot take the signal leaves the finding standing
        // (the reconcile program reads the findings at its next look).
        let mut savepoint = sqlx::Acquire::begin(&mut **tx).await.map_err(pg)?;
        match programs.signal(&mut savepoint, &id, CHECKUP).await {
            Ok(()) => savepoint.commit().await.map_err(pg)?,
            Err(e) => {
                tracing::warn!(%server, %program, error = %e, "compute: `checkup` was not delivered");
                savepoint.rollback().await.map_err(pg)?;
            }
        }
    }
    crate::servers::announce(tx, workspace, server).await
}

/// Records `readings` taken at `at_ms`; answers what changed, by probe.
pub(crate) async fn apply(
    deps: &Deps,
    server: &str,
    readings: &Readings,
    at_ms: u64,
) -> Result<Vec<(String, Change)>, OneError> {
    let quiet = readings
        .readings
        .iter()
        .all(|r| !matches!(r.status, Status::Warn | Status::Fail));
    if quiet {
        // The usual case: everything passes and nothing was kept.
        let kept: bool = sqlx::query_scalar(
            "SELECT EXISTS (SELECT 1 FROM p_compute.host_findings WHERE server_id = $1)",
        )
        .bind(server)
        .fetch_one(&deps.pool)
        .await
        .map_err(pg)?;
        if !kept {
            return Ok(Vec::new());
        }
    }
    let mut tx = deps.pool.begin().await.map_err(pg)?;
    // One writer per server at a time: readings are applied in order.
    let Some(row) = sqlx::query(
        "SELECT workspace_id, reconcile_program FROM p_compute.servers
          WHERE id = $1 AND deleted_at IS NULL FOR UPDATE",
    )
    .bind(server)
    .fetch_optional(&mut *tx)
    .await
    .map_err(pg)?
    else {
        return Ok(Vec::new());
    };
    let workspace: String = row.try_get("workspace_id").map_err(pg)?;
    let program: Option<String> = row.try_get("reconcile_program").map_err(pg)?;
    let before = standing(&mut tx, server).await?;
    let mut changed = Vec::new();
    for reading in &readings.readings {
        let previous = before.get(&reading.probe);
        let (next, change) = probe::debounce(previous, reading.status, at_ms);
        if next.is_some() || previous.is_some() {
            keep(&mut tx, server, reading, next.as_ref()).await?;
        }
        if change != Change::None {
            changed.push((reading, change));
        }
    }
    if !changed.is_empty() {
        checkup(
            deps,
            &mut tx,
            server,
            &workspace,
            program.as_deref(),
            &changed,
        )
        .await?;
    }
    tx.commit().await.map_err(pg)?;
    Ok(changed
        .into_iter()
        .map(|(reading, change)| (reading.probe.clone(), change))
        .collect())
}
