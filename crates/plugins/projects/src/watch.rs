//! The data-repo watch (R50–R55): pushes and the reconciler decide, per project, between a
//! precise revalidate and a re-bake — Zero's own `decide()` (R100) — and hand the action to
//! whichever renderer plugin listens for `project.rerender_requested`.
//!
//! - A repeated head SHA is idempotent (`lastRenderedSha` equal → `ignored`, R52).
//! - `lastRenderedSha` advances only once the action is accepted.
//! - The reconciler compares HEAD with `lastRenderedSha` every 15 minutes with a precise
//!   `base..HEAD` diff and falls back to a conservative re-bake when the diff is unavailable (R54).
//! - Uninstalling the app suspends the watch; Git is never touched (R55).

use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use ever_one_core::{Event, OneError, WorkspaceId};
use ever_one_plugin_api::{EventConsumer, JobHandler, JobOutcome, Schedule};
use ever_one_vcs_api::{INSTALLATION_EVENT, InstallationChange, PUSH_EVENT, Push, RepoRef};
use ever_one_watch::{ClassifyOptions, DiffClass, PushEvent, ReRenderAction, UnknownGraph};
use serde_json::json;

use crate::Deps;
use crate::ops;
use crate::store::{self, Watch};

/// The re-bake hook *name* the renderer resolves (never a URL in an event, R57).
pub(crate) const REBAKE_HOOK: &str = "EVER_REBAKE";
/// The reconcile job kind.
pub(crate) const RECONCILE_JOB: &str = "projects.reconcile";
/// The event a renderer listens for.
pub const RERENDER_EVENT: &str = "project.rerender_requested";

/// How an action was triggered.
#[derive(Clone, Copy)]
pub(crate) enum Trigger {
    Webhook,
    Reconciler,
}

impl Trigger {
    const fn as_str(self) -> &'static str {
        match self {
            Self::Webhook => "webhook",
            Self::Reconciler => "reconciler",
        }
    }
}

fn class_name(c: DiffClass) -> &'static str {
    match c {
        DiffClass::Content => "content",
        DiffClass::Structural => "structural",
        DiffClass::Mixed => "mixed",
    }
}

/// Decide and record the action for one watch at `push.head_sha`.
pub(crate) async fn act(
    deps: &Deps,
    watch: &Watch,
    push: &PushEvent,
    trigger: Trigger,
) -> Result<&'static str, OneError> {
    // Host calls first: no transaction stays open across them.
    let older = if matches!(trigger, Trigger::Webhook) {
        older_than_rendered(deps, watch, push).await
    } else {
        None
    };
    let mut tx = deps.pool.begin().await.map_err(store::pg)?;
    if watch.last_rendered_sha.as_deref() == Some(push.head_sha.as_str()) {
        store::record_event(
            &mut tx,
            &watch.id,
            &push.head_sha,
            "content",
            "revalidate",
            trigger.as_str(),
            "ignored",
            &json!({ "reason": "already rendered" }),
        )
        .await?;
        tx.commit().await.map_err(store::pg)?;
        return Ok("ignored");
    }
    if let Some(rendered) = older {
        store::record_event(
            &mut tx,
            &watch.id,
            &push.head_sha,
            "content",
            "revalidate",
            trigger.as_str(),
            "ignored",
            &json!({ "reason": "older than the rendered commit", "rendered": rendered }),
        )
        .await?;
        tx.commit().await.map_err(store::pg)?;
        return Ok("ignored");
    }
    let options = ClassifyOptions::default();
    let classification = ever_one_watch::classify(push, &UnknownGraph, &options)
        .map_err(|e| OneError::invalid(e.0))?;
    let action = ever_one_watch::decide_action(push, &classification, REBAKE_HOOK)
        .map_err(|e| OneError::invalid(e.0))?;
    let action_name = match action {
        ReRenderAction::Revalidate { .. } => "revalidate",
        ReRenderAction::Rebake { .. } => "rebake",
    };
    let detail = json!({
        "reasons": ever_one_watch::reasons_of(&classification),
        "routes": classification.touched_routes,
        "keys": classification.changed_data_keys,
        "zero": ever_one_watch::ZERO_PIN,
    });
    let fresh = store::record_event(
        &mut tx,
        &watch.id,
        &push.head_sha,
        class_name(classification.class),
        action_name,
        trigger.as_str(),
        "accepted",
        &detail,
    )
    .await?;
    if !fresh {
        tx.commit().await.map_err(store::pg)?;
        return Ok("duplicate");
    }
    store::advance(&mut tx, &watch.id, &push.head_sha).await?;
    let workspace: WorkspaceId = watch.workspace_id.parse().map_err(OneError::internal)?;
    ops::publish(
        &mut tx,
        workspace,
        RERENDER_EVENT,
        json!({
            "project_id": watch.project_id,
            "watch_id": watch.id,
            "sha": push.head_sha,
            "class": class_name(classification.class),
            "action": action,
            "rebake_key": format!("rebake:{}:{}", watch.id, push.head_sha),
        }),
    )
    .await?;
    tx.commit().await.map_err(store::pg)?;
    Ok(action_name)
}

