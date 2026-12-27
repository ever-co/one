//! Variable actions (spec 030 / H09 decision 28) — the assistant's tools, `/v1/actions`
//! (`ever-one vars`), MCP, and the routes under `/v1/secrets/variables` and
//! `/v1/secrets/resources/{id}/…`. Names use the plugin's declared token prefix `variables`
//! (`Plugin::token_prefixes`). No action returns a secret value (R80).

use async_trait::async_trait;
use ever_one_core::OneError;
use ever_one_plugin_api::actions::required_str;
use ever_one_plugin_api::{Action, ActionContext};
use ever_one_secrets_api::config::Phase;
use serde::de::DeserializeOwned;
use serde_json::{Value, json};

use crate::Deps;
use crate::ops::{self, Actor, PlaceInput};

pub(crate) fn actor(cx: &ActionContext) -> Actor {
    Actor {
        principal: cx.principal.clone(),
        workspace: cx.workspace,
    }
}

fn parse<T: DeserializeOwned>(input: Value) -> Result<T, OneError> {
    serde_json::from_value(input).map_err(|e| OneError::invalid(format!("invalid-input: {e}")))
}

fn to_json<T: serde::Serialize>(value: &T) -> Result<Value, OneError> {
    serde_json::to_value(value).map_err(OneError::internal)
}

macro_rules! action {
    ($ty:ident, $name:literal, $desc:literal, $perm:literal, $destructive:literal, $schema:expr, |$deps:ident, $cx:ident, $input:ident| $body:expr) => {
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
            fn destructive(&self) -> bool {
                $destructive
            }
            async fn run(&self, $cx: &ActionContext, $input: Value) -> Result<Value, OneError> {
                let $deps = self.0.as_ref().ok_or_else(|| {
                    OneError::NotConfigured("the secrets plugin is not started".into())
                })?;
                $body
            }
        }
    };
}

/// The properties that name a place (exactly one of the first four).
fn place_properties() -> serde_json::Map<String, Value> {
    let Value::Object(map) = json!({
        "workspace": { "type": "boolean", "description": "The workspace's shared variables" },
        "project": { "type": "string", "description": "A project's slug: its shared variables" },
        "environment": { "type": "string", "description": "An environment's id (env_…): its variables" },
        "resource": { "type": "string", "description": "A resource's id (res_…): its own variables" },
        "environment_name": { "type": "string", "description": "Narrows a workspace or project variable to one environment name (e.g. production)" }
    }) else {
        return serde_json::Map::new();
    };
    map
}

fn with_place(extra: Value, required: &[&str]) -> Value {
    let mut properties = place_properties();
    if let Value::Object(more) = extra {
        properties.extend(more);
    }
    json!({ "type": "object", "properties": properties, "required": required,
            "additionalProperties": false })
}

fn phase_of(input: &Value) -> Result<Phase, OneError> {
    match input.get("phase").and_then(Value::as_str) {
        None | Some("runtime") => Ok(Phase::Runtime),
        Some("build") => Ok(Phase::Build),
        Some(other) => Err(OneError::invalid(format!(
            "`phase` is `runtime` or `build`, not `{other}`"
        ))),
    }
}

action!(
    ListVariables,
    "variables.list",
    "List the variables of a workspace, project, environment or resource (secret values are never shown).",
    "secrets:read",
    false,
    with_place(json!({}), &[]),
    |deps, cx, input| {
        let place: PlaceInput = parse(input)?;
        to_json(&ops::list(deps, &actor(cx), &place).await?)
    }
);

action!(
    GetVariable,
    "variables.get",
    "Show one variable by id (var_…); a secret's value is never shown.",
    "secrets:read",
    false,
    json!({ "type": "object", "properties": {
        "id": { "type": "string", "description": "The variable's id (var_…)" }
    }, "required": ["id"], "additionalProperties": false }),
    |deps, cx, input| to_json(&ops::get(deps, &actor(cx), required_str(&input, "id")?).await?)
);

