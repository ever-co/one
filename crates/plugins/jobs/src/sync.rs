//! `jobs.sync` (spec 040 / H19 decision 1, plan section 4): a resource's jobs as its current
//! release defines them, one row each in `p_jobs.jobs`. A job's definition is part of the
//! resource's spec, hence of its release; its row is the runtime view the history, the watch and
//! the surfaces read: where it belongs and the target it runs on, its schedule and zone, the
//! release it comes from, its process and command, its deadlines, how much history it keeps,
//! whether a success is announced and after how many failures in a row it is suspended.
//!
//! The consumer re-reads the source of truth on each event (the resource and its current
//! release), so the order events arrive in does not matter: a new current release updates the
//! rows of its jobs, revives a job that comes back and marks the ones it no longer has deleted
//! (their runs stay). A deleted or purged resource's jobs are marked deleted; a restored one's
//! come back with its release.

use async_trait::async_trait;
use ever_one_core::{Event, OneError, WorkspaceId};
use ever_one_deploy_api::workload::{Job, JobShell};
use ever_one_plugin_api::EventConsumer;
use serde_json::{Value, json};
use sqlx::PgConnection;

use crate::Deps;
use crate::store::pg;

/// The consumer's name (its cursor).
pub(crate) const CONSUMER: &str = "jobs.sync";

/// The events that may change a resource's jobs.
const EVENTS: &[&str] = &[
    "resource.release_changed",
    "resource.moved",
    "resource.deleted",
    "resource.restored",
    "resource.purged",
];

/// One job of a release, as its row keeps it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Mirrored {
    pub(crate) name: String,
    pub(crate) process: String,
    /// The command and its arguments (a script lowered to `[interpreter, "-c", script]`).
    pub(crate) command: Vec<String>,
    /// `None` for a job that runs only when asked.
    pub(crate) schedule: Option<String>,
    pub(crate) timezone: Option<String>,
    pub(crate) starting_deadline_s: u32,
    pub(crate) active_deadline_s: u32,
    /// Its history: the last runs and the days kept (decision 22).
    pub(crate) keep_runs: u32,
    pub(crate) keep_days: u32,
    pub(crate) notify_on_success: bool,
    /// 0: never suspended on its own.
    pub(crate) max_consecutive_failures: u32,
}

/// The rows a release's `jobs` make.
pub(crate) fn mirrored(jobs: &[Job]) -> Vec<Mirrored> {
    jobs.iter()
        .map(|job| {
            let mut command = job
                .shell
                .as_ref()
                .map_or_else(|| job.command.clone(), JobShell::command);
            command.extend(job.args.iter().cloned());
            Mirrored {
                name: job.name.clone(),
                process: job.process.clone(),
                command,
                schedule: job.schedule.clone(),
                timezone: job.timezone.clone(),
                starting_deadline_s: job.starting_deadline_s,
                active_deadline_s: job.active_deadline_s,
                keep_runs: job.keep.runs,
                keep_days: job.keep.days,
                notify_on_success: job.notify_on_success,
                max_consecutive_failures: job.max_consecutive_failures,
            }
        })
        .collect()
}

/// Where a resource's jobs belong.
struct Owner {
    project: String,
    environment: String,
    release: String,
    /// The target its resource is placed on.
    target: Option<String>,
    standalone: bool,
}

/// Brings `resource`'s job rows in line with its current release: answers how many it holds
/// now. A resource with no current release keeps its rows as they are (nothing of a new spec
/// runs before it is released).
///
/// # Errors
/// Storage failures; the resource catalog's.
pub(crate) async fn sync(
    deps: &Deps,
    workspace: WorkspaceId,
    resource: &str,
) -> Result<usize, OneError> {
    let snapshot = deps
        .specs
        .get(resource)
        .await?
        .filter(|s| s.workspace == workspace && !s.deleted);
    let (jobs, owner) = match snapshot {
        None => (Vec::new(), None),
        Some(s) => {
            let Some(release) = s.current_release_id.clone() else {
                return Ok(0);
            };
            let Some(info) = deps.catalog.release(workspace, &release).await? else {
                return Ok(0);
            };
            let owner = Owner {
                project: s.project_id,
                environment: s.environment_id,
                release,
                target: s.placement.map(|p| p.target),
                standalone: s.kind == "job",
            };
            (mirrored(&info.workload.jobs), Some(owner))
        }
    };
    let mut tx = deps.pool.begin().await.map_err(pg)?;
    sqlx::query("SELECT pg_advisory_xact_lock(hashtextextended($1, 0))")
        .bind(format!("p_jobs.jobs:{resource}"))
        .execute(&mut *tx)
        .await
        .map_err(pg)?;
    if let Some(owner) = &owner {
        for job in &jobs {
            upsert(&mut tx, workspace, resource, owner, job).await?;
        }
    }
    let names: Vec<String> = jobs.iter().map(|j| j.name.clone()).collect();
    sqlx::query(
        "UPDATE p_jobs.jobs SET deleted_at = now(), updated_at = now()
          WHERE workspace_id = $1 AND resource_id = $2 AND deleted_at IS NULL
            AND NOT (name = ANY($3))",
    )
    .bind(workspace.to_string())
    .bind(resource)
    .bind(&names)
    .execute(&mut *tx)
    .await
    .map_err(pg)?;
    tx.commit().await.map_err(pg)?;
    Ok(names.len())
}

