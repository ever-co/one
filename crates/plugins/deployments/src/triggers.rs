//! Automatic triggers (spec 031 / H10 decision 5): the durable consumer `deployments.on_source`
//! turns `source.changed` (a push or a tag, H08) and `source.image_updated` into a pipeline when
//! the resource's `deploy.auto` is on (the default: binding a branch means "deploy it").
//!
//! An event is delivered at least once; the pipeline's request key is the event's id, so a
//! redelivery finds the deployment its first delivery made (A-H10-13, G-DEP-01).

use async_trait::async_trait;
use ever_one_core::{Event, OneError, WorkspaceId};
use ever_one_deploy_api::pipeline::{
    DeployOptions, DeployOrder, DeploySource, DeployTrigger, Lifecycle, PushQuery, PushVerdict,
    RollbackOptions,
};
use ever_one_plugin_api::EventConsumer;
use ever_one_resources_api::deploy::DeployPolicy;
use serde_json::{Map, Value, json};

use crate::Deps;
use crate::pipelines;

/// The longest commit message head a deployment keeps (decision 5).
const MESSAGE_HEAD_MAX: usize = 120;

/// The consumer.
pub(crate) struct OnSource(pub(crate) Deps);

/// The workspace an event of `sources:<workspace>` belongs to.
fn workspace_of(event: &Event) -> Option<WorkspaceId> {
    event
        .topic
        .as_str()
        .strip_prefix("sources:")
        .and_then(|w| w.parse().ok())
}

fn text<'a>(data: &'a Value, key: &str) -> Option<&'a str> {
    data.get(key)
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
}

/// The first line of a commit message, at most [`MESSAGE_HEAD_MAX`] characters.
fn message_head(message: &str) -> String {
    message
        .lines()
        .next()
        .unwrap_or_default()
        .chars()
        .take(MESSAGE_HEAD_MAX)
        .collect()
}

/// What a `source.changed` asks for: the trigger, the source and the detail the row keeps.
fn from_change(data: &Value) -> Option<(DeployTrigger, DeploySource, Value)> {
    if text(data, "kind").is_some_and(|k| k != "git") {
        return None;
    }
    let trigger = match text(data, "trigger") {
        Some("tag") => DeployTrigger::Tag,
        Some("push") | None => DeployTrigger::Push,
        Some(_) => return None,
    };
    let commit = text(data, "commit")?;
    let mut detail = Map::new();
    detail.insert("commit".into(), json!(commit));
    for key in ["ref", "author", "previous", "delivery"] {
        if let Some(v) = text(data, key) {
            detail.insert(key.into(), json!(v));
        }
    }
    if let Some(m) = text(data, "message") {
        detail.insert("message_head".into(), json!(message_head(m)));
    }
    Some((
        trigger,
        DeploySource::Commit {
            sha: commit.to_owned(),
        },
        Value::Object(detail),
    ))
}

/// What a `source.image_updated` asks for: the new digest of the resource's own repository.
fn from_image(data: &Value, spec: &Value) -> Option<(DeployTrigger, DeploySource, Value)> {
    let digest = text(data, "digest")?;
    let repository = spec
        .get("source")
        .filter(|s| text(s, "kind") == Some("image"))
        .and_then(|s| text(s, "repository"))?;
    let mut detail = Map::new();
    detail.insert("digest".into(), json!(digest));
    for key in ["tag", "previous_digest"] {
        if let Some(v) = text(data, key) {
            detail.insert(key.into(), json!(v));
        }
    }
    Some((
        DeployTrigger::Image,
        DeploySource::Image {
            reference: format!("{repository}@{digest}"),
        },
        Value::Object(detail),
    ))
}