action!(
    SetVariable,
    "variables.set",
    "Set a variable (create or replace by name) at a workspace, project, environment or resource: plain, secret (write-only), a ${{ }} reference, a generated value (made once) or a mounted file.",
    "secrets:write",
    false,
    with_place(
        json!({
            "name": { "type": "string", "minLength": 1, "maxLength": 128, "description": "[A-Za-z_][A-Za-z0-9_]*, not under ONE_, EVER_ONE_, EVER_AUTH_" },
            "kind": { "type": "string", "enum": ["plain", "secret", "reference", "generated", "file", "external"], "description": "Default: generated with a generator, file with a mount, external with an external key, reference when the value holds ${{ }}, else plain" },
            "value": { "type": "string", "maxLength": 1_048_576, "description": "The value, at most 64 KiB (a secret's is never shown again); a file's content, at most 1 MiB",
                        // The assistant keeps the value only when the call says
                        // it is not a secret; a call without `kind` may set an existing secret.
                        "x-kept-when": [ { "kind": "plain" }, { "kind": "reference" },
                                         { "kind": "file", "file": { "secret": false } } ] },
            "generator": { "type": "object", "description": "Makes a generated variable's value, once: {\"type\": \"password\", \"length\": 32, \"charset\": \"alnum|ascii_printable|hex\"}, hex or base64 {bytes}, uuid, ulid, keypair {algorithm: ed25519|p256|rsa-2048|rsa-4096} (public key in NAME_PUBLIC), htpasswd {user} (password in NAME_PASSWORD), username {prefix, length, lowercase}, jwt {secret: a variable's name, claims}" },
            "external": { "type": "object", "description": "Reads a key of a bound secret manager at deploy: {\"binding\": a binding's label, \"path\": the path in the manager, \"key\": the key}. The same as the reference ${{ ext:<binding>/<path>#<key> }}." },
            "file": { "type": "object", "description": "Mounts the value as a file: {\"mount_path\": \"/etc/app/app.conf\", \"mode\": 292, \"uid\", \"gid\", \"render\": expand ${{ }} in the content, \"secret\": keep the content as a secret}" },
            "backend": { "type": "string", "description": "Where a secret is kept (default: the project's backend, ever for the workspace)" },
            "phase": { "type": "string", "enum": ["runtime", "build", "both"] },
            "inherit": { "type": "boolean", "description": "A shared (workspace/project) variable every resource receives without referencing it" },
            "multiline": { "type": "boolean" },
            "literal": { "type": "boolean", "description": "Keep ${{ }} as text" },
            "required": { "type": "boolean", "description": "A release is refused while it has no value" },
            "description": { "type": "string", "maxLength": 500 },
            "position": { "type": "integer" },
            "replace": { "type": "boolean", "description": "Allow changing an existing variable's kind" }
        }),
        &["name"]
    ),
    |deps, cx, input| {
        let input: ops::SetInput = parse(input)?;
        to_json(&ops::set(deps, &actor(cx), input).await?)
    }
);

action!(
    UnsetVariable,
    "variables.unset",
    "Remove a variable by id (var_…); resources that use it show a configuration change.",
    "secrets:write",
    true,
    json!({ "type": "object", "properties": {
        "id": { "type": "string", "description": "The variable's id (var_…)" }
    }, "required": ["id"], "additionalProperties": false }),
    |deps, cx, input| ops::unset(deps, &actor(cx), required_str(&input, "id")?).await
);

action!(
    RotateVariable,
    "variables.rotate",
    "Make a generated variable's value anew (and its public key or password sibling with it); resources that use it show a configuration change. Needs the variable's name typed as confirmation.",
    "secrets:write",
    true,
    json!({ "type": "object", "properties": {
        "id": { "type": "string", "description": "The variable's id (var_…)" },
        "confirm": { "type": "string", "description": "The variable's name, typed to confirm" }
    }, "required": ["id", "confirm"], "additionalProperties": false }),
    |deps, cx, input| {
        to_json(
            &crate::rotate::rotate(
                deps,
                &actor(cx),
                required_str(&input, "id")?,
                required_str(&input, "confirm")?,
            )
            .await?,
        )
    }
);