async fn upsert(
    conn: &mut PgConnection,
    workspace: WorkspaceId,
    resource: &str,
    owner: &Owner,
    job: &Mirrored,
) -> Result<(), OneError> {
    let id = format!("job_{}", ulid::Ulid::new().to_string().to_lowercase());
    sqlx::query(
        "INSERT INTO p_jobs.jobs (id, workspace_id, project_id, environment_id, resource_id, name,
             scope, schedule, timezone, release_id, process, command, starting_deadline_s,
             active_deadline_s, target_id, keep_runs, keep_days, notify_on_success,
             max_consecutive_failures)
         VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13, $14, $15, $16, $17, $18,
             $19)
         ON CONFLICT (resource_id, name) DO UPDATE SET
             project_id = EXCLUDED.project_id, environment_id = EXCLUDED.environment_id,
             scope = EXCLUDED.scope, schedule = EXCLUDED.schedule, timezone = EXCLUDED.timezone,
             release_id = EXCLUDED.release_id, process = EXCLUDED.process,
             command = EXCLUDED.command, starting_deadline_s = EXCLUDED.starting_deadline_s,
             active_deadline_s = EXCLUDED.active_deadline_s, target_id = EXCLUDED.target_id,
             keep_runs = EXCLUDED.keep_runs, keep_days = EXCLUDED.keep_days,
             notify_on_success = EXCLUDED.notify_on_success,
             max_consecutive_failures = EXCLUDED.max_consecutive_failures, deleted_at = NULL,
             updated_at = now()
         WHERE p_jobs.jobs.workspace_id = EXCLUDED.workspace_id",
    )
    .bind(&id)
    .bind(workspace.to_string())
    .bind(&owner.project)
    .bind(&owner.environment)
    .bind(resource)
    .bind(&job.name)
    .bind(if owner.standalone {
        "standalone"
    } else {
        "resource"
    })
    .bind(&job.schedule)
    .bind(&job.timezone)
    .bind(&owner.release)
    .bind(&job.process)
    .bind(json!(job.command))
    .bind(i32::try_from(job.starting_deadline_s).unwrap_or(i32::MAX))
    .bind(i32::try_from(job.active_deadline_s).unwrap_or(i32::MAX))
    .bind(&owner.target)
    .bind(i32::try_from(job.keep_runs).unwrap_or(i32::MAX))
    .bind(i32::try_from(job.keep_days).unwrap_or(i32::MAX))
    .bind(job.notify_on_success)
    .bind(i32::try_from(job.max_consecutive_failures).unwrap_or(i32::MAX))
    .execute(&mut *conn)
    .await
    .map_err(pg)?;
    Ok(())
}

/// The `jobs.sync` consumer.
pub(crate) struct SyncConsumer(pub(crate) Deps);

#[async_trait]
impl EventConsumer for SyncConsumer {
    fn name(&self) -> &'static str {
        CONSUMER
    }

    fn wants(&self, event_type: &str) -> bool {
        EVENTS.contains(&event_type)
    }

    async fn handle(&self, event: &Event) -> Result<(), OneError> {
        let Some(workspace) = event
            .topic
            .as_str()
            .split_once(':')
            .and_then(|(_, w)| w.parse::<WorkspaceId>().ok())
        else {
            return Ok(());
        };
        let Some(resource) = event.data.get("id").and_then(Value::as_str) else {
            return Ok(());
        };
        sync(&self.0, workspace, resource).await.map(|_| ())
    }
}

#[cfg(test)]
mod tests {
    use ever_one_deploy_api::workload::{Job, JobInterpreter, JobShell};

    use super::{EVENTS, mirrored};

    #[test]
    fn a_jobs_row_keeps_its_command_with_a_script_lowered_and_its_arguments_after() {
        let mut nightly = Job::new("nightly", "web", vec!["bin/report".into()]);
        nightly.args = vec!["--yesterday".into()];
        nightly.schedule = Some("0 2 * * *".into());
        nightly.timezone = Some("Europe/Berlin".into());
        let mut scripted = Job::new("tidy", "web", Vec::new());
        scripted.shell = Some(JobShell {
            interpreter: JobInterpreter::Bash,
            script: "rm -rf /tmp/cache/*".into(),
        });
        let rows = mirrored(&[nightly, scripted]);
        assert_eq!(rows[0].command, ["bin/report", "--yesterday"]);
        assert_eq!(rows[0].schedule.as_deref(), Some("0 2 * * *"));
        assert_eq!(rows[0].timezone.as_deref(), Some("Europe/Berlin"));
        assert_eq!(
            (rows[0].starting_deadline_s, rows[0].active_deadline_s),
            (300, 3600)
        );
        assert_eq!(
            (
                rows[0].keep_runs,
                rows[0].keep_days,
                rows[0].notify_on_success
            ),
            (100, 30, false),
            "the history's defaults"
        );
        assert_eq!(rows[1].command, ["bash", "-c", "rm -rf /tmp/cache/*"]);
        assert_eq!(rows[1].schedule, None, "runs only when asked");
    }

    #[test]
    fn it_follows_releases_and_the_resources_life() {
        for kind in [
            "resource.release_changed",
            "resource.deleted",
            "resource.purged",
        ] {
            assert!(EVENTS.contains(&kind));
        }
        assert!(
            !EVENTS.contains(&"resource.updated"),
            "a spec runs once released"
        );
    }
}
