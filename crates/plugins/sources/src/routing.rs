//! Routing (spec 029 / H08 decision 20): consumer `sources.route` turns each verified
//! `vcs.push` / `vcs.tag` into `source.changed` for every binding it concerns.
//!
//! Per binding: the ref must match (a branch by name, a tag by the bound glob; a pinned commit
//! never triggers); a redelivery of the commit last seen changes nothing; a skip marker in the
//! head commit's message suppresses the trigger (per binding switchable; manual deploys ignore
//! markers, they go through [`crate::resolver`]); the watch paths are evaluated against the
//! payload's changed files, against the host's compare when the list is missing or capped, and
//! count as changed when compare is unavailable (R54's conservative rule). A match appends
//! `source.changed` and advances `last_seen_sha` in one transaction; a deleted branch appends
//! `source.ref_deleted`. Host calls (commit message, compare) happen with no transaction open.
//!
//! `source.changed` also carries the paths the push changed (`changed_paths`, for a workflow's
//! `push` trigger, spec 082 / H61): the whole list when it is known and short enough, else
//! `null`, which a `paths` filter reads as a push touching everything. It is known from the
//! payload when the host's list is not capped, or from the compare the watch paths asked for; a
//! binding that watches everything never asks the host for it, so on a host that sends no list
//! (a poller) its `changed_paths` is always `null`. Short enough: at most 100 paths in 32 KiB.

use async_trait::async_trait;
use ever_one_core::{Event, OneError};
use ever_one_plugin_api::EventConsumer;
use ever_one_vcs_api::source::{has_skip_marker, is_zero_sha, read_push};
use ever_one_vcs_api::{ChangedFiles, PUSH_EVENT, Push, PushDetails, RepoRef, TAG_EVENT};
use serde_json::json;

use crate::Deps;
use crate::connections;
use crate::ops::{publish, rfc3339_now, short};
use crate::store::{self, Binding};
use crate::watch::{WatchSet, tag_matches};

/// At most this many matched paths ride on `source.changed` (decision 20).
const MATCHED_PATHS_MAX: usize = 20;
/// The paths a push changed ride on `source.changed` when there are at most this many…
const CHANGED_PATHS_MAX: usize = 100;
/// …and they take at most this many bytes; otherwise `changed_paths` is `null` (touching
/// everything, for a `push` trigger's `paths` filter).
const CHANGED_PATHS_BYTES: usize = 32 * 1024;

/// Whether the paths a push changed ride on `source.changed` whole: at most
/// [`CHANGED_PATHS_MAX`] paths in at most [`CHANGED_PATHS_BYTES`]. Otherwise `changed_paths` is
/// `null`, never a part of them.
fn fits_the_event(files: &[String]) -> bool {
    files.len() <= CHANGED_PATHS_MAX
        && files.iter().map(String::len).sum::<usize>() <= CHANGED_PATHS_BYTES
}

/// Consumer `sources.route`.
pub(crate) struct Route(pub(crate) Deps);

#[async_trait]
impl EventConsumer for Route {
    fn name(&self) -> &'static str {
        "sources.route"
    }

    fn wants(&self, event_type: &str) -> bool {
        event_type == PUSH_EVENT || event_type == TAG_EVENT
    }

    async fn handle(&self, event: &Event) -> Result<(), OneError> {
        let (push, details) = match read_push(&event.data) {
            Ok(read) => read,
            Err(e) => {
                tracing::warn!(error = %e, "sources: a push event that is not a push");
                return Ok(());
            }
        };
        // Only a provider's own topic speaks for its host.
        if event.topic != format!("vcs:{}", push.host) {
            return Ok(());
        }
        route(&self.0, &push, &details, event.event_type == TAG_EVENT).await
    }
}

/// Why a push did or did not trigger a binding (logged; the tests read it).
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Outcome {
    /// `source.changed` was appended.
    Changed,
    /// `source.ref_deleted` was appended.
    RefDeleted,
    /// Nothing to do for this binding (another ref, a pinned commit, paused, a redelivery).
    NotForThisBinding,
    /// Seen, not triggered: a skip marker.
    Skipped,
    /// Seen, not triggered: no watched path changed.
    Unwatched,
    /// Seen, not triggered: automatic deploys are off.
    AutoOff,
    /// The host refused the connection: the binding is now unavailable.
    Unavailable,
}