/// R52: whether a webhook push is a late delivery of an older commit, so acting on it would move
/// `lastRenderedSha` back. Both must hold: the branch has moved past it (its HEAD is another
/// commit), and it brings nothing the rendered commit lacks (the host's three-dot compare is
/// empty). A rollback or a force-push is the branch's current HEAD, so it is always acted on;
/// when the host cannot say, the push is acted on too. Returns the rendered commit when older.
async fn older_than_rendered(deps: &Deps, watch: &Watch, push: &PushEvent) -> Option<String> {
    let base = watch.last_rendered_sha.as_deref()?;
    let host = deps.vcs.get(&watch.provider)?;
    let workspace = watch.workspace_id.parse::<WorkspaceId>().ok()?;
    let repo = RepoRef {
        host: watch.provider.clone(),
        owner: watch.owner.clone(),
        repo: watch.repo.clone(),
    };
    let branch = watch.watched_ref.trim_start_matches("refs/heads/");
    let head = host.watch_head(workspace, &repo, branch).await.ok()??;
    if head == push.head_sha {
        return None;
    }
    let files = host
        .watch_compare(workspace, &repo, base, &push.head_sha)
        .await
        .ok()??;
    files.is_empty().then(|| base.to_owned())
}

/// Consumes `vcs.push` / `vcs.installation`.
pub(crate) struct Inbox(pub(crate) Deps);

#[async_trait]
impl EventConsumer for Inbox {
    fn name(&self) -> &'static str {
        "projects.watch"
    }

    fn wants(&self, event_type: &str) -> bool {
        event_type == PUSH_EVENT || event_type == INSTALLATION_EVENT
    }

    async fn handle(&self, event: &Event) -> Result<(), OneError> {
        if event.event_type == PUSH_EVENT {
            let push: Push =
                serde_json::from_value(event.data.clone()).map_err(OneError::internal)?;
            return on_push(&self.0, &push).await;
        }
        let change: InstallationChange =
            serde_json::from_value(event.data.clone()).map_err(OneError::internal)?;
        on_installation(&self.0, &change).await
    }
}

