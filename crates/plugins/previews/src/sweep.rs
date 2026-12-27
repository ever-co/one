//! The nightly sweep (spec 033 decision 23, A-H12-13): `previews.sweep`, every 24 hours.
//!
//! - **Pull requests closed while their webhooks were lost**. For each live pull-request
//!   group, it publishes `preview.pr_check`. The `sources` plugin asks the host through the
//!   project's binding, and routes one that is closed, merged or gone as a `source.pull_request`
//!   `closed` or `merged`. The group is then destroyed through the path a webhook takes. Previews
//!   never hold host credentials.
//! - **Instances left behind**. For each group destroyed in the last 30 days, it looks up
//!   every instance it may have made: the ones it recorded, and the same-ref instance of each
//!   template's name in the `preview` environment (an instance made before its member row was
//!   written). One that is still there is torn down and removed by a `previews.destroy` in sweep
//!   mode, which leaves the group as it is.

use std::collections::BTreeSet;

use async_trait::async_trait;
use ever_one_core::{OneError, PendingEvent, WorkspaceId};
use ever_one_db::OutboxWriter;
use ever_one_plugin_api::{JobHandler, JobOutcome};
use serde_json::{Value, json};

use crate::{Deps, store};

/// The nightly job.
pub(crate) const SWEEP_JOB: &str = "previews.sweep";

/// What `sources` reads to ask a host how a pull request stands.
pub const PR_CHECK_EVENT: &str = "preview.pr_check";

/// How far back destroyed groups are looked at for instances left behind.
const LOOK_BACK_DAYS: i32 = 30;

/// The nightly `previews.sweep`.
pub(crate) struct Sweep(pub(crate) Deps);

#[async_trait]
impl JobHandler for Sweep {
    fn kind(&self) -> &'static str {
        SWEEP_JOB
    }

    fn max_attempts(&self) -> i32 {
        // The next night sweeps again.
        1
    }

    async fn run(&self, _payload: Value) -> JobOutcome {
        let checked = ask_hosts(&self.0).await;
        let swept = sweep_instances(&self.0).await;
        match checked.and(swept) {
            Ok(()) => JobOutcome::Done,
            Err(e) => JobOutcome::Retry(e.to_string()),
        }
    }
}

/// One `preview.pr_check` per live pull-request group.
async fn ask_hosts(deps: &Deps) -> Result<(), OneError> {
    let mut tx = deps.pool.begin().await.map_err(store::pg)?;
    let open: Vec<(String, String, String, String, i32)> = sqlx::query_as(
        "SELECT workspace_id, project_id, host, repo, number FROM p_previews.previews
          WHERE origin = 'pr' AND status NOT IN ('destroying', 'destroyed')
            AND host IS NOT NULL AND repo IS NOT NULL AND number IS NOT NULL
          ORDER BY created_at
          LIMIT 5000",
    )
    .fetch_all(&mut *tx)
    .await
    .map_err(store::pg)?;
    for (workspace, project_id, host, repo, number) in open {
        OutboxWriter::append(
            &mut tx,
            &PendingEvent::new(
                format!("previews:{workspace}"),
                PR_CHECK_EVENT,
                json!({ "project_id": project_id, "host": host, "repo": repo, "number": number }),
            ),
        )
        .await
        .map_err(OneError::from)?;
    }
    tx.commit().await.map_err(store::pg)?;
    Ok(())
}

/// The instances of recently destroyed groups that are still there.
async fn sweep_instances(deps: &Deps) -> Result<(), OneError> {
    let destroyed: Vec<(String, String, String, String)> = {
        let mut conn = deps.pool.acquire().await.map_err(store::pg)?;
        sqlx::query_as(
            "SELECT id, workspace_id, project_id, ref_key FROM p_previews.previews
              WHERE status = 'destroyed'
                AND destroyed_at > now() - make_interval(days => $1)
              ORDER BY destroyed_at
              LIMIT 5000",
        )
        .bind(LOOK_BACK_DAYS)
        .fetch_all(&mut *conn)
        .await
        .map_err(store::pg)?
    };
    for (preview, workspace, project_id, ref_key) in destroyed {
        let Ok(workspace) = workspace.parse::<WorkspaceId>() else {
            continue;
        };
        match left_behind(deps, workspace, &preview, &project_id, &ref_key).await {
            Ok(left) if left.is_empty() => {}
            Ok(left) => {
                tracing::info!(preview = %preview, count = left.len(), "previews: instances left behind");
                if let Err(error) =
                    crate::requests::start_sweep(deps, workspace, &preview, left).await
                {
                    tracing::warn!(preview = %preview, %error, "previews: sweeping instances");
                }
            }
            Err(error) => {
                tracing::warn!(preview = %preview, %error, "previews: looking for instances left behind");
            }
        }
    }
    Ok(())
}

/// The instances of a destroyed group that are still live: the ones it recorded, and the
/// same-ref instance of each template's name in the project's `preview` environment.
async fn left_behind(
    deps: &Deps,
    workspace: WorkspaceId,
    preview: &str,
    project_id: &str,
    ref_key: &str,
) -> Result<Vec<String>, OneError> {
    let Some(group) = ({
        let mut conn = deps.pool.acquire().await.map_err(store::pg)?;
        store::get(&mut conn, workspace, preview).await?
    }) else {
        return Ok(Vec::new());
    };
    let mut found = BTreeSet::new();
    for instance in group.members.iter().filter_map(|m| m.instance.as_deref()) {
        if deps
            .catalog
            .resource(workspace, instance)
            .await?
            .is_some_and(|r| r.ref_key == ref_key)
        {
            found.insert(instance.to_owned());
        }
    }
    if let Some(env) = deps
        .catalog
        .environment_named(workspace, project_id, "preview")
        .await?
    {
        for member in group.members.iter().filter(|m| m.database.is_none()) {
            let Some(template) = deps.catalog.resource(workspace, &member.template).await? else {
                continue;
            };
            if let Some(instance) = deps
                .catalog
                .resource_named_at(workspace, &env.id, &template.name, ref_key)
                .await?
                .filter(|r| r.ref_key == ref_key)
            {
                found.insert(instance.id);
            }
        }
    }
    Ok(found.into_iter().collect())
}