/// Routes one push to every binding of its repository.
///
/// # Errors
/// Storage failures (the consumer retries the event).
pub(crate) async fn route(
    deps: &Deps,
    push: &Push,
    details: &PushDetails,
    tag: bool,
) -> Result<(), OneError> {
    let prefix = if tag { "refs/tags/" } else { "refs/heads/" };
    let Some(name) = push.git_ref.strip_prefix(prefix) else {
        return Ok(());
    };
    let bindings = {
        let mut conn = deps.pool.acquire().await.map_err(store::pg)?;
        store::bindings_for_repo(
            &mut conn,
            &push.host,
            details.repo_id.as_deref(),
            &push.owner,
            &push.repo,
            push.workspace,
        )
        .await?
    };
    for b in bindings {
        let outcome = route_one(deps, &b, push, details, name, tag).await?;
        tracing::debug!(resource = %b.resource_id, ?outcome, "sources: routed");
    }
    // Any branch, bound or not, for the projects that watch the repository (spec 033 / H12).
    if !tag {
        crate::branches::route_branch(deps, push, details).await?;
    }
    Ok(())
}

fn union(files: &ChangedFiles) -> Vec<&str> {
    files
        .added
        .iter()
        .chain(&files.modified)
        .chain(&files.removed)
        .map(String::as_str)
        .collect()
}

