//! The plugin's actions (spec 032 decision 35): the assistant's tools, `/v1/actions`, MCP, and the
//! routes under `/v1/registry`. One implementation each; the permission is checked and the input
//! validated against the schema before a body runs.

use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use ever_one_core::OneError;
use ever_one_image_registry_api::{Credential, Flavour, RegistryError, TagQuery};
use ever_one_plugin_api::actions::required_str;
use ever_one_plugin_api::{Action, ActionContext};
use serde_json::{Value, json};

use crate::Deps;
use crate::store::{self, Field, NewRegistry, Patch};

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
                    OneError::NotConfigured("the registry plugin is not started".into())
                })?;
                $body
            }
        }
    };
}

fn flavours() -> Value {
    json!(
        Flavour::ALL
            .iter()
            .filter(|f| **f != Flavour::Builtin)
            .map(|f| f.as_str())
            .collect::<Vec<_>>()
    )
}

fn credential_prop() -> Value {
    json!({ "type": ["object", "null"], "properties": {
        "username": { "type": "string", "minLength": 1, "maxLength": 256 },
        "password": { "type": "string", "minLength": 1, "maxLength": 8192, "writeOnly": true,
                      "description": "A password, token or secret key; stored sealed and never shown again." }
    }, "required": ["username", "password"], "additionalProperties": false,
       "description": "The registry's own credential (null clears it on update)." })
}

fn registry_prop() -> Value {
    json!({ "type": "string", "minLength": 1, "maxLength": 64, "description": "A registry id (reg_…)." })
}

fn credential(input: &Value) -> Field<Credential> {
    match input.get("credential") {
        None => Field::Keep,
        Some(Value::Null) => Field::Clear,
        Some(c) => Field::Set(Credential {
            username: c["username"].as_str().unwrap_or_default().to_owned(),
            secret: c["password"].as_str().unwrap_or_default().to_owned(),
        }),
    }
}

/// An optional text field: absent keeps it, `null` or `""` clears it.
fn clearable(
    input: &Value,
    field: &str,
    check: fn(&str) -> Result<String, OneError>,
) -> Result<Field<String>, OneError> {
    match input.get(field) {
        None => Ok(Field::Keep),
        Some(Value::Null) => Ok(Field::Clear),
        Some(Value::String(s)) if s.trim().is_empty() => Ok(Field::Clear),
        Some(Value::String(s)) => check(s).map(Field::Set),
        Some(_) => Err(OneError::invalid(format!("{field} is a string or null"))),
    }
}

action!(
    List,
    "registry.list",
    "List the image registries this workspace pushes to and pulls from, the built-in one included, the default push registry first. Credentials are never shown, only whether one is set.",
    "registry:read",
    false,
    json!({ "type": "object", "properties": {}, "additionalProperties": false }),
    |deps, cx, _input| {
        let registries = store::list(&deps.pool, cx.workspace).await?;
        Ok(json!({ "registries": registries, "providers": deps.registries.kinds() }))
    }
);

action!(
    Get,
    "registry.get",
    "Show one image registry of this workspace (or the built-in one).",
    "registry:read",
    false,
    json!({ "type": "object", "properties": { "registry": registry_prop() },
            "required": ["registry"], "additionalProperties": false }),
    |deps, cx, input| store::get(&deps.pool, cx.workspace, required_str(&input, "registry")?).await
);

