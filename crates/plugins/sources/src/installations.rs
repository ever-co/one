//! App installation changes (spec 029 / H08 decision 5, A-H08-13): consumer
//! `sources.installations` turns a provider's verified `vcs.installation` into binding health.
//!
//! - The installation was deleted or suspended: every binding through its connections is
//!   `unavailable` (triggers pause, `source.unavailable` is published), and a deleted one marks
//!   the connection `revoked`.
//! - Repositories were removed from it: the bindings on those repositories are `unavailable`.
//! - It came back (created, unsuspended) or repositories were added: the bindings this consumer
//!   made unavailable are healthy again; `sources.check` confirms against the host.
//!
//! A repository that was only renamed or transferred keeps its bindings: routing matches by the
//! host's stable repository id and records the new name with the next push.

use async_trait::async_trait;
use ever_one_core::{Event, OneError};
use ever_one_plugin_api::EventConsumer;
use ever_one_vcs_api::{INSTALLATION_EVENT, InstallationChange};
use serde_json::{Value, json};

use crate::Deps;
use crate::ops::{publish, rfc3339_now};
use crate::store;

/// Consumer `sources.installations`.
pub(crate) struct Installations(pub(crate) Deps);

#[async_trait]
impl EventConsumer for Installations {
    fn name(&self) -> &'static str {
        "sources.installations"
    }

    fn wants(&self, event_type: &str) -> bool {
        event_type == INSTALLATION_EVENT
    }

    async fn handle(&self, event: &Event) -> Result<(), OneError> {
        let Ok(change) = serde_json::from_value::<InstallationChange>(event.data.clone()) else {
            tracing::warn!("sources: an installation event that is not one");
            return Ok(());
        };
        // Only a provider's own topic speaks for its host.
        if event.topic != format!("vcs:{}", change.host) {
            return Ok(());
        }
        on_change(&self.0, &change, &removed_repos(&event.data)).await
    }
}

/// The repositories an event says were removed from the installation: an additive key beside
/// [`InstallationChange`] (`removed: [[owner, repo], …]`), so existing consumers read the event
/// unchanged.
fn removed_repos(data: &Value) -> Vec<String> {
    data.get("removed")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|pair| {
            let owner = pair.get(0)?.as_str()?;
            let repo = pair.get(1)?.as_str()?;
            Some(format!("{owner}/{repo}").to_lowercase())
        })
        .collect()
}

const GONE: &str = "the app installation was removed";
/// The healths an installation's loss pauses, and the one its return resumes.
const HEALTHY: [&str; 2] = ["ok", "webhook_failing"];
const PAUSED: [&str; 1] = ["unavailable"];
const SUSPENDED: &str = "the app installation is suspended";
const REPO_REMOVED: &str = "the repository was removed from the app installation";

async fn on_change(
    deps: &Deps,
    change: &InstallationChange,
    removed: &[String],
) -> Result<(), OneError> {
    let mut tx = deps.pool.begin().await.map_err(store::pg)?;
    let connections =
        store::connections_of_installation(&mut tx, &change.host, &change.installation).await?;
    for connection in connections {
        let Ok(workspace) = connection.workspace_id.parse() else {
            continue;
        };
        let added: Vec<String> = change
            .repos
            .iter()
            .map(|(owner, repo)| format!("{owner}/{repo}").to_lowercase())
            .collect();
        // Which bindings, from which health to which, and why.
        let (scope, from, health, reason): (Option<&[String]>, &[&str], &str, Option<&str>) =
            match change.action.as_str() {
                "deleted" => (None, &HEALTHY, "unavailable", Some(GONE)),
                "suspend" => (None, &HEALTHY, "unavailable", Some(SUSPENDED)),
                "removed" if !removed.is_empty() => {
                    (Some(removed), &HEALTHY, "unavailable", Some(REPO_REMOVED))
                }
                "unsuspend" | "created" => (None, &PAUSED, "ok", None),
                "added" if !added.is_empty() => (Some(&added), &PAUSED, "ok", None),
                _ => continue,
            };
        match change.action.as_str() {
            "deleted" => {
                store::set_connection_status(&mut tx, &connection.id, "revoked").await?;
            }
            "unsuspend" | "created" => {
                store::set_connection_status(&mut tx, &connection.id, "ok").await?;
            }
            _ => {}
        }
        let changed =
            store::set_health_of_connection(&mut tx, &connection.id, scope, from, health, reason)
                .await?;
        for b in changed {
            let git_ref = format!("{}:{}", b.ref_kind, b.ref_value);
            let (kind, reason) = if health == "unavailable" {
                ("source.unavailable", b.health_reason.as_deref())
            } else {
                ("binding.updated", None)
            };
            publish(
                &mut tx,
                workspace,
                kind,
                json!({ "resource_id": b.resource_id, "kind": "git", "ref": git_ref,
                        "health": health, "reason": reason, "at": rfc3339_now() }),
            )
            .await?;
        }
    }
    tx.commit().await.map_err(store::pg)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::removed_repos;

    #[test]
    fn removed_repositories_ride_beside_the_change() {
        let data = json!({ "host": "github", "installation": "42", "action": "removed",
            "repos": [], "removed": [["Acme", "Shop"], ["acme", "api"], ["broken"]] });
        assert_eq!(removed_repos(&data), ["acme/shop", "acme/api"]);
        assert_eq!(
            removed_repos(&json!({ "action": "removed" })),
            Vec::<String>::new()
        );
    }
}