#[async_trait]
impl EventConsumer for OnSource {
    fn name(&self) -> &'static str {
        "deployments.on_source"
    }

    fn wants(&self, event_type: &str) -> bool {
        matches!(event_type, "source.changed" | "source.image_updated")
    }

    async fn handle(&self, event: &Event) -> Result<(), OneError> {
        let deps = &self.0;
        if deps.programs.is_none() {
            return Ok(());
        }
        let (Some(workspace), Some(resource)) =
            (workspace_of(event), text(&event.data, "resource_id"))
        else {
            return Ok(());
        };
        let Some(r) = deps.specs.get(resource).await? else {
            return Ok(());
        };
        if r.deleted || r.workspace != workspace || r.placement.is_none() {
            return Ok(());
        }
        // A block the schema refused never reached the spec; reading it leniently keeps a bad
        // block from stopping the consumer (the default deploys, as binding a branch means).
        if !DeployPolicy::of(&r.spec).unwrap_or_default().auto {
            return Ok(());
        }
        let asked = if event.event_type.as_str() == "source.image_updated" {
            from_image(&event.data, &r.spec)
        } else {
            from_change(&event.data)
        };
        let Some((trigger, source, mut trigger_detail)) = asked else {
            return Ok(());
        };
        // Spec 089 decision 6: the commit's App document is checked first; a push it holds changes
        // nothing (the running release and its pointer stay). What is in force follows the
        // release that runs (`deployment.released`), not this check.
        if let DeploySource::Commit { sha } = &source {
            let push = PushQuery {
                workspace,
                resource: r.id.clone(),
                git_ref: text(&event.data, "ref").unwrap_or_default().to_owned(),
                commit: sha.clone(),
            };
            if let PushVerdict::Hold(why) | PushVerdict::Waits(why) =
                deps.pushes.admit(&push).await?
            {
                tracing::info!(resource = %r.id, commit = %sha, why, "deployments: a push held");
                return Ok(());
            }
        }
        // H08's event names the commit, not its message: the head of the message comes from the
        // host, best effort (a host that does not answer does not hold the deployment back).
        if let (DeploySource::Commit { sha }, Some(detail)) =
            (&source, trigger_detail.as_object_mut())
            && !detail.contains_key("message_head")
            && let Ok(c) = deps.sources.commit(workspace, &r.id, sha).await
            && let Some(m) = c.message.as_deref()
        {
            detail.insert("message_head".into(), json!(message_head(m)));
        }
        let order = DeployOrder {
            workspace,
            resource: r.id.clone(),
            trigger,
            trigger_detail,
            source,
            actor: None,
            options: DeployOptions::default(),
            key: Some(format!("event:{}", event.id)),
        };
        match pipelines::start(deps, order, "event").await {
            // A resource that lost its placement or was deleted since: nothing to deploy.
            Ok(_) | Err(OneError::NotFound(_) | OneError::Conflict(_)) => Ok(()),
            Err(e) => Err(e),
        }
    }
}

/// H09's configuration change (decision 23, spec 031): the consumer `deployments.on_config`
/// turns a `config.drifted` of a running resource into a deployment when its policy says so:
/// `redeploy` cuts a new release of the current release's images and today's configuration,
/// `restart` rolls the current release out again with every replica replaced; `notify` does
/// nothing here.
pub(crate) struct OnConfig(pub(crate) Deps);

/// What a `config.drifted` asks for, by its policy.
fn from_drift(policy: &str) -> Option<DeployOptions> {
    match policy {
        "redeploy" => Some(DeployOptions {
            rollback: RollbackOptions {
                keep_config: true,
                ..RollbackOptions::default()
            },
            ..DeployOptions::default()
        }),
        "restart" => Some(DeployOptions {
            lifecycle: Some(Lifecycle::Restart),
            ..DeployOptions::default()
        }),
        _ => None,
    }
}