action!(
    Create,
    "registry.create",
    "Add an image registry to this workspace: its kind (`provider`, one this installation has), what it is (`flavour`), its host, an optional repository prefix (`namespace`), its credential (sealed, never shown again), an optional CA bundle, whether builds push to it by default, and whether retention may delete images One pushed there.",
    "registry:manage",
    false,
    json!({ "type": "object", "properties": {
        "name": { "type": "string", "minLength": 1, "maxLength": 64 },
        "provider": { "type": "string", "minLength": 1, "maxLength": 32, "description": "The provider kind (`oci`, …); `registry.list` names the installed ones." },
        "flavour": { "type": "string", "enum": flavours() },
        "endpoint": { "type": "string", "minLength": 1, "maxLength": 300, "description": "The registry's host, with an optional port (`ghcr.io`, `registry.example.com:5000`)." },
        "namespace": { "type": ["string", "null"], "maxLength": 200, "description": "A repository prefix One pushes under (`acme`)." },
        "credential": credential_prop(),
        "ca_bundle": { "type": ["string", "null"], "maxLength": 262_144, "description": "PEM certificates to trust for this registry." },
        "default_push": { "type": "boolean", "description": "Builds push here unless a resource says otherwise." },
        "allow_delete": { "type": "boolean", "description": "Retention may delete images One pushed here (off by default)." }
    }, "required": ["name", "provider", "flavour", "endpoint"], "additionalProperties": false }),
    |deps, cx, input| {
        let provider = required_str(&input, "provider")?.to_owned();
        if provider == "builtin" {
            return Err(OneError::invalid(
                "the built-in registry is the installation's: add an external registry",
            ));
        }
        let Some(kind) = deps.registries.get(&provider) else {
            return Err(OneError::invalid(format!(
                "no `{provider}` registry provider is part of this installation (installed: {})",
                deps.registries.kinds().join(", ")
            )));
        };
        let flavour = Flavour::parse(required_str(&input, "flavour")?)
            .filter(|f| *f != Flavour::Builtin)
            .ok_or_else(|| OneError::invalid("unknown flavour"))?;
        if !kind.flavours().contains(&flavour) {
            return Err(OneError::invalid(format!(
                "the `{provider}` provider does not serve `{}` registries (it serves: {})",
                flavour.as_str(),
                kind.flavours()
                    .iter()
                    .map(|f| f.as_str())
                    .collect::<Vec<_>>()
                    .join(", ")
            )));
        }
        let new = NewRegistry {
            name: store::check_name(required_str(&input, "name")?)?,
            provider,
            flavour,
            endpoint: store::check_endpoint(required_str(&input, "endpoint")?)?,
            namespace: clearable(&input, "namespace", store::check_namespace)?.into_value(),
            credential: credential(&input).into_value(),
            ca_bundle: clearable(&input, "ca_bundle", store::check_ca_bundle)?.into_value(),
            default_push: input["default_push"].as_bool().unwrap_or(false),
            allow_delete: input["allow_delete"].as_bool().unwrap_or(false),
        };
        store::create(&deps.pool, &deps.sealer, &cx.principal, cx.workspace, new).await
    }
);

action!(
    Update,
    "registry.update",
    "Change an image registry of this workspace: its name, host, repository prefix, credential (replace it, or null to remove it), CA bundle, whether it is the default push registry, and whether retention may delete there.",
    "registry:manage",
    false,
    json!({ "type": "object", "properties": {
        "registry": registry_prop(),
        "name": { "type": "string", "minLength": 1, "maxLength": 64 },
        "endpoint": { "type": "string", "minLength": 1, "maxLength": 300 },
        "namespace": { "type": ["string", "null"], "maxLength": 200 },
        "credential": credential_prop(),
        "ca_bundle": { "type": ["string", "null"], "maxLength": 262_144 },
        "default_push": { "type": "boolean" },
        "allow_delete": { "type": "boolean" }
    }, "required": ["registry"], "additionalProperties": false }),
    |deps, cx, input| {
        let patch = Patch {
            name: input
                .get("name")
                .and_then(Value::as_str)
                .map(store::check_name)
                .transpose()?,
            endpoint: input
                .get("endpoint")
                .and_then(Value::as_str)
                .map(store::check_endpoint)
                .transpose()?,
            namespace: clearable(&input, "namespace", store::check_namespace)?,
            credential: credential(&input),
            ca_bundle: clearable(&input, "ca_bundle", store::check_ca_bundle)?,
            default_push: input.get("default_push").and_then(Value::as_bool),
            allow_delete: input.get("allow_delete").and_then(Value::as_bool),
        };
        store::update(
            &deps.pool,
            &deps.sealer,
            &cx.principal,
            cx.workspace,
            required_str(&input, "registry")?,
            patch,
        )
        .await
    }
);