#[allow(
    clippy::too_many_lines,
    reason = "one decision per step of decision 20, in order"
)]
pub(crate) async fn route_one(
    deps: &Deps,
    b: &Binding,
    push: &Push,
    details: &PushDetails,
    name: &str,
    tag: bool,
) -> Result<Outcome, OneError> {
    let wanted = match (b.ref_kind.as_str(), tag) {
        ("branch", false) => b.ref_value == name,
        ("tag", true) => tag_matches(&b.ref_value, name),
        _ => false,
    };
    if !wanted || b.health == "paused" || b.health == "unavailable" {
        return Ok(Outcome::NotForThisBinding);
    }
    let head = push.head_sha.as_str();
    if b.last_seen_sha.as_deref() == Some(head) {
        return Ok(Outcome::NotForThisBinding);
    }
    let previous = b.last_seen_sha.clone();
    let renamed = (details.repo_id.is_some()
        && (!b.repo_owner.eq_ignore_ascii_case(&push.owner)
            || !b.repo_name.eq_ignore_ascii_case(&push.repo)))
    .then_some((push.owner.as_str(), push.repo.as_str()));
    let git_ref = push.git_ref.clone();
    let workspace = b
        .workspace_id
        .parse()
        .map_err(|_| OneError::internal("a binding row's workspace is not a workspace id"))?;
    if let Some((owner, name)) = renamed {
        // A renamed or transferred repository keeps its binding (A-H08-13); its hook and clone
        // credential are set up again under the new name, and the old pair's are released.
        let mut tx = deps.pool.begin().await.map_err(store::pg)?;
        if store::rename_binding(&mut tx, &b.resource_id, owner, name).await? {
            let old = crate::provision::pair_of(b);
            let new = crate::provision::RepoState {
                owner: owner.to_owned(),
                name: name.to_owned(),
                ..old.clone()
            };
            crate::provision::start_install(deps, &mut tx, &new).await?;
            crate::provision::start_remove(deps, &mut tx, &old).await?;
        }
        tx.commit().await.map_err(store::pg)?;
    }

    if is_zero_sha(head) {
        if tag {
            return Ok(Outcome::NotForThisBinding);
        }
        let mut tx = deps.pool.begin().await.map_err(store::pg)?;
        if store::advance(&mut tx, &b.resource_id, previous.as_deref(), head, renamed).await? {
            publish(
                &mut tx,
                workspace,
                "source.ref_deleted",
                json!({ "resource_id": b.resource_id, "project_id": b.project_id,
                        "environment_id": b.environment_id, "kind": "git", "ref": git_ref,
                        "previous": previous, "at": rfc3339_now() }),
            )
            .await?;
        }
        tx.commit().await.map_err(store::pg)?;
        return Ok(Outcome::RefDeleted);
    }

    let auto_on = matches!((b.auto.as_str(), tag), ("push", false) | ("tag", true));
    let silently = |outcome: Outcome| async move {
        let mut tx = deps.pool.begin().await.map_err(store::pg)?;
        store::advance(
            &mut tx,
            &b.resource_id,
            b.last_seen_sha.as_deref(),
            head,
            renamed,
        )
        .await?;
        tx.commit().await.map_err(store::pg)?;
        Ok::<Outcome, OneError>(outcome)
    };
    if !auto_on {
        return silently(Outcome::AutoOff).await;
    }

    // The host, through the binding's own connection, only when the payload is not enough.
    let host = HostView::new(deps, b, renamed);

    if b.skip_markers {
        let message = match &details.head_message {
            Some(m) => Some(m.clone()),
            None => match host.message(head).await {
                Ok(m) => m,
                Err(Refused) => return host.unavailable(workspace).await,
            },
        };
        if message.as_deref().is_some_and(has_skip_marker) {
            return silently(Outcome::Skipped).await;
        }
    }

    // Refused at write time; a stored set that no longer compiles watches everything.
    let watch =
        WatchSet::new(&b.root_dir, &b.watch_paths).unwrap_or_else(|_| WatchSet::everything());
    let listed = union(&push.files);
    let need_compare = details.files_truncated || listed.is_empty();
    // What the push changed, when known (`None`: touching everything).
    let (matched, changed) = if watch.is_everything() {
        let whole = (!need_compare).then(|| listed.into_iter().map(str::to_owned).collect());
        (Vec::new(), whole)
    } else {
        let changed: Option<Vec<String>> = if need_compare {
            let base = if is_zero_sha(&push.before) || push.before.is_empty() {
                previous.clone()
            } else {
                Some(push.before.clone())
            };
            match base.filter(|b| !is_zero_sha(b)) {
                // No base to compare with (a new branch, a first tag): everything changed.
                None => None,
                Some(base) => match host.compare(&base, head).await {
                    Ok(files) => files.map(|f| union(&f).into_iter().map(str::to_owned).collect()),
                    Err(Refused) => return host.unavailable(workspace).await,
                },
            }
        } else {
            Some(listed.into_iter().map(str::to_owned).collect())
        };
        match changed {
            Some(files) => {
                let matched = watch.matched(files.iter().map(String::as_str));
                if matched.is_empty() {
                    return silently(Outcome::Unwatched).await;
                }
                (matched, Some(files))
            }
            // Compare unavailable: treat the push as touching everything (R54).
            None => (Vec::new(), None),
        }
    };
    let changed = changed.filter(|files| fits_the_event(files));

    let mut tx = deps.pool.begin().await.map_err(store::pg)?;
    let moved = store::advance(&mut tx, &b.resource_id, previous.as_deref(), head, renamed).await?;
    if moved {
        let paths: Vec<&String> = matched.iter().take(MATCHED_PATHS_MAX).collect();
        publish(
            &mut tx,
            workspace,
            "source.changed",
            json!({
                "resource_id": b.resource_id,
                "project_id": b.project_id,
                "environment_id": b.environment_id,
                "kind": "git",
                "trigger": if tag { "tag" } else { "push" },
                "ref": git_ref,
                "commit": head,
                "commit_short": short(head),
                "previous": previous,
                "matched_paths": paths,
                "changed_paths": changed,
                "delivery": push.delivery,
                "at": rfc3339_now(),
            }),
        )
        .await?;
    }
    tx.commit().await.map_err(store::pg)?;
    Ok(if moved {
        Outcome::Changed
    } else {
        Outcome::NotForThisBinding
    })
}

/// Marks a binding unavailable because the host refused its connection (the poller's path).
pub(crate) async fn mark_unavailable(
    deps: &Deps,
    b: &Binding,
    workspace: ever_one_core::WorkspaceId,
) -> Result<(), OneError> {
    HostView::new(deps, b, None)
        .unavailable(workspace)
        .await
        .map(|_| ())
}

/// The host refused the binding's connection.
struct Refused;

/// The host as one binding's connection sees it, opened on first use.
struct HostView<'a> {
    deps: &'a Deps,
    binding: &'a Binding,
    repo: RepoRef,
}