action!(
    ResolveVariables,
    "variables.resolve",
    "Show what a resource receives: every name, its source and plain value (<set> for secrets), its files, and whether its configuration differs from the running release's.",
    "secrets:read",
    false,
    json!({ "type": "object", "properties": {
        "resource": { "type": "string", "description": "The resource's id (res_…)" },
        "phase": { "type": "string", "enum": ["runtime", "build"] }
    }, "required": ["resource"], "additionalProperties": false }),
    |deps, cx, input| {
        let phase = phase_of(&input)?;
        let resource = required_str(&input, "resource")?;
        let a = actor(cx);
        let view = ops::resolve(deps, &a, resource, phase).await?;
        let settings = ops::settings(
            deps,
            &a,
            ops::SettingsInput {
                resource: resource.to_owned(),
                ..ops::SettingsInput::default()
            },
            false,
        )
        .await?;
        let mut out = to_json(&view)?;
        out["settings"] = settings;
        // Decision 22: the `ConfigChanged` condition, while the configuration differs from the
        // running release's.
        if let Some(drift) = crate::drift::of(deps, resource).await? {
            out["drift"] = drift;
        }
        Ok(out)
    }
);

action!(
    ImportVariables,
    "variables.import",
    "Import a .env text into the variables of a workspace, project, environment or resource. Without `apply` it is a dry run that says what each entry would do (create, update, unchanged, conflict) and changes nothing. Names that look like secrets become secrets. Values are never repeated in the answer.",
    "secrets:write",
    false,
    with_place(
        json!({
            "text": { "type": "string", "maxLength": 1_048_576, "description": "The .env text: KEY=value lines, quotes, multi-line quoted values, an `export ` prefix, # comments",
                       // The assistant keeps none of the text
                       // (a line of a multi-line quoted value can read like `NAME=`); the
                       // import's answer names the entries, never a value.
                       "x-kept-when": [] },
            "apply": { "type": "boolean", "description": "Make the changes (default: a dry run)" },
            "expand": { "type": "boolean", "description": "Replace ${VAR} and $VAR with earlier entries of the same text (default: kept as text)" },
            "secret": { "type": "array", "maxItems": 500, "items": { "type": "string" }, "description": "Names imported as secrets whatever they look like" },
            "plain": { "type": "array", "maxItems": 500, "items": { "type": "string" }, "description": "Names imported as plain values whatever they look like" },
            "skip": { "type": "array", "maxItems": 500, "items": { "type": "string" }, "description": "Names left out" }
        }),
        &["text"]
    ),
    |deps, cx, input| {
        let input: crate::envfile::ImportInput = parse(input)?;
        to_json(&crate::envfile::import(deps, &actor(cx), input).await?)
    }
);

action!(
    ExportVariables,
    "variables.export",
    "Export what a resource receives as .env text or JSON: names, sources and plain values. Secret values are never part of it.",
    "secrets:read",
    false,
    json!({ "type": "object", "properties": {
        "resource": { "type": "string", "description": "The resource's id (res_…)" },
        "format": { "type": "string", "enum": ["env", "json"], "description": "Default: env" },
        "phase": { "type": "string", "enum": ["runtime", "build"] }
    }, "required": ["resource"], "additionalProperties": false }),
    |deps, cx, input| {
        let input: crate::envfile::ExportInput = parse(input)?;
        crate::envfile::export(deps, &actor(cx), &input).await
    }
);

action!(
    VariableSettings,
    "variables.settings",
    "Change a resource's configuration settings: predefined EVER_ONE_* values on or off, and what a configuration change does (notify, redeploy, restart).",
    "secrets:write",
    false,
    json!({ "type": "object", "properties": {
        "resource": { "type": "string", "description": "The resource's id (res_…)" },
        "predefined": { "type": "boolean" },
        "config_change": { "type": "string", "enum": ["notify", "redeploy", "restart"] }
    }, "required": ["resource"], "additionalProperties": false }),
    |deps, cx, input| {
        let input: ops::SettingsInput = parse(input)?;
        ops::settings(deps, &actor(cx), input, true).await
    }
);

action!(
    ListBindings,
    "secrets.bindings",
    "List the external secret managers bound to the workspace (labels, settings and assignments; never a credential) and the managers that can be bound.",
    "secrets:read",
    false,
    json!({ "type": "object", "properties": {}, "additionalProperties": false }),
    |deps, cx, _input| crate::bindings::list(deps, &actor(cx)).await
);