action!(
    Delete,
    "registry.delete",
    "Remove an image registry from this workspace. Images already in it stay there; builds stop pushing to it.",
    "registry:manage",
    true,
    json!({ "type": "object", "properties": { "registry": registry_prop() },
            "required": ["registry"], "additionalProperties": false }),
    |deps, cx, input| store::delete(
        &deps.pool,
        &cx.principal,
        cx.workspace,
        required_str(&input, "registry")?
    )
    .await
);

action!(
    Test,
    "registry.test",
    "Check that One can reach an image registry with its credential: it asks the registry for a short-lived grant and lists a probe repository (nothing is written).",
    "registry:manage",
    false,
    json!({ "type": "object", "properties": { "registry": registry_prop() },
            "required": ["registry"], "additionalProperties": false }),
    |deps, cx, input| test(deps, cx, required_str(&input, "registry")?).await
);

/// The probe a test lists: under the namespace when there is one.
fn probe(namespace: Option<&str>) -> String {
    match namespace {
        Some(ns) => format!("{ns}/ever-one-connection-test"),
        None => "ever-one-connection-test".into(),
    }
}

async fn test(deps: &Deps, cx: &ActionContext, id: &str) -> Result<Value, OneError> {
    let config = store::config(&deps.pool, &deps.sealer, cx.workspace, id).await?;
    let failed = |reason: &str, detail: String| {
        Ok(json!({ "registry": id, "ok": false, "reason": reason, "detail": detail }))
    };
    let registry = match deps.registries.open(&config) {
        Ok(r) => r,
        Err(e) => return failed("provider", e.to_string()),
    };
    let repository = probe(config.namespace.as_deref());
    let grant = match registry
        .pull_grant(&repository, Duration::from_secs(60))
        .await
    {
        Ok(g) => g,
        Err(RegistryError::Denied(why)) => return failed("credential_refused", why),
        Err(e @ RegistryError::Unavailable(_)) => return failed("unreachable", e.to_string()),
        Err(e) => return failed("failed", e.to_string()),
    };
    let capabilities = registry.capabilities();
    let listed = if capabilities.tag_listing {
        registry
            .tags(
                &grant,
                &repository,
                &TagQuery {
                    after: None,
                    limit: 1,
                },
            )
            .await
            .map(|_| ())
    } else {
        Ok(())
    };
    match listed {
        Ok(()) | Err(RegistryError::NotFound(_)) => {
            Ok(json!({ "registry": id, "ok": true, "capabilities": capabilities }))
        }
        Err(RegistryError::Denied(why)) => failed("credential_refused", why),
        Err(e @ RegistryError::Unavailable(_)) => failed("unreachable", e.to_string()),
        Err(e) => failed("failed", e.to_string()),
    }
}

action!(
    Keys,
    "registry.keys",
    "The public keys this workspace's images are signed with (ECDSA P-256, PEM), retired ones included: what image-signature tools and the nodes check a signature against. Empty until the workspace's first signed build.",
    "registry:read",
    false,
    json!({ "type": "object", "properties": {
        "workspace": { "type": "string", "minLength": 1, "maxLength": 64, "description": "The workspace's id (yours when left out)." }
    }, "additionalProperties": false }),
    |deps, cx, input| {
        if let Some(w) = input.get("workspace").and_then(Value::as_str)
            && w != cx.workspace.to_string()
        {
            return Err(OneError::not_found(format!("workspace {w}")));
        }
        crate::sign::published(deps, cx.workspace).await
    }
);