async fn on_push(deps: &Deps, push: &Push) -> Result<(), OneError> {
    // A push to a team's registry repo is read back (R9; Git wins). The read-back takes its own
    // connections, so none is held across it (a small per-plugin pool would wait on itself).
    let teams = {
        let mut conn = deps.pool.acquire().await.map_err(store::pg)?;
        store::registry_teams(&mut conn, &push.host, &push.owner, &push.repo).await?
    };
    let registry = !teams.is_empty();
    for (workspace, branch) in teams {
        if push.git_ref == format!("refs/heads/{branch}")
            && push.workspace.is_none_or(|w| w == workspace)
        {
            // One team's failure (a host outage, an inconclusive access check) never fails the
            // shared consumer, which would hold every other team's pushes behind it. The HEAD is
            // not marked read, so the reconciler retries it.
            if let Err(error) = crate::registry_pull::pull(deps, workspace).await {
                tracing::warn!(%workspace, %error, "projects: registry read-back failed; the reconciler retries");
            }
        }
    }
    let mut conn = deps.pool.acquire().await.map_err(store::pg)?;
    let watches = store::watches_for_repo(&mut conn, &push.host, &push.owner, &push.repo).await?;
    let mapped: Vec<Watch> = watches
        .into_iter()
        .filter(|w| w.status == "active" && w.watched_ref == push.git_ref)
        // A team's own hook speaks for that team only.
        .filter(|w| {
            push.workspace
                .is_none_or(|ws| w.workspace_id == ws.to_string())
        })
        .collect();
    if mapped.is_empty() && registry {
        return Ok(());
    }
    if mapped.is_empty() {
        // Verified but unmapped (R53): acknowledged, audited, nothing acted on.
        ever_one_audit::record(
            &mut conn,
            &ever_one_audit::Entry::new(&ever_one_core::Principal::System, "watch.unmapped_push")
                .target(format!("{}:{}/{}", push.host, push.owner, push.repo))
                .data(
                    json!({ "ref": push.git_ref, "sha": push.head_sha, "delivery": push.delivery }),
                ),
        )
        .await
        .map_err(OneError::from)?;
        return Ok(());
    }
    drop(conn);
    let event = PushEvent {
        head_sha: push.head_sha.clone(),
        added: push.files.added.clone(),
        modified: push.files.modified.clone(),
        removed: push.files.removed.clone(),
    };
    for watch in &mapped {
        if !push.installation.is_empty() {
            let mut conn = deps.pool.acquire().await.map_err(store::pg)?;
            store::note_installation(&mut conn, &watch.id, &push.installation).await?;
        }
        act(deps, watch, &event, Trigger::Webhook).await?;
    }
    Ok(())
}

async fn on_installation(deps: &Deps, change: &InstallationChange) -> Result<(), OneError> {
    let mut conn = deps.pool.acquire().await.map_err(store::pg)?;
    match change.action.as_str() {
        "deleted" => {
            store::set_watch_status_for_installation(
                &mut conn,
                &change.host,
                &change.installation,
                "uninstalled",
            )
            .await?;
        }
        "suspend" => {
            store::set_watch_status_for_installation(
                &mut conn,
                &change.host,
                &change.installation,
                "suspended",
            )
            .await?;
        }
        "unsuspend" => {
            store::set_watch_status_for_installation(
                &mut conn,
                &change.host,
                &change.installation,
                "active",
            )
            .await?;
        }
        _ => {
            for (owner, repo) in &change.repos {
                for watch in store::watches_for_repo(&mut conn, &change.host, owner, repo).await? {
                    store::note_installation(&mut conn, &watch.id, &change.installation).await?;
                }
            }
        }
    }
    Ok(())
}

/// The reconciler job: HEAD vs `lastRenderedSha` for every active watch (R54).
pub(crate) struct Reconcile(pub(crate) Deps);

pub(crate) fn schedule() -> Schedule {
    Schedule {
        kind: RECONCILE_JOB,
        every: Duration::from_mins(15),
        payload: json!({}),
    }
}

/// Whether a watch's access re-check is due (every six hours).
async fn access_due(deps: &Deps, watch: &str) -> bool {
    let Ok(mut conn) = deps.pool.acquire().await else {
        return false;
    };
    store::access_due(&mut conn, watch).await.unwrap_or(false)
}

