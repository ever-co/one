//! The plugin's actions (spec 089 / H68 §5), through `/v1/actions`, MCP and the CLI. Switched off,
//! each answers `feature_off` (A-H68-32).

use std::sync::Arc;

use async_trait::async_trait;
use ever_one_core::{Authorizer as _, OneError, PendingEvent, Principal, WorkspaceId};
use ever_one_deploy_api::pipeline::{DeployOptions, DeployOrder, DeploySource, DeployTrigger};
use ever_one_plugin_api::actions::required_str;
use ever_one_plugin_api::{Action, ActionContext};
use ever_one_vcs_api::{CommitState, CommitStatus};
use serde_json::{Value, json};
use sqlx::PgConnection;

use crate::kept::{self, Kept};
use crate::settle::{CONTEXT, PATH};
use crate::write::{self, Asked, Bound, Written};
use crate::{Deps, READ, WRITE, feature_off, store};

/// How many of a resource's documents `app-document.read` shows.
const SHOWN: i64 = 20;

pub(crate) fn all(deps: &Deps) -> Vec<Arc<dyn Action>> {
    vec![
        Arc::new(ReadDocuments(deps.clone())),
        Arc::new(Accept(deps.clone())),
        Arc::new(Update(deps.clone())),
        Arc::new(Check(deps.clone())),
        Arc::new(Schema(deps.clone())),
    ]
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
        // An app without a repository: the versions of the document kept in One.
        let kept = kept::history(&self.0.pool, cx.workspace, resource, SHOWN).await?;
        Ok(
            json!({ "resource": resource, "in_force": in_force, "documents": documents,
                    "kept": kept }),
        )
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

/// `app-document.update` — one value of a resource's App document changed as the smallest change
/// of its text (decisions 27 to 29): one commit on the branch its source follows, made again on
/// the new text when the file changed meanwhile; a pull request when the branch is protected, the
/// person asks for one or an assistant asks (decision 57); for an app without a repository, the
/// next version of the document kept in One (its first version comes from an accepted draft,
/// decision 31). When the same value changed since the person read it, they are asked to choose
/// (`moved`). A change that adds an error is refused, as a setting whose value looks like a secret
/// is; elsewhere such a value is written with a warning. Nothing is pushed by force.
struct Update(Deps);

#[async_trait]
impl Action for Update {
    fn name(&self) -> &'static str {
        "app-document.update"
    }
    fn description(&self) -> &'static str {
        "Change one value of a resource's App document (a JSON Pointer and its new value, or remove: true) as the smallest change of its text: one commit on its branch, a pull request when the branch is protected or one is asked for, or the next version of a document kept in One. based_on is the commit (its full id) or version the document was read at. A change that adds an error is refused; warnings name what looks like a secret in the value written."
    }
    fn input_schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "resource": { "type": "string" },
                "path": { "type": "string", "description": "A JSON Pointer: /spec/build/command" },
                "value": { "description": "The new value: any JSON value." },
                "remove": { "type": "boolean", "description": "Take the value out instead." },
                "based_on": {
                    "type": ["string", "integer"],
                    "description": "The full id of the commit the document was read at, never a branch; for a document kept in One, its version."
                },
                "pull_request": { "type": "boolean", "description": "A pull request even when the branch takes the commit." }
            },
            "required": ["resource", "path", "based_on"],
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
        let resource = required_str(&input, "resource")?;
        let path = required_str(&input, "path")?;
        if !path.starts_with('/') {
            return Err(OneError::invalid(
                "`path` is a JSON Pointer from the document's root, such as `/spec/build/command`",
            ));
        }
        let based_on = match input.get("based_on") {
            Some(Value::String(at)) => at.clone(),
            Some(Value::Number(at)) => at.to_string(),
            _ => return Err(OneError::invalid("`based_on` is a commit or a version")),
        };
        let value = new_value(&input)?;
        let warnings = write::looks_secret(path, value);
        let by = cx.principal.account().map(|a| a.to_string());
        // Decision 57: an assistant proposes; a person commits.
        let assistant = matches!(cx.principal, Principal::Assistant { .. });
        let asked = Asked {
            path,
            value,
            based_on: &based_on,
            pull_request: assistant
                || input
                    .get("pull_request")
                    .and_then(Value::as_bool)
                    .unwrap_or(false),
            message: write::message(path, value, by.as_deref()),
        };
        let (written, branch) = match write::connection_of(deps, cx.workspace, resource).await? {
            Some(connection) => {
                // A branch would be read as it is now, and no change since would be seen.
                if !write::is_commit(&based_on) {
                    return Err(OneError::invalid(
                        "`based_on` is the full id of the commit the document was read at (40 or 64 hex digits), not a branch or a short id",
                    ));
                }
                // Decision 57: a commit also needs the right to the repository.
                let tenancy = deps.tenancy.as_ref().ok_or_else(|| {
                    OneError::NotConfigured("no authorizer for the repository's right".into())
                })?;
                tenancy
                    .authorize(&cx.principal, cx.workspace, "sources:write")
                    .await?;
                let bound =
                    Bound::of(deps, &cx.principal, cx.workspace, resource, connection).await?;
                (
                    write::write(&bound, &asked).await?,
                    Some(bound.branch().to_owned()),
                )
            }
            None if assistant => {
                return Err(OneError::forbidden(
                    "an assistant proposes a change: a document kept in One takes it from a person",
                ));
            }
            None => {
                let kept = Kept {
                    pool: &deps.pool,
                    workspace: cx.workspace,
                    resource,
                    principal: &cx.principal,
                    entry: warned(json!({ "path": path }), &warnings),
                };
                (write::write(&kept, &asked).await?, None)
            }
        };
        let reply = warned(
            answer(resource, path, branch.as_deref(), &written),
            &warnings,
        );
        // Decision 58: the value written is audited by its path, never by its value. A version
        // kept in One is written with its entry (`Kept::commit`).
        if branch.is_some() && !matches!(written, Written::Unchanged { .. }) {
            let mut data = reply.clone();
            if let Some(data) = data.as_object_mut() {
                data.remove("resource");
            }
            // The commit is made: the answer says so, and the log keeps what the audit could not.
            if let Err(error) =
                audit(deps, &cx.principal, cx.workspace, resource, data.clone()).await
            {
                tracing::error!(resource, entry = %data, %error,
                    "app-document: a commit was made and its audit entry failed");
            }
        }
        Ok(reply)
    }
}