action!(
    Tags,
    "registry.tags",
    "List the tags of a repository in one of this workspace's registries, a page at a time in lexical order (pass `after` the page's `next` for the next one). Reads with a short-lived pull grant; writes nothing.",
    "registry:read",
    false,
    json!({ "type": "object", "properties": {
        "registry": registry_prop(),
        "repository": { "type": "string", "minLength": 1, "maxLength": 255,
                        "pattern": "^[a-z0-9]+([._/-][a-z0-9]+)*$",
                        "description": "The repository (`team/app`), under the registry's namespace." },
        "after": { "type": "string", "minLength": 1, "maxLength": 128, "description": "The last tag of the page before." },
        "limit": { "type": "integer", "minimum": 1, "maximum": 1000 }
    }, "required": ["registry", "repository"], "additionalProperties": false }),
    |deps, cx, input| tags(deps, cx, &input).await
);

async fn tags(deps: &Deps, cx: &ActionContext, input: &Value) -> Result<Value, OneError> {
    let id = required_str(input, "registry")?;
    let repository = required_str(input, "repository")?;
    let config = store::config(&deps.pool, &deps.sealer, cx.workspace, id).await?;
    let registry = deps.registries.open(&config).map_err(OneError::from)?;
    if !registry.capabilities().tag_listing {
        return Err(OneError::Invalid(format!(
            "the registry {id} does not list tags"
        )));
    }
    let grant = registry
        .pull_grant(repository, Duration::from_secs(60))
        .await
        .map_err(OneError::from)?;
    let limit = input["limit"]
        .as_u64()
        .and_then(|l| usize::try_from(l).ok())
        .unwrap_or(100);
    let page = registry
        .tags(
            &grant,
            repository,
            &TagQuery {
                after: input["after"].as_str().map(str::to_owned),
                limit,
            },
        )
        .await
        .map_err(OneError::from)?;
    Ok(json!({ "registry": id, "repository": repository, "tags": page.tags, "next": page.next }))
}

/// Every action of the plugin.
pub(crate) fn all(deps: &Deps) -> Vec<Arc<dyn Action>> {
    with(Some(deps))
}

/// The actions' descriptions without a running plugin (the `OpenAPI` document of an unstarted
/// build): running one answers "not started".
pub(crate) fn described() -> Vec<Arc<dyn Action>> {
    with(None)
}

fn with(deps: Option<&Deps>) -> Vec<Arc<dyn Action>> {
    let d = || deps.cloned();
    vec![
        Arc::new(List(d())),
        Arc::new(Get(d())),
        Arc::new(Create(d())),
        Arc::new(Tags(d())),
        Arc::new(Update(d())),
        Arc::new(Delete(d())),
        Arc::new(Test(d())),
        Arc::new(Keys(d())),
    ]
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::{clearable, credential, probe};
    use crate::store::{self, Field};

    #[test]
    fn optional_fields_keep_clear_or_set() {
        assert_eq!(
            clearable(&json!({}), "namespace", store::check_namespace).unwrap(),
            Field::Keep
        );
        assert_eq!(
            clearable(
                &json!({ "namespace": null }),
                "namespace",
                store::check_namespace
            )
            .unwrap(),
            Field::Clear
        );
        assert_eq!(
            clearable(
                &json!({ "namespace": "" }),
                "namespace",
                store::check_namespace
            )
            .unwrap(),
            Field::Clear
        );
        assert_eq!(
            clearable(
                &json!({ "namespace": "/acme/" }),
                "namespace",
                store::check_namespace
            )
            .unwrap(),
            Field::Set("acme".into())
        );
        assert!(
            clearable(
                &json!({ "namespace": "Acme" }),
                "namespace",
                store::check_namespace
            )
            .is_err()
        );
        assert_eq!(credential(&json!({})), Field::Keep);
        assert_eq!(credential(&json!({ "credential": null })), Field::Clear);
        assert_eq!(
            credential(&json!({ "credential": { "username": "u", "password": "p" } }))
                .into_value()
                .map(|c| c.username),
            Some("u".into())
        );
        assert_eq!(probe(Some("acme")), "acme/ever-one-connection-test");
    }
}
