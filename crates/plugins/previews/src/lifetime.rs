//! Lifetime (spec 033 decision 22): the hourly `previews.expire` job, and the `extend` and
//! `wake` actions.
//!
//! `previews.expire` looks at every live group:
//! - past its `expires_at` (its max age: creation + `max_age_days`, moved by `extend`): destroyed;
//! - idle for `idle_ttl_days` since its last deploy (its creation when it never went live):
//!   destroyed. A group being reconciled (`creating`) is not idle;
//! - `ready`, with `sleep_after_hours` set, and neither deployed nor woken for that long: asleep.
//!   Each instance stops through H10's `stop` lifecycle (no build, no new release; the release
//!   and its routes stay);
//! - then each project with `limited` groups and free slots starts as many of them again.
//!
//! What it destroys is the platform's destroy, audited with why. A failure on one group is logged
//! and the next is looked at; the next hour tries again.
//!
//! `previews.extend` moves `expires_at` to 30 days after the later of now and itself.
//! `previews.wake` starts a sleeping group's instances again (H10's `start`) and notes when
//! (`woken_at`), so it sleeps again only after `sleep_after_hours` more. A deploy wakes it too:
//! an update's reconcile deploys the instances, which runs their replicas again.

use std::collections::BTreeMap;

use async_trait::async_trait;
use ever_one_core::{OneError, Principal, WorkspaceId};
use ever_one_deploy_api::pipeline::{
    DeployOptions, DeployOrder, DeploySource, DeployTrigger, Lifecycle,
};
use ever_one_plugin_api::{JobHandler, JobOutcome};
use serde_json::{Value, json};
use time::{Duration, OffsetDateTime};

use crate::settings::Settings;
use crate::{Deps, caps, settings, store};

/// The hourly job.
pub(crate) const EXPIRE_JOB: &str = "previews.expire";

/// How far `previews.extend` moves a group's expiry (decision 22).
pub const EXTEND_DAYS: i64 = 30;

/// What becomes of a live group now.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Verdict {
    /// Nothing.
    Keep,
    /// Destroyed, and why: `expired` (max age) or `idle`.
    Destroy(&'static str),
    /// Its instances stop.
    Sleep,
}

/// A live group as the job reads it.
#[derive(Debug, Clone, sqlx::FromRow)]
pub struct Live {
    /// `prv_…`.
    pub id: String,
    /// Its workspace.
    pub workspace_id: String,
    /// Its project.
    pub project_id: String,
    /// Its ref.
    pub ref_key: String,
    /// Where it stands.
    pub status: String,
    /// Made.
    pub created_at: OffsetDateTime,
    /// Last went live.
    pub last_deployed_at: Option<OffsetDateTime>,
    /// Last woken.
    pub woken_at: Option<OffsetDateTime>,
    /// Destroyed then unless extended.
    pub expires_at: OffsetDateTime,
}

/// What becomes of `group` at `now` under its project's `settings`.
#[must_use]
pub fn verdict(now: OffsetDateTime, group: &Live, settings: &Settings) -> Verdict {
    if matches!(group.status.as_str(), "destroying" | "destroyed") {
        return Verdict::Keep;
    }
    if group.expires_at <= now {
        return Verdict::Destroy("expired");
    }
    let deployed = group.last_deployed_at.unwrap_or(group.created_at);
    if group.status != "creating"
        && deployed + Duration::days(i64::from(settings.idle_ttl_days)) <= now
    {
        return Verdict::Destroy("idle");
    }
    if group.status == "ready"
        && let Some(hours) = settings.sleep_after_hours
    {
        let active = group.woken_at.map_or(deployed, |w| w.max(deployed));
        if active + Duration::hours(i64::from(hours)) <= now {
            return Verdict::Sleep;
        }
    }
    Verdict::Keep
}

/// The hourly `previews.expire`.
pub(crate) struct Expire(pub(crate) Deps);

#[async_trait]
impl JobHandler for Expire {
    fn kind(&self) -> &'static str {
        EXPIRE_JOB
    }

    fn max_attempts(&self) -> i32 {
        // The next hour runs it again.
        1
    }

    async fn run(&self, _payload: Value) -> JobOutcome {
        match expire(&self.0, OffsetDateTime::now_utc()).await {
            Ok(()) => JobOutcome::Done,
            Err(e) => JobOutcome::Retry(e.to_string()),
        }
    }
}

fn workspace_of(text: &str) -> Result<WorkspaceId, OneError> {
    text.parse()
        .map_err(|_| OneError::internal("a preview row's workspace is not a workspace id"))
}

