//! The plugin's actions (spec 089 / H68 §5), through `/v1/actions`, MCP and the CLI. Switched off,
//! each answers `feature_off` (A-H68-32).

use std::sync::Arc;

use async_trait::async_trait;
use ever_one_core::{OneError, PendingEvent};
use ever_one_deploy_api::pipeline::{DeployOptions, DeployOrder, DeploySource, DeployTrigger};
use ever_one_plugin_api::actions::required_str;
use ever_one_plugin_api::{Action, ActionContext};
use ever_one_vcs_api::{CommitState, CommitStatus};
use serde_json::{Value, json};

use crate::settle::{CONTEXT, PATH};
use crate::{Deps, READ, WRITE, feature_off, store};

/// How many of a resource's documents `app-document.read` shows.
const SHOWN: i64 = 20;

pub(crate) fn all(deps: &Deps) -> Vec<Arc<dyn Action>> {
    let mut out: Vec<Arc<dyn Action>> = vec![
        Arc::new(ReadDocuments(deps.clone())),
        Arc::new(Accept(deps.clone())),
        Arc::new(crate::packages::Verify(deps.clone())),
    ];
    out.extend(crate::signers::register(deps));
    out
}

/// `app-document.read` — the documents of a resource's last pushes, the one in force first.
struct ReadDocuments(Deps);

#[async_trait]
impl Action for ReadDocuments {
    fn name(&self) -> &'static str {
        "app-document.read"
    }
    fn description(&self) -> &'static str {
        "Show the App document of a resource's last pushes: which commit is in force, and the issues found in the others."
    }
    fn input_schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": { "resource": { "type": "string" } },
            "required": ["resource"],
            "additionalProperties": false
        })
    }
    fn permission(&self) -> &'static str {
        READ
    }
    async fn run(&self, cx: &ActionContext, input: Value) -> Result<Value, OneError> {
        if !self.0.on {
            return Err(feature_off());
        }
        let resource = required_str(&input, "resource")?;
        let documents = store::newest(&self.0.pool, cx.workspace, resource, SHOWN).await?;
        let in_force = documents.iter().find(|d| d["state"] == "in_force").cloned();
        Ok(json!({ "resource": resource, "in_force": in_force, "documents": documents }))
    }
}

/// `app-document.accept` — a person accepts a document of a newer version than this reader knows,
/// after reading what it does not understand (decision 5), and its commit is released: the
/// document is in force once that release runs. Only in a session a person signed in to: never
/// with a key or by the assistant (decision 71).
struct Accept(Deps);

#[async_trait]
impl Action for Accept {
    fn name(&self) -> &'static str {
        "app-document.accept"
    }
    fn description(&self) -> &'static str {
        "Accept the App document of a commit whose version is newer than this reader knows, after reading what it does not understand, and release that commit: the document is in force once that release runs."
    }
    fn input_schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": { "resource": { "type": "string" }, "commit": { "type": "string" } },
            "required": ["resource", "commit"],
            "additionalProperties": false
        })
    }
    fn permission(&self) -> &'static str {
        WRITE
    }
    async fn run(&self, cx: &ActionContext, input: Value) -> Result<Value, OneError> {
        let deps = &self.0;
        if !deps.on {
            return Err(feature_off());
        }
        if !cx.principal.is_browser() {
            return Err(OneError::forbidden(
                "a document of a newer version is accepted by a person in a session they signed in to",
            ));
        }
        let resource = required_str(&input, "resource")?;
        let commit = required_str(&input, "commit")?;
        let actor = cx.principal.account();
        // The release's key keeps it single when the accept is asked again (its first request
        // failed, say): the document stays accepted and the release is asked for once more.
        let key = format!("app-document.accept:{resource}:{commit}");
        store::accept(
            &deps.pool,
            cx.workspace,
            resource,
            commit,
            PATH,
            |git_ref| {
                PendingEvent::new(
                    format!("app-document:{}", cx.workspace),
                    "app_document.accepted",
                    json!({ "workspace_id": cx.workspace.to_string(), "resource_id": resource,
                        "ref": git_ref, "commit": commit, "path": PATH,
                        "actor": actor.map(|a| a.to_string()) }),
                )
            },
        )
        .await?;
        let status = CommitStatus {
            context: CONTEXT.to_owned(),
            state: CommitState::Success,
            target_url: None,
            description:
                "A person accepted the App document; it is in force once its release runs."
                    .to_owned(),
        };
        if let Err(e) = deps
            .checkout
            .set_commit_status(cx.workspace, resource, commit, &status)
            .await
        {
            tracing::warn!(resource, commit, error = %e, "app-document: the commit status was not set");
        }
        let requested = deps
            .requests
            .request(DeployOrder {
                workspace: cx.workspace,
                resource: resource.to_owned(),
                trigger: DeployTrigger::Manual,
                trigger_detail: json!({ "commit": commit, "app_document": "accepted" }),
                source: DeploySource::Commit {
                    sha: commit.to_owned(),
                },
                actor,
                options: DeployOptions::default(),
                key: Some(key),
            })
            .await?;
        Ok(
            json!({ "resource": resource, "commit": commit, "state": "accepted",
                   "deployment": requested.deployment }),
        )
    }
}