/// The value `app-document.update` writes; `None` takes it out (`remove: true`).
fn new_value(input: &Value) -> Result<Option<&Value>, OneError> {
    let remove = input
        .get("remove")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    match (input.get("value"), remove) {
        (Some(_), true) => Err(OneError::invalid(
            "either `value` or `remove: true`, not both",
        )),
        (Some(value), false) => Ok(Some(value)),
        (None, true) => Ok(None),
        (None, false) => Err(OneError::invalid(
            "`value` is required (or `remove: true` to take the value out)",
        )),
    }
}

/// `reply` with the warnings of the value written, when there are any.
fn warned(mut reply: Value, warnings: &[Value]) -> Value {
    if !warnings.is_empty() {
        reply["warnings"] = json!(warnings);
    }
    reply
}

/// What `app-document.update` answers (and audits, without the resource).
fn answer(resource: &str, path: &str, branch: Option<&str>, written: &Written) -> Value {
    match (written, branch) {
        (Written::Unchanged { at }, _) => {
            json!({ "resource": resource, "path": path, "state": "unchanged", "at": at })
        }
        (Written::Committed { commit, parent }, Some(branch)) => json!({
            "resource": resource, "path": path, "state": "committed", "branch": branch,
            "commit": commit, "parent": parent
        }),
        // A document kept in One: its versions are numbers.
        (Written::Committed { commit, parent }, None) => json!({
            "resource": resource, "path": path, "state": "kept",
            "version": commit.parse::<i64>().ok(), "based_on": parent.parse::<i64>().ok()
        }),
        (
            Written::Proposed {
                branch: head,
                commit,
                change,
            },
            _,
        ) => json!({
            "resource": resource, "path": path, "state": "pull_request", "branch": head,
            "into": branch, "commit": commit,
            "change_request": { "number": change.number, "url": change.url }
        }),
    }
}