/// One pass of `previews.expire` at `now`.
///
/// # Errors
/// Storage failures reading the groups; a failure on one group is logged.
pub(crate) async fn expire(deps: &Deps, now: OffsetDateTime) -> Result<(), OneError> {
    let mut conn = deps.pool.acquire().await.map_err(store::pg)?;
    let groups: Vec<Live> = sqlx::query_as(
        "SELECT id, workspace_id, project_id, ref_key, status, created_at, last_deployed_at,
                woken_at, expires_at
           FROM p_previews.previews
          WHERE status NOT IN ('destroying', 'destroyed')
          ORDER BY project_id, created_at
          LIMIT 5000",
    )
    .fetch_all(&mut *conn)
    .await
    .map_err(store::pg)?;
    let mut settings_of: BTreeMap<String, Settings> = BTreeMap::new();
    for group in &groups {
        let workspace = workspace_of(&group.workspace_id)?;
        if !settings_of.contains_key(&group.project_id) {
            let s = settings::of_project(&mut conn, workspace, &group.project_id).await?;
            settings_of.insert(group.project_id.clone(), s);
        }
        let Some(project_settings) = settings_of.get(&group.project_id) else {
            continue;
        };
        let done = match verdict(now, group, project_settings) {
            Verdict::Keep => Ok(()),
            Verdict::Destroy(why) => crate::requests::start_destroy_because(
                deps,
                workspace,
                &group.id,
                &group.ref_key,
                &Principal::System,
                Some(why),
            )
            .await
            .map(|_| ()),
            Verdict::Sleep => sleep(deps, workspace, group).await,
        };
        if let Err(error) = done {
            tracing::warn!(preview = %group.id, %error, "previews: expire");
        }
    }
    // Slots freed by destroys, or by a raised `max_active`, go to waiting groups.
    let waiting: Vec<(String, String)> = sqlx::query_as(
        "SELECT DISTINCT workspace_id, project_id FROM p_previews.previews WHERE status = 'limited'",
    )
    .fetch_all(&mut *conn)
    .await
    .map_err(store::pg)?;
    for (workspace, project) in waiting {
        let max_active = match settings_of.get(&project) {
            Some(s) => s.max_active,
            None => {
                settings::of_project(&mut conn, workspace_of(&workspace)?, &project)
                    .await?
                    .max_active
            }
        };
        caps::fill(deps, &project, max_active).await?;
    }
    Ok(())
}

/// Stops or starts each instance of `preview` through H10's lifecycle (no build, no new release).
async fn lifecycle(
    deps: &Deps,
    workspace: WorkspaceId,
    preview: &str,
    ref_key: &str,
    action: Lifecycle,
) -> Result<(), OneError> {
    let group = {
        let mut conn = deps.pool.acquire().await.map_err(store::pg)?;
        store::get(&mut conn, workspace, preview)
            .await?
            .ok_or_else(|| OneError::not_found("preview"))?
    };
    for instance in group.members.iter().filter_map(|m| m.instance.as_deref()) {
        let Some(release) = deps
            .catalog
            .resource(workspace, instance)
            .await?
            .and_then(|r| r.current_release_id)
        else {
            continue;
        };
        deps.deploys
            .request(DeployOrder {
                workspace,
                resource: instance.to_owned(),
                trigger: DeployTrigger::Restart,
                trigger_detail: json!({ "preview": preview, "action": action.as_str() }),
                source: DeploySource::Release { id: release },
                actor: None,
                options: DeployOptions {
                    preview_ref: Some(ref_key.to_owned()),
                    lifecycle: Some(action),
                    ..DeployOptions::default()
                },
                key: None,
            })
            .await?;
    }
    Ok(())
}

/// Puts a `ready` group to sleep: its instances stop, it is `sleeping` (decision 22).
async fn sleep(deps: &Deps, workspace: WorkspaceId, group: &Live) -> Result<(), OneError> {
    lifecycle(deps, workspace, &group.id, &group.ref_key, Lifecycle::Stop).await?;
    let mut tx = deps.pool.begin().await.map_err(store::pg)?;
    let moved = sqlx::query(
        "UPDATE p_previews.previews SET status = 'sleeping' WHERE id = $1 AND status = 'ready'",
    )
    .bind(&group.id)
    .execute(&mut *tx)
    .await
    .map_err(store::pg)?;
    if moved.rows_affected() == 1 {
        crate::feedback::arm(deps, &mut tx, &group.id).await?;
        audit(
            &mut tx,
            &Principal::System,
            workspace,
            &group.id,
            "preview.sleeping",
            json!({}),
        )
        .await?;
    }
    tx.commit().await.map_err(store::pg)?;
    Ok(())
}

/// Wakes a `sleeping` group (decision 22): its instances start, it is `ready`, `woken_at` now.
/// `false` when it was not sleeping.
///
/// # Errors
/// Deploy or storage failures.
pub(crate) async fn wake(
    deps: &Deps,
    workspace: WorkspaceId,
    group: &store::Preview,
    principal: &Principal,
) -> Result<bool, OneError> {
    if group.status != "sleeping" {
        return Ok(false);
    }
    lifecycle(deps, workspace, &group.id, &group.ref_key, Lifecycle::Start).await?;
    let mut tx = deps.pool.begin().await.map_err(store::pg)?;
    let moved = sqlx::query(
        "UPDATE p_previews.previews SET status = 'ready', woken_at = now()
          WHERE id = $1 AND status = 'sleeping'",
    )
    .bind(&group.id)
    .execute(&mut *tx)
    .await
    .map_err(store::pg)?;
    let woken = moved.rows_affected() == 1;
    if woken {
        crate::feedback::arm(deps, &mut tx, &group.id).await?;
        audit(
            &mut tx,
            principal,
            workspace,
            &group.id,
            "preview.woken",
            json!({}),
        )
        .await?;
    }
    tx.commit().await.map_err(store::pg)?;
    Ok(woken)
}

