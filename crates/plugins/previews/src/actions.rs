//! The plugin's actions (spec 033 / H12 decision 24): the assistant's tools, `/v1/actions`, MCP,
//! and the routes under `/v1/previews`. The permission is checked and the input validated against
//! the schema before a body runs.

use std::sync::Arc;

use async_trait::async_trait;
use ever_one_core::{OneError, WorkspaceId};
use ever_one_deploy_api::PreviewRef;
use ever_one_plugin_api::actions::required_str;
use ever_one_plugin_api::{Action, ActionContext};
use serde_json::{Value, json};

use crate::{APPROVE, Deps, MANAGE, READ, store};

macro_rules! action {
    ($ty:ident, $name:literal, $desc:literal, $perm:expr, $schema:expr, |$deps:ident, $cx:ident, $input:ident| $body:expr) => {
        pub(crate) struct $ty(pub(crate) Option<Deps>);

        #[async_trait]
        impl Action for $ty {
            fn name(&self) -> &'static str {
                $name
            }
            fn description(&self) -> &'static str {
                $desc
            }
            fn input_schema(&self) -> Value {
                $schema
            }
            fn permission(&self) -> &'static str {
                $perm
            }
            async fn run(&self, $cx: &ActionContext, $input: Value) -> Result<Value, OneError> {
                let $deps = self.0.as_ref().ok_or_else(|| {
                    OneError::NotConfigured("the previews plugin is not started".into())
                })?;
                $body
            }
        }
    };
}

/// Every action, started or not (`None`: answers `NotConfigured`).
pub(crate) fn all(deps: Option<&Deps>) -> Vec<Arc<dyn Action>> {
    let d = || deps.cloned();
    vec![
        Arc::new(Create(d())),
        Arc::new(List(d())),
        Arc::new(Get(d())),
        Arc::new(DestroyAction(d())),
        Arc::new(Approve(d())),
        Arc::new(Extend(d())),
        Arc::new(Wake(d())),
        Arc::new(SettingsGet(d())),
        Arc::new(SettingsSet(d())),
    ]
}

/// An image named by digest (`registry/repo@sha256:<64 hex>`): what a CI-built preview deploys.
fn digest_reference(reference: &str) -> bool {
    let Some((name, digest)) = reference.rsplit_once("@sha256:") else {
        return false;
    };
    !name.is_empty()
        && reference.len() <= 300
        && !reference.chars().any(char::is_whitespace)
        && digest.len() == 64
        && digest
            .bytes()
            .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase())
}

fn commit(sha: &str) -> bool {
    (sha.len() == 40 || sha.len() == 64)
        && sha
            .bytes()
            .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase())
}

async fn group(deps: &Deps, workspace: WorkspaceId, id: &str) -> Result<store::Preview, OneError> {
    let mut conn = deps.pool.acquire().await.map_err(store::pg)?;
    store::get(&mut conn, workspace, id)
        .await?
        .ok_or_else(|| OneError::not_found("preview"))
}

action!(
    Create,
    "previews.create",
    "Create or update a project's preview of a ref (a branch, a tag, pr:42, a commit), optionally of a commit or of an image built outside CI (by digest): every app, static site and stack of the template environment gets an instance and is deployed.",
    MANAGE,
    json!({ "type": "object", "properties": {
        "project": { "type": "string", "description": "The project's slug" },
        "ref": { "type": "string", "minLength": 1, "maxLength": 300, "description": "feature/x, refs/pull/42/head, pr:42, branch:feature/x" },
        "commit": { "type": "string", "description": "A full commit id to deploy" },
        "image": { "type": "string", "description": "An image by digest (registry/repo@sha256:…) built outside CI" }
    }, "required": ["project", "ref"], "additionalProperties": false }),
    |deps, cx, input| {
        let project = deps
            .projects
            .resolve(cx.workspace, required_str(&input, "project")?)
            .await?;
        let raw = required_str(&input, "ref")?;
        let ref_key = PreviewRef::from_key_or_ref(raw)
            .ok_or_else(|| OneError::invalid(format!("invalid-ref: `{raw}` is not a ref")))?
            .key();
        let commit_sha = input["commit"].as_str();
        if commit_sha.is_some_and(|c| !commit(c)) {
            return Err(OneError::invalid(
                "invalid-commit: a full, lower-case commit id",
            ));
        }
        let image = input["image"].as_str();
        if image.is_some_and(|i| !digest_reference(i)) {
            return Err(OneError::invalid(
                "invalid-image: an image by digest (registry/repository@sha256:<64 hex>)",
            ));
        }
        let id = crate::requests::start_preview(
            deps,
            &crate::requests::PreviewRequest {
                workspace: cx.workspace,
                project_id: &project.id,
                ref_key: &ref_key,
                origin: "manual",
                commit: commit_sha,
                image,
                principal: &cx.principal,
                trust: "trusted",
                pending: false,
                number: None,
                head_ref: None,
                source_branch: None,
                host: None,
                repo: None,
            },
        )
        .await?;
        let made = group(deps, cx.workspace, &id).await?;
        serde_json::to_value(made).map_err(OneError::internal)
    }
);

