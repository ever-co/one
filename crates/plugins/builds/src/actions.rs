//! The plugin's actions (spec 032 decision 35): the assistant's tools, `/v1/actions`, MCP, and the
//! routes under `/v1/builds`. The permission is checked and the input validated against the
//! schema before a body runs.

use std::sync::Arc;

use async_trait::async_trait;
use ever_one_core::OneError;
use ever_one_plugin_api::actions::required_str;
use ever_one_plugin_api::{Action, ActionContext};
use serde_json::{Value, json};

use ever_one_build_api::{ExecutorError, PruneScope};

use crate::Deps;
use crate::builder::{self, StartOrder};
use crate::store;

macro_rules! action {
    ($ty:ident, $name:literal, $desc:literal, $perm:literal, $schema:expr, |$deps:ident, $cx:ident, $input:ident| $body:expr) => {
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
                    OneError::NotConfigured("the builds plugin is not started".into())
                })?;
                $body
            }
        }
    };
}

fn id_prop(what: &str) -> Value {
    json!({ "type": "string", "minLength": 1, "maxLength": 64, "description": what })
}

action!(
    List,
    "builds.list",
    "List this workspace's builds, newest first (of one resource when named): status, commit, builder, images and the last log lines.",
    "builds:read",
    json!({ "type": "object", "properties": {
        "resource": id_prop("A resource id (res_…)."),
        "before": id_prop("A build id: list the builds started before it."),
        "limit": { "type": "integer", "minimum": 1, "maximum": 100 }
    }, "additionalProperties": false }),
    |deps, cx, input| {
        let limit = input["limit"].as_i64().unwrap_or(25);
        let builds = store::list(
            &deps.pool,
            cx.workspace,
            input["resource"].as_str(),
            input["before"].as_str(),
            limit,
        )
        .await?;
        let next = (i64::try_from(builds.len()).unwrap_or(i64::MAX) == limit)
            .then(|| {
                builds
                    .last()
                    .and_then(|b| b["id"].as_str())
                    .map(str::to_owned)
            })
            .flatten();
        Ok(json!({ "builds": builds, "next": next }))
    }
);

action!(
    Get,
    "builds.get",
    "Show one build of this workspace: where it ran, its status, the images it made and its last log lines.",
    "builds:read",
    json!({ "type": "object", "properties": { "build": id_prop("A build id (bld_…).") },
            "required": ["build"], "additionalProperties": false }),
    |deps, cx, input| store::get(&deps.pool, cx.workspace, required_str(&input, "build")?).await
);

action!(
    Start,
    "builds.start",
    "Build a resource's image from its source: from a validated upload, a commit, or the newest commit of its bound branch or tag. The build runs on one of the workspace's builders, never on the API servers.",
    "builds:create",
    json!({ "type": "object", "properties": {
        "resource": id_prop("A resource id (res_…)."),
        "commit": { "type": "string", "pattern": "^[0-9a-f]{40}([0-9a-f]{24})?$",
                    "description": "The commit to build (default: the source's newest)." },
        "no_cache": { "type": "boolean", "description": "Build without the cache (and without reusing an identical build)." },
        "force": { "type": "boolean", "description": "Build even when a build of the same inputs exists." },
        "untrusted": { "type": "boolean", "description": "Treat the source as untrusted (a fork's change): the build reads the cache and never writes it, and is refused on a registry that cannot narrow its push grant to the build (only the built-in registry and acr can)." },
        "debug": { "type": "boolean", "description": "Add BuildKit's plain progress to the build's log." }
    }, "required": ["resource"], "additionalProperties": false }),
    |deps, cx, input| builder::start(
        deps,
        StartOrder {
            workspace: cx.workspace,
            resource: required_str(&input, "resource")?.to_owned(),
            input: input["commit"]
                .as_str()
                .map(|sha| ever_one_deploy_api::pipeline::BuildInput::Commit(sha.to_owned())),
            deployment: None,
            options: crate::run::RunOptions {
                no_cache: input["no_cache"].as_bool().unwrap_or(false),
                force: input["force"].as_bool().unwrap_or(false),
                untrusted: input["untrusted"].as_bool().unwrap_or(false),
                debug: input["debug"].as_bool().unwrap_or(false),
            },
            key: None,
            trigger: "api",
            principal: Some(cx.principal.clone()),
        },
    )
    .await
);

action!(
    Cancel,
    "builds.cancel",
    "Stop a build of this workspace. Only that build stops; its builder slot frees. An ended build stays as it ended.",
    "builds:create",
    json!({ "type": "object", "properties": { "build": id_prop("A build id (bld_…).") },
            "required": ["build"], "additionalProperties": false }),
    |deps, cx, input| builder::cancel(deps, Some(cx.workspace), required_str(&input, "build")?)
        .await
);

