//! Project actions — the assistant's tools, `/v1/actions`, MCP and the CLI.

use std::sync::Arc;

use async_trait::async_trait;
use ever_one_core::OneError;
use ever_one_plugin_api::actions::required_str;
use ever_one_plugin_api::{Action, ActionContext};
use serde_json::{Value, json};

use crate::Deps;
use crate::ops::{self, Actor};
use crate::store;

fn actor(cx: &ActionContext) -> Result<Actor, OneError> {
    Ok(Actor {
        principal: cx.principal.clone(),
        account: cx
            .principal
            .account()
            .ok_or_else(|| OneError::forbidden("sign in required"))?,
        workspace: cx.workspace,
    })
}

fn view(p: &store::Project) -> Value {
    if p.kind == "app" {
        // An app project has no repository (spec 022 / H01 decision 3).
        return json!({
            "slug": p.slug, "name": p.name, "status": p.status, "visibility": p.visibility,
            "kind": p.kind,
        });
    }
    json!({
        "slug": p.slug, "name": p.name, "status": p.status, "visibility": p.visibility,
        "repo": format!("{}:{}/{}", p.provider, p.owner, p.repo), "branch": p.branch,
        "deploy_target": p.deploy_target,
    })
}

macro_rules! action {
    ($ty:ident, $name:literal, $desc:literal, $perm:literal, $destructive:literal, $schema:expr, |$deps:ident, $cx:ident, $input:ident| $body:block) => {
        pub(crate) struct $ty(pub(crate) Deps);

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
            fn destructive(&self) -> bool {
                $destructive
            }
            async fn run(&self, $cx: &ActionContext, $input: Value) -> Result<Value, OneError> {
                let $deps = &self.0;
                $body
            }
        }
    };
}

action!(
    List,
    "projects.list",
    "List the current team's projects.",
    "projects:read",
    false,
    json!({ "type": "object", "properties": {}, "additionalProperties": false }),
    |deps, cx, _input| {
        let mut conn = deps.pool.acquire().await.map_err(store::pg)?;
        Ok(json!(
            store::list(&mut conn, cx.workspace)
                .await?
                .iter()
                .map(view)
                .collect::<Vec<_>>()
        ))
    }
);

action!(
    Get,
    "projects.get",
    "Show one project by its slug.",
    "projects:read",
    false,
    json!({ "type": "object", "properties": { "slug": { "type": "string" } }, "required": ["slug"], "additionalProperties": false }),
    |deps, cx, input| {
        Ok(view(
            &ops::get(deps, cx.workspace, required_str(&input, "slug")?).await?,
        ))
    }
);

action!(
    Create,
    "projects.create",
    "Create a project: a new Git repository (named after the project) plus its registry entry.",
    "projects:create",
    false,
    json!({
        "type": "object",
        "properties": {
            "name": { "type": "string", "minLength": 1, "maxLength": 100 },
            "owner": { "type": "string", "description": "Git owner (user or organisation); default: the person's own account" },
            "visibility": { "type": "string", "enum": ["private", "public"], "description": "default: the team's default, else private" },
            "prompt": { "type": "string", "maxLength": 1000, "description": "Seed the project from this description (R41)" },
            "kind": { "type": "string", "enum": ["zero", "app"], "description": "zero (default): an Ever Zero data repo; app: no repository, resources name their own sources" },
            "request_key": crate::request_keys::schema()
        },
        "required": ["name"], "additionalProperties": false
    }),
    |deps, cx, input| {
        let created = ops::create(
            deps,
            &actor(cx)?,
            ops::Create {
                name: required_str(&input, "name")?.to_owned(),
                owner: input
                    .get("owner")
                    .and_then(Value::as_str)
                    .map(str::to_owned),
                visibility: input
                    .get("visibility")
                    .and_then(Value::as_str)
                    .map(str::to_owned),
                provider: None,
                seed: input
                    .get("prompt")
                    .and_then(Value::as_str)
                    .map(|prompt| ops::Seed::Prompt {
                        prompt: prompt.to_owned(),
                    }),
                kind: input.get("kind").and_then(Value::as_str).map(str::to_owned),
                request_key: input
                    .get("request_key")
                    .and_then(Value::as_str)
                    .map(str::to_owned),
            },
        )
        .await?;
        Ok(view(&created))
    }
);

action!(
    Import,
    "projects.import",
    "Register an existing Git repository as a project.",
    "projects:create",
    false,
    json!({
        "type": "object",
        "properties": {
            "repo_url": { "type": "string", "description": "https://github.com/owner/repo or owner/repo" },
            "name": { "type": "string" },
            "branch": { "type": "string" }
        },
        "required": ["repo_url"], "additionalProperties": false
    }),
    |deps, cx, input| {
        let created = ops::import(
            deps,
            &actor(cx)?,
            ops::Import {
                repo_url: required_str(&input, "repo_url")?.to_owned(),
                name: input.get("name").and_then(Value::as_str).map(str::to_owned),
                branch: input
                    .get("branch")
                    .and_then(Value::as_str)
                    .map(str::to_owned),
                visibility: ops::private(),
            },
        )
        .await?;
        Ok(view(&created))
    }
);

action!(
    Delete,
    "projects.delete",
    "Delete a project from the platform (its Git repository is never touched). `confirm` must repeat the slug exactly. A project that still holds live resources is refused (`not-empty`, with how many of each kind): delete them first.",
    "projects:delete",
    true,
    json!({ "type": "object", "properties": { "slug": { "type": "string" }, "confirm": { "type": "string", "description": "The slug again, typed out: the same confirmation the page asks for." } }, "required": ["slug", "confirm"], "additionalProperties": false }),
    |deps, cx, input| {
        let slug = required_str(&input, "slug")?;
        let confirm = required_str(&input, "confirm")?;
        ops::delete(deps, &actor(cx)?, slug, confirm).await?;
        Ok(json!({ "deleted": slug }))
    }
);

action!(
    SetLabels,
    "projects.labels.set",
    "Replace a project's labels (key=value tags; `ever.*` keys are the platform's and stay as they are).",
    "projects:write",
    false,
    json!({ "type": "object", "properties": {
        "slug": { "type": "string" },
        "labels": { "type": "object", "description": "key=value labels (at most 32)",
                    "additionalProperties": { "type": "string", "maxLength": 63 } }
    }, "required": ["slug", "labels"], "additionalProperties": false }),
    |deps, cx, input| {
        let project = ops::set_labels(
            deps,
            &actor(cx)?,
            required_str(&input, "slug")?,
            &input["labels"],
        )
        .await?;
        Ok(json!({ "slug": project.slug, "labels": project.labels }))
    }
);

/// All project actions.
pub(crate) fn all(deps: &Deps) -> Vec<Arc<dyn Action>> {
    vec![
        Arc::new(List(deps.clone())),
        Arc::new(Get(deps.clone())),
        Arc::new(SetLabels(deps.clone())),
        Arc::new(Create(deps.clone())),
        Arc::new(Import(deps.clone())),
        Arc::new(Delete(deps.clone())),
    ]
}