action!(
    List,
    "previews.list",
    "List a project's previews, newest first: their ref, status, instances and expiry.",
    READ,
    json!({ "type": "object", "properties": {
        "project": { "type": "string", "description": "The project's slug" },
        "destroyed": { "type": "boolean", "description": "Destroyed previews too" }
    }, "required": ["project"], "additionalProperties": false }),
    |deps, cx, input| {
        let project = deps
            .projects
            .resolve(cx.workspace, required_str(&input, "project")?)
            .await?;
        let mut conn = deps.pool.acquire().await.map_err(store::pg)?;
        let previews = store::list(
            &mut conn,
            cx.workspace,
            &project.id,
            input["destroyed"].as_bool().unwrap_or(false),
        )
        .await?;
        Ok(json!({ "previews": previews }))
    }
);

action!(
    Get,
    "previews.get",
    "One preview: its ref, status, instances and expiry, or why it failed.",
    READ,
    json!({ "type": "object", "properties": {
        "preview": { "type": "string", "description": "prv_…" }
    }, "required": ["preview"], "additionalProperties": false }),
    |deps, cx, input| {
        let found = group(deps, cx.workspace, required_str(&input, "preview")?).await?;
        serde_json::to_value(found).map_err(OneError::internal)
    }
);

action!(
    DestroyAction,
    "previews.destroy",
    "Destroy a preview: its instances' workloads, then the instances; its hosts stay reserved for the ref.",
    MANAGE,
    json!({ "type": "object", "properties": {
        "preview": { "type": "string", "description": "prv_…" }
    }, "required": ["preview"], "additionalProperties": false }),
    |deps, cx, input| {
        let id = required_str(&input, "preview")?;
        let found = group(deps, cx.workspace, id).await?;
        if found.status == "destroyed" {
            return serde_json::to_value(found).map_err(OneError::internal);
        }
        let program =
            crate::requests::start_destroy(deps, cx.workspace, id, &found.ref_key, &cx.principal)
                .await?;
        Ok(json!({ "preview": id, "program": program }))
    }
);

action!(
    Approve,
    "previews.approve",
    "Approve an untrusted pull request's preview at the head commit shown: it builds that commit only; a new push waits for a new approval.",
    APPROVE,
    json!({ "type": "object", "properties": {
        "preview": { "type": "string", "description": "prv_…" },
        "head_sha": { "type": "string", "description": "The head commit shown when approving; refused if the head has moved since" }
    }, "required": ["preview", "head_sha"], "additionalProperties": false }),
    |deps, cx, input| {
        let id = required_str(&input, "preview")?;
        let shown = required_str(&input, "head_sha")?;
        let found = group(deps, cx.workspace, id).await?;
        if found.status != "pending_approval" {
            return Err(OneError::Conflict(format!(
                "not-pending: the preview is `{}`, not waiting for an approval",
                found.status
            )));
        }
        let by = cx
            .principal
            .account()
            .map_or_else(|| "platform".to_owned(), |a| a.to_string());
        // Decision 10: the approval binds to the commit that was shown, and only while it is the
        // head.
        if !crate::requests::approve_head(deps, &found, shown, &by, &cx.principal, "console")
            .await?
        {
            return Err(OneError::Conflict(
                "head-moved: the pull request has a newer head; look at it and approve again"
                    .into(),
            ));
        }
        let approved = group(deps, cx.workspace, id).await?;
        serde_json::to_value(approved).map_err(OneError::internal)
    }
);