action!(
    Logs,
    "builds.logs",
    "Read a build's log, redacted: the first 5,000 lines and the last 45,000, with a marker between when lines were dropped. Read again with `after` set to `next` to follow a running build.",
    "builds:read",
    json!({ "type": "object", "properties": {
        "build": id_prop("A build id (bld_…)."),
        "after": { "type": "integer", "minimum": 0, "description": "The last line number read (0 for the start)." },
        "limit": { "type": "integer", "minimum": 1, "maximum": 5000 }
    }, "required": ["build"], "additionalProperties": false }),
    |deps, cx, input| {
        let build = required_str(&input, "build")?;
        // The build must be the workspace's.
        let row = store::get(&deps.pool, cx.workspace, build).await?;
        let (lines, next) = crate::logs::read(
            &deps.pool,
            build,
            input["after"].as_i64().unwrap_or(0),
            input["limit"].as_i64().unwrap_or(1000),
        )
        .await?;
        Ok(
            json!({ "build": build, "status": row["status"], "lines": lines,
                   "next": next, "total": row["log_lines"], "dropped": row["log_dropped"] }),
        )
    }
);

action!(
    Detect,
    "builds.detect",
    "Show what the detector makes of a resource's source (language, framework, commands, port) and the Dockerfile the `detect` strategy builds from it, at a commit or the newest one. Reads the repository as you; changes nothing.",
    "builds:read",
    json!({ "type": "object", "properties": {
        "resource": id_prop("A resource id (res_…)."),
        "commit": { "type": "string", "pattern": "^[0-9a-f]{40}([0-9a-f]{24})?$" }
    }, "required": ["resource"], "additionalProperties": false }),
    |deps, cx, input| crate::detect::preview(
        deps,
        &cx.principal,
        cx.workspace,
        required_str(&input, "resource")?,
        input["commit"].as_str(),
    )
    .await
);

action!(
    Eject,
    "builds.eject",
    "Write the Dockerfile the `detect` strategy builds from (and a `.dockerignore`) to a new branch `ever/eject-<commit>` of the resource's repository, through its source's connection, and open a change request; once it is merged, the resource can build with `strategy: dockerfile`. Needs `sources:write` as well.",
    "builds:create",
    json!({ "type": "object", "properties": {
        "resource": id_prop("A resource id (res_…)."),
        "commit": { "type": "string", "pattern": "^[0-9a-f]{40}([0-9a-f]{24})?$" }
    }, "required": ["resource"], "additionalProperties": false }),
    |deps, cx, input| crate::detect::eject(
        deps,
        &cx.principal,
        cx.workspace,
        required_str(&input, "resource")?,
        input["commit"].as_str(),
    )
    .await
);

action!(
    CachePrune,
    "builds.cache_prune",
    "Free the build cache of this workspace, or of one of its resources, on every builder that keeps one (builder nodes; a cluster build's cache is the registry's). The bytes freed, and the builders that could not be asked.",
    "builds:manage",
    json!({ "type": "object", "properties": {
        "resource": id_prop("A resource id (res_…): its cache only.")
    }, "additionalProperties": false }),
    |deps, cx, input| {
        let scope = match input["resource"].as_str() {
            Some(resource) => {
                // The resource must be the workspace's.
                let found = deps.specs.get(resource).await?;
                if found.is_none_or(|r| r.workspace != cx.workspace) {
                    return Err(OneError::NotFound(format!("resource {resource}")));
                }
                PruneScope::Resource {
                    workspace: cx.workspace,
                    resource: resource.to_owned(),
                }
            }
            None => PruneScope::Workspace {
                workspace: cx.workspace,
            },
        };
        let mut freed = 0_u64;
        let mut unreached = Vec::new();
        for kind in deps.executors.kinds() {
            let Some(executor) = deps.executors.get(&kind) else {
                continue;
            };
            match executor.prune_cache(&scope).await {
                Ok(report) => freed = freed.saturating_add(report.freed_bytes),
                Err(ExecutorError::Unsupported(_)) => {}
                Err(e) => unreached.push(json!({ "executor": kind, "error": e.to_string() })),
            }
        }
        Ok(json!({ "freed_bytes": freed, "unreached": unreached }))
    }
);

/// Every action of the plugin.
pub(crate) fn all(deps: &Deps) -> Vec<Arc<dyn Action>> {
    with(Some(deps))
}

/// The actions' descriptions without a running plugin (running one answers "not started").
pub(crate) fn described() -> Vec<Arc<dyn Action>> {
    with(None)
}

fn with(deps: Option<&Deps>) -> Vec<Arc<dyn Action>> {
    let d = || deps.cloned();
    vec![
        Arc::new(List(d())),
        Arc::new(Get(d())),
        Arc::new(Start(d())),
        Arc::new(Cancel(d())),
        Arc::new(Logs(d())),
        Arc::new(CachePrune(d())),
        Arc::new(Detect(d())),
        Arc::new(Eject(d())),
    ]
}