impl<'a> HostView<'a> {
    fn new(deps: &'a Deps, binding: &'a Binding, renamed: Option<(&str, &str)>) -> Self {
        let (owner, name) = renamed.unwrap_or((&binding.repo_owner, &binding.repo_name));
        Self {
            deps,
            binding,
            repo: RepoRef {
                host: binding.host.clone(),
                owner: owner.to_owned(),
                repo: name.to_owned(),
            },
        }
    }

    async fn open(
        &self,
    ) -> Result<
        (
            std::sync::Arc<dyn ever_one_vcs_api::VcsProvider>,
            ever_one_vcs_api::SourceCx,
        ),
        OneError,
    > {
        let workspace =
            self.binding.workspace_id.parse().map_err(|_| {
                OneError::internal("a binding row's workspace is not a workspace id")
            })?;
        connections::load(self.deps, workspace, &self.binding.connection_id)
            .await
            .map(|(_, p, cx)| (p, cx))
    }

    /// The head commit's message; `None` when the host cannot say (no marker is assumed).
    async fn message(&self, sha: &str) -> Result<Option<String>, Refused> {
        let Ok((provider, cx)) = self.open().await else {
            return Ok(None);
        };
        match provider.commit(&cx, &self.repo, sha).await {
            Ok(info) => Ok(info.map(|i| i.message)),
            Err(OneError::Forbidden(_)) => Err(Refused),
            Err(_) => Ok(None),
        }
    }

    /// The paths changed between two commits; `None` when compare is unavailable.
    async fn compare(&self, base: &str, head: &str) -> Result<Option<ChangedFiles>, Refused> {
        let Ok((provider, cx)) = self.open().await else {
            return Ok(None);
        };
        match provider.compare(&cx, &self.repo, base, head).await {
            Ok(files) => Ok(files),
            Err(OneError::Forbidden(_)) => Err(Refused),
            Err(_) => Ok(None),
        }
    }

    /// Marks the binding unavailable (decision 5): triggers pause until a check finds it again.
    async fn unavailable(
        &self,
        workspace: ever_one_core::WorkspaceId,
    ) -> Result<Outcome, OneError> {
        let reason = "the connection can no longer read the repository";
        let mut tx = self.deps.pool.begin().await.map_err(store::pg)?;
        if store::set_health(
            &mut tx,
            &self.binding.resource_id,
            "unavailable",
            Some(reason),
        )
        .await?
        {
            let git_ref = format!("{}:{}", self.binding.ref_kind, self.binding.ref_value);
            publish(
                &mut tx,
                workspace,
                "source.unavailable",
                json!({ "resource_id": self.binding.resource_id, "kind": "git", "ref": git_ref,
                        "health": "unavailable", "reason": reason, "at": rfc3339_now() }),
            )
            .await?;
        }
        tx.commit().await.map_err(store::pg)?;
        Ok(Outcome::Unavailable)
    }
}

#[cfg(test)]
mod tests {
    use super::{CHANGED_PATHS_BYTES, CHANGED_PATHS_MAX, fits_the_event};

    /// The paths a push changed ride whole up to 100 paths and 32 KiB;
    /// one path more, or one byte more, and none of them does (`changed_paths` is `null`).
    #[test]
    fn the_changed_paths_ride_whole_up_to_100_paths_and_32_kib() {
        let short =
            |n: usize| -> Vec<String> { (0..n).map(|i| format!("src/{i:03}.rs")).collect() };
        assert!(fits_the_event(&short(CHANGED_PATHS_MAX)));
        assert!(!fits_the_event(&short(CHANGED_PATHS_MAX + 1)));
        assert!(fits_the_event(&[]), "a push that changed nothing listed");
        let width = CHANGED_PATHS_BYTES / 8;
        let long: Vec<String> = (0..8)
            .map(|i| format!("{i}{}", "x".repeat(width - 1)))
            .collect();
        assert_eq!(
            long.iter().map(String::len).sum::<usize>(),
            CHANGED_PATHS_BYTES
        );
        assert!(fits_the_event(&long), "exactly 32 KiB in eight paths");
        let mut over = long;
        over[0].push('x');
        assert!(!fits_the_event(&over), "one byte more");
    }
}