/// Moves a live group's expiry to [`EXTEND_DAYS`] after the later of now and itself; the
/// new expiry, or `None` when the group is being destroyed or gone.
///
/// # Errors
/// Storage failures.
pub(crate) async fn extend(
    deps: &Deps,
    workspace: WorkspaceId,
    preview: &str,
    principal: &Principal,
) -> Result<Option<OffsetDateTime>, OneError> {
    let mut tx = deps.pool.begin().await.map_err(store::pg)?;
    let moved: Option<OffsetDateTime> = sqlx::query_scalar(
        "UPDATE p_previews.previews
            SET expires_at = GREATEST(expires_at, now()) + make_interval(days => $3)
          WHERE id = $1 AND workspace_id = $2 AND status NOT IN ('destroying', 'destroyed')
          RETURNING expires_at",
    )
    .bind(preview)
    .bind(workspace.to_string())
    .bind(i32::try_from(EXTEND_DAYS).unwrap_or(30))
    .fetch_optional(&mut *tx)
    .await
    .map_err(store::pg)?;
    if let Some(at) = moved {
        let at_text = at
            .format(&time::format_description::well_known::Rfc3339)
            .unwrap_or_default();
        audit(
            &mut tx,
            principal,
            workspace,
            preview,
            "preview.extended",
            json!({ "expires_at": at_text }),
        )
        .await?;
    }
    tx.commit().await.map_err(store::pg)?;
    Ok(moved)
}

async fn audit(
    conn: &mut ever_one_db::PgConnection,
    principal: &Principal,
    workspace: WorkspaceId,
    preview: &str,
    what: &str,
    data: Value,
) -> Result<(), OneError> {
    ever_one_audit::record(
        conn,
        &ever_one_audit::Entry::new(principal, what)
            .in_workspace(workspace)
            .target(format!("preview:{preview}"))
            .data(data),
    )
    .await
    .map(|_| ())
    .map_err(OneError::from)
}

#[cfg(test)]
mod tests {
    use time::{Duration, OffsetDateTime};

    use super::{Live, Verdict, verdict};
    use crate::settings::Settings;

    fn live(status: &str, age_h: i64, deployed_h: Option<i64>, woken_h: Option<i64>) -> Live {
        let now = OffsetDateTime::now_utc();
        Live {
            id: "prv_1".into(),
            workspace_id: "ws".into(),
            project_id: "prj".into(),
            ref_key: "pr:1".into(),
            status: status.into(),
            created_at: now - Duration::hours(age_h),
            last_deployed_at: deployed_h.map(|h| now - Duration::hours(h)),
            woken_at: woken_h.map(|h| now - Duration::hours(h)),
            expires_at: now - Duration::hours(age_h) + Duration::days(30),
        }
    }

    #[test]
    fn a_group_expires_idles_or_sleeps_by_its_settings() {
        let now = OffsetDateTime::now_utc();
        let s = Settings::default();
        assert_eq!(
            verdict(now, &live("ready", 24, Some(1), None), &s),
            Verdict::Keep
        );
        assert_eq!(
            verdict(now, &live("ready", 31 * 24, Some(1), None), &s),
            Verdict::Destroy("expired")
        );
        assert_eq!(
            verdict(now, &live("ready", 10 * 24, Some(8 * 24), None), &s),
            Verdict::Destroy("idle"),
            "7 days since the last deploy"
        );
        assert_eq!(
            verdict(now, &live("pending_approval", 8 * 24, None, None), &s),
            Verdict::Destroy("idle"),
            "never deployed: since it was made"
        );
        assert_eq!(
            verdict(now, &live("creating", 10 * 24, Some(8 * 24), None), &s),
            Verdict::Keep,
            "a reconcile is under way"
        );
        assert_eq!(
            verdict(now, &live("destroying", 40 * 24, None, None), &s),
            Verdict::Keep
        );
        let sleepy = Settings {
            sleep_after_hours: Some(2),
            ..Settings::default()
        };
        assert_eq!(
            verdict(now, &live("ready", 5, Some(3), None), &sleepy),
            Verdict::Sleep
        );
        assert_eq!(
            verdict(now, &live("ready", 5, Some(3), Some(1)), &sleepy),
            Verdict::Keep,
            "woken an hour ago"
        );
        assert_eq!(
            verdict(now, &live("sleeping", 5, Some(3), None), &sleepy),
            Verdict::Keep
        );
        assert_eq!(
            verdict(now, &live("ready", 5, Some(3), None), &s),
            Verdict::Keep
        );
    }
}