action!(
    Extend,
    "previews.extend",
    "Keep a preview longer: its expiry moves to 30 days after the later of now and the current expiry.",
    MANAGE,
    json!({ "type": "object", "properties": {
        "preview": { "type": "string", "description": "prv_…" }
    }, "required": ["preview"], "additionalProperties": false }),
    |deps, cx, input| {
        let id = required_str(&input, "preview")?;
        group(deps, cx.workspace, id).await?;
        if crate::lifetime::extend(deps, cx.workspace, id, &cx.principal)
            .await?
            .is_none()
        {
            return Err(OneError::Conflict(
                "gone: the preview is being destroyed".into(),
            ));
        }
        let extended = group(deps, cx.workspace, id).await?;
        serde_json::to_value(extended).map_err(OneError::internal)
    }
);

action!(
    Wake,
    "previews.wake",
    "Wake a sleeping preview: its instances start again on the release they ran.",
    MANAGE,
    json!({ "type": "object", "properties": {
        "preview": { "type": "string", "description": "prv_…" }
    }, "required": ["preview"], "additionalProperties": false }),
    |deps, cx, input| {
        let id = required_str(&input, "preview")?;
        let found = group(deps, cx.workspace, id).await?;
        if !crate::lifetime::wake(deps, cx.workspace, &found, &cx.principal).await? {
            return Err(OneError::Conflict(format!(
                "not-sleeping: the preview is `{}`",
                found.status
            )));
        }
        let woken = group(deps, cx.workspace, id).await?;
        serde_json::to_value(woken).map_err(OneError::internal)
    }
);

action!(
    SettingsGet,
    "previews.settings_get",
    "A project's preview settings: every key with its value, the defaults where none was set.",
    READ,
    json!({ "type": "object", "properties": {
        "project": { "type": "string", "description": "The project's slug" }
    }, "required": ["project"], "additionalProperties": false }),
    |deps, cx, input| {
        let project = deps
            .projects
            .resolve(cx.workspace, required_str(&input, "project")?)
            .await?;
        let mut conn = deps.pool.acquire().await.map_err(store::pg)?;
        let found = crate::settings::of_project(&mut conn, cx.workspace, &project.id).await?;
        serde_json::to_value(found).map_err(OneError::internal)
    }
);

action!(
    SettingsSet,
    "previews.settings_set",
    "Replace a project's preview settings; a key left out takes its default. Refused, naming the first problem, when a value is out of range. A raised max_active starts waiting previews.",
    MANAGE,
    json!({ "type": "object", "properties": {
        "project": { "type": "string", "description": "The project's slug" },
        "settings": { "type": "object", "description": "The settings (spec 033 §3): every key optional" }
    }, "required": ["project", "settings"], "additionalProperties": false }),
    |deps, cx, input| {
        let project = deps
            .projects
            .resolve(cx.workspace, required_str(&input, "project")?)
            .await?;
        let parsed = crate::Settings::parse(&input["settings"])?;
        let by = cx.principal.account().map(|a| a.to_string());
        {
            let mut tx = deps.pool.begin().await.map_err(store::pg)?;
            crate::settings::save(&mut tx, cx.workspace, &project.id, &parsed, by.as_deref())
                .await?;
            ever_one_audit::record(
                &mut tx,
                &ever_one_audit::Entry::new(&cx.principal, "preview.settings_changed")
                    .in_workspace(cx.workspace)
                    .target(format!("project:{}", project.id))
                    .data(json!({ "max_active": parsed.max_active,
                                  "pull_requests": parsed.pull_requests })),
            )
            .await
            .map_err(OneError::from)?;
            tx.commit().await.map_err(store::pg)?;
        }
        // Decision 21: a raised cap starts waiting previews now.
        crate::caps::fill(deps, &project.id, parsed.max_active).await?;
        serde_json::to_value(parsed).map_err(OneError::internal)
    }
);

#[cfg(test)]
mod tests {
    use super::{commit, digest_reference};

    #[test]
    fn images_go_by_digest_and_commits_in_full() {
        let digest = "a".repeat(64);
        assert!(digest_reference(&format!(
            "ghcr.io/acme/web@sha256:{digest}"
        )));
        assert!(!digest_reference("ghcr.io/acme/web:latest"));
        assert!(!digest_reference(&format!("@sha256:{digest}")));
        assert!(!digest_reference(&format!(
            "ghcr.io/acme/web@sha256:{}",
            "A".repeat(64)
        )));
        assert!(!digest_reference(&format!("ghcr.io/a b@sha256:{digest}")));
        assert!(commit(&"0".repeat(40)));
        assert!(!commit("abc123"));
    }
}