pub(crate) async fn reconcile(deps: &Deps) -> Result<usize, OneError> {
    let mut conn = deps.pool.acquire().await.map_err(store::pg)?;
    // Registries first (R9): an entry added in Git becomes a watched project in this same pass.
    for workspace in store::registry_workspaces(&mut conn).await? {
        if let Err(e) = crate::registry_pull::pull(deps, workspace).await {
            tracing::warn!(%workspace, error = %e, "projects: registry read-back failed");
        }
    }
    let watches = store::active_watches(&mut conn).await?;
    drop(conn);
    let mut acted = 0;
    for watch in watches {
        if let Ok(mut conn) = deps.pool.acquire().await {
            let _ = store::checked(&mut conn, &watch.id).await;
        }
        // Per-tenant failures are skipped, never fatal for the pass.
        let Some(host) = deps.vcs.get(&watch.provider) else {
            continue;
        };
        let repo = RepoRef {
            host: watch.provider.clone(),
            owner: watch.owner.clone(),
            repo: watch.repo.clone(),
        };
        let branch = watch
            .watched_ref
            .trim_start_matches("refs/heads/")
            .to_owned();
        let Ok(workspace) = watch.workspace_id.parse::<WorkspaceId>() else {
            continue;
        };
        // A watch that reads with an App installation (GitHub) could outlive the access that made
        // it: every few hours a current member must still be able to see the repo, or the watch
        // stops reading until one can again (security walkthrough T9; GitLab watches read with a
        // member's own token already). A failed check concludes nothing.
        let lost = watch.status == "inaccessible";
        if watch.provider == "github" && (lost || access_due(deps, &watch.id).await) {
            use crate::registry_pull::Access;
            let access =
                crate::registry_pull::member_access(deps, workspace, &repo, "projects:read").await;
            if access != Access::Unknown
                && let Ok(mut conn) = deps.pool.acquire().await
            {
                let _ = store::access_checked(&mut conn, &watch.id, access == Access::Seen).await;
            }
            if access == Access::Seen {
                if lost {
                    tracing::info!(watch = %watch.id, "projects: a member can see the repo again; watch resumed");
                }
            } else if lost {
                continue;
            } else if access == Access::NotSeen {
                tracing::info!(watch = %watch.id, "projects: no member can see the repo; watch stopped");
                continue;
            }
        }
        let Ok(Some(head)) = host.watch_head(workspace, &repo, &branch).await else {
            continue;
        };
        if watch.last_rendered_sha.as_deref() == Some(head.as_str()) {
            continue;
        }
        let files = match &watch.last_rendered_sha {
            Some(base) => host
                .watch_compare(workspace, &repo, base, &head)
                .await
                .ok()
                .flatten(),
            None => None,
        }
        .filter(|f| !f.is_empty());
        let event = match files {
            Some(f) => PushEvent {
                head_sha: head.clone(),
                added: f.added,
                modified: f.modified,
                removed: f.removed,
            },
            // No baseline or no diff: the conservative structural fallback (forces a re-bake).
            None => PushEvent {
                head_sha: head.clone(),
                modified: vec!["ever.yml".into()],
                ..PushEvent::default()
            },
        };
        if act(deps, &watch, &event, Trigger::Reconciler).await.is_ok() {
            acted += 1;
        }
    }
    Ok(acted)
}

#[async_trait]
impl JobHandler for Reconcile {
    fn kind(&self) -> &'static str {
        RECONCILE_JOB
    }

    async fn run(&self, _payload: serde_json::Value) -> JobOutcome {
        match reconcile(&self.0).await {
            Ok(_) => JobOutcome::Done,
            Err(e) => e.into(),
        }
    }
}

/// The handlers this module contributes.
pub(crate) fn handlers(deps: &Deps) -> (Arc<dyn EventConsumer>, Arc<dyn JobHandler>) {
    (
        Arc::new(Inbox(deps.clone())),
        Arc::new(Reconcile(deps.clone())),
    )
}