#[async_trait]
impl EventConsumer for OnConfig {
    fn name(&self) -> &'static str {
        "deployments.on_config"
    }

    fn wants(&self, event_type: &str) -> bool {
        event_type == "config.drifted"
    }

    async fn handle(&self, event: &Event) -> Result<(), OneError> {
        let deps = &self.0;
        if deps.programs.is_none() {
            return Ok(());
        }
        let workspace = event
            .topic
            .as_str()
            .strip_prefix("secrets:")
            .and_then(|w| w.parse::<WorkspaceId>().ok());
        let (Some(workspace), Some(resource), Some(policy)) = (
            workspace,
            text(&event.data, "resource_id"),
            text(&event.data, "policy"),
        ) else {
            return Ok(());
        };
        let Some(options) = from_drift(policy) else {
            return Ok(());
        };
        let Some(r) = deps.specs.get(resource).await? else {
            return Ok(());
        };
        if r.deleted || r.workspace != workspace || r.placement.is_none() {
            return Ok(());
        }
        let Some(current) = r.current_release_id.clone() else {
            return Ok(());
        };
        let names = event.data.get("names").cloned().unwrap_or(Value::Null);
        let order = DeployOrder {
            workspace,
            resource: r.id.clone(),
            trigger: DeployTrigger::Config,
            trigger_detail: json!({ "policy": policy, "names": names }),
            source: DeploySource::Release { id: current },
            actor: None,
            options,
            key: Some(format!("event:{}", event.id)),
        };
        match pipelines::start(deps, order, "event").await {
            Ok(_) | Err(OneError::NotFound(_) | OneError::Conflict(_)) => Ok(()),
            Err(e) => Err(e),
        }
    }
}

#[cfg(test)]
mod tests {
    use ever_one_deploy_api::pipeline::{DeploySource, DeployTrigger};
    use serde_json::json;

    use super::{from_change, from_drift, from_image, message_head};

    #[test]
    fn a_drift_redeploys_restarts_or_only_notifies() {
        assert!(from_drift("redeploy").unwrap().rollback.keep_config);
        assert_eq!(
            from_drift("restart").unwrap().lifecycle,
            Some(ever_one_deploy_api::pipeline::Lifecycle::Restart)
        );
        assert!(from_drift("notify").is_none());
    }

    #[test]
    fn a_push_and_a_tag_name_their_commit() {
        let (t, s, d) = from_change(&json!({
            "kind": "git", "trigger": "push", "ref": "refs/heads/main", "commit": "abc123",
            "previous": "0ff", "delivery": "d-1", "message": "fix: the thing\n\nlong body"
        }))
        .unwrap();
        assert_eq!(t, DeployTrigger::Push);
        assert_eq!(
            s,
            DeploySource::Commit {
                sha: "abc123".into()
            }
        );
        assert_eq!(d["message_head"], "fix: the thing");
        assert_eq!(d["ref"], "refs/heads/main");
        let (t, ..) =
            from_change(&json!({ "kind": "git", "trigger": "tag", "commit": "abc" })).unwrap();
        assert_eq!(t, DeployTrigger::Tag);
        assert!(from_change(&json!({ "kind": "git", "trigger": "push" })).is_none());
        assert!(
            from_change(&json!({ "kind": "git", "trigger": "merge", "commit": "a" })).is_none()
        );
        assert_eq!(message_head(&"x".repeat(300)).len(), 120);
    }

    #[test]
    fn an_image_update_names_the_resource_repository() {
        let digest = format!("sha256:{}", "a".repeat(64));
        let spec = json!({ "source": { "kind": "image", "repository": "ghcr.io/acme/web", "tag": "stable" } });
        let (t, s, d) = from_image(&json!({ "digest": digest, "tag": "stable" }), &spec).unwrap();
        assert_eq!(t, DeployTrigger::Image);
        assert_eq!(
            s,
            DeploySource::Image {
                reference: format!("ghcr.io/acme/web@{digest}")
            }
        );
        assert_eq!(d["tag"], "stable");
        let git = json!({ "source": { "kind": "git", "repository": "x" } });
        assert!(from_image(&json!({ "digest": digest }), &git).is_none());
    }
}