/// Records a value written into `resource`'s document, in a transaction of its own.
async fn audit(
    deps: &Deps,
    principal: &Principal,
    workspace: WorkspaceId,
    resource: &str,
    data: Value,
) -> Result<(), OneError> {
    let mut tx = deps.pool.begin().await.map_err(store::pg)?;
    written(&mut tx, principal, workspace, resource, data).await?;
    tx.commit().await.map_err(store::pg)?;
    Ok(())
}

/// Records a value written into `resource`'s document in the audit log, with the caller's `tx`.
pub(crate) async fn written(
    tx: &mut PgConnection,
    principal: &Principal,
    workspace: WorkspaceId,
    resource: &str,
    data: Value,
) -> Result<(), OneError> {
    let entry = ever_one_audit::Entry::new(principal, "app_document.value_written")
        .target(resource.to_owned())
        .data(data)
        .in_workspace(workspace);
    ever_one_audit::record(tx, &entry)
        .await
        .map_err(OneError::from)?;
    Ok(())
}

/// `app-document.check` — the check the editor calls while typing (decision 8): the text's
/// issues, each at its line and column with its fix as a change of the text when one is proven,
/// and the data it holds for the form. The form only: no target, no repository, nothing stored.
struct Check(Deps);

#[async_trait]
impl Action for Check {
    fn name(&self) -> &'static str {
        "app-document.check"
    }
    fn description(&self) -> &'static str {
        "Check the text of an App document as the editor does while typing: its issues with line, column and a fix as a text change when one is proven, its version and the data it holds. Nothing is stored."
    }
    fn input_schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": { "text": { "type": "string" } },
            "required": ["text"],
            "additionalProperties": false
        })
    }
    // Decision 57 names `:check` for developers; a plugin's own verbs are its read and write here,
    // so the developer's `write` stands for it (a viewer does not check).
    fn permission(&self) -> &'static str {
        WRITE
    }
    async fn run(&self, _cx: &ActionContext, input: Value) -> Result<Value, OneError> {
        if !self.0.on {
            return Err(feature_off());
        }
        let text = required_str(&input, "text")?;
        let read = ever_one_app_document::read(text);
        let errors = read
            .issues
            .iter()
            .filter(|i| i.level == ever_one_app_document::AppIssueLevel::Error)
            .count();
        Ok(json!({
            "hash": read.hash,
            "version": read.version,
            "errors": errors,
            "issues": read.issues,
            "value": read.value,
        }))
    }
}

/// `app-document.schema` — the JSON Schema of an App document of version 2, as the route
/// `/v1/app-document/schema/2.json` publishes it (decision 8).
struct Schema(Deps);

#[async_trait]
impl Action for Schema {
    fn name(&self) -> &'static str {
        "app-document.schema"
    }
    fn description(&self) -> &'static str {
        "The JSON Schema of an App document of version 2, and where it is published for editors."
    }
    fn input_schema(&self) -> Value {
        json!({ "type": "object", "properties": {}, "additionalProperties": false })
    }
    fn permission(&self) -> &'static str {
        READ
    }
    async fn run(&self, _cx: &ActionContext, _input: Value) -> Result<Value, OneError> {
        if !self.0.on {
            return Err(feature_off());
        }
        let schema: Value = serde_json::from_str(ever_one_app_document::APP_DOCUMENT_SCHEMA)
            .map_err(|e| OneError::internal(format!("the App document schema: {e}")))?;
        Ok(json!({
            "version": 2,
            "url": format!("/v1/{}{}", crate::MANIFEST.id.as_str(), crate::http::SCHEMA_ROUTE),
            "schema": schema,
        }))
    }
}