action!(
    Bind,
    "secrets.bind",
    "Bind an external secret manager to the workspace, or change the binding with this label: its settings, its credential (never shown again) and the projects and environments that may read keys through it.",
    "secrets:manage",
    false,
    json!({ "type": "object", "properties": {
        "label": { "type": "string", "minLength": 1, "maxLength": 64, "description": "Letters, digits, - and _; written in ${{ ext:<label>/<path>#<key> }}" },
        "backend": { "type": "string", "description": "The secret manager (see secrets.bindings for those available); required for a new binding" },
        "config": { "type": "object", "description": "The manager's settings, never a credential. openbao: {\"addr\": \"https://bao.example:8200\", \"mount\": \"secret\", \"namespace\"}; doppler: {\"project\"}; aws: {\"region\", \"service\": \"secretsmanager\" or \"ssm\"}; gcp: {\"project\"}; azure: {\"vault\", \"tenant\", \"client_id\"}; infisical: {\"project\", \"addr\"}" },
        "credential": { "type": "string", "maxLength": 16384, "writeOnly": true, "description": "The credential: a token, a client secret, or the manager's key as JSON (an AWS access key, a Google service account's key file, an Infisical machine identity); never shown again" },
        "assignments": { "type": "array", "maxItems": 200, "description": "Where keys may be read: replaces the list", "items": {
            "type": "object", "properties": {
                "project": { "type": "string", "description": "A project's slug" },
                "environments": { "type": "array", "maxItems": 100, "items": { "type": "string" }, "description": "Environment ids (env_…); none means every environment of the project" }
            }, "required": ["project"], "additionalProperties": false } }
    }, "required": ["label"], "additionalProperties": false }),
    |deps, cx, input| {
        let input: crate::bindings::BindInput = parse(input)?;
        crate::bindings::bind(deps, &actor(cx), input).await
    }
);

action!(
    Unbind,
    "secrets.unbind",
    "Remove an external secret manager's binding (by label or id) and its credential; variables that read keys through it stop resolving.",
    "secrets:manage",
    true,
    json!({ "type": "object", "properties": {
        "binding": { "type": "string", "description": "The binding's label or id (sbd_…)" }
    }, "required": ["binding"], "additionalProperties": false }),
    |deps, cx, input| {
        crate::bindings::unbind(deps, &actor(cx), required_str(&input, "binding")?).await
    }
);

action!(
    BindingKeys,
    "secrets.keys",
    "List the key names under a path of a bound secret manager (names only, never values).",
    "secrets:read",
    false,
    json!({ "type": "object", "properties": {
        "binding": { "type": "string", "description": "The binding's label or id (sbd_…)" },
        "path": { "type": "string", "maxLength": 512, "description": "The path in the secret manager" }
    }, "required": ["binding", "path"], "additionalProperties": false }),
    |deps, cx, input| {
        crate::bindings::keys(
            deps,
            &actor(cx),
            required_str(&input, "binding")?,
            required_str(&input, "path")?,
        )
        .await
    }
);

/// Every action of the plugin, with its dependencies once started.
pub(crate) fn all(deps: Option<&Deps>) -> Vec<std::sync::Arc<dyn Action>> {
    let d = || deps.cloned();
    vec![
        std::sync::Arc::new(ListVariables(d())),
        std::sync::Arc::new(GetVariable(d())),
        std::sync::Arc::new(SetVariable(d())),
        std::sync::Arc::new(UnsetVariable(d())),
        std::sync::Arc::new(RotateVariable(d())),
        std::sync::Arc::new(ResolveVariables(d())),
        std::sync::Arc::new(VariableSettings(d())),
        std::sync::Arc::new(ImportVariables(d())),
        std::sync::Arc::new(ExportVariables(d())),
        std::sync::Arc::new(ListBindings(d())),
        std::sync::Arc::new(Bind(d())),
        std::sync::Arc::new(Unbind(d())),
        std::sync::Arc::new(BindingKeys(d())),
    ]
}
