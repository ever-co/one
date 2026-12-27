//! `databases.create` (spec 035 / H14).
//!
//! A database made through this action:
//! - names its major and flavour in the spec it stores: a spec that leaves them out
//!   takes the catalogue's defaults now, so a driver release that moves a default never moves this
//!   database to another major (decision 33 makes that an explicit upgrade);
//! - is created as a `database` resource through `resources.create`, under the caller's own
//!   permissions, with its `request_key`, so a retried call answers the database it made;
//! - has its credentials made before the answer (the credentials consumer would make them seconds
//!   later), so a flow's next step (a variable, the first deploy) finds them;
//! - answers its outputs as references (`${{ <name>.url }}`) a flow or a variable takes.

use async_trait::async_trait;
use ever_one_core::OneError;
use ever_one_database_engine_api::{DbSpec, resolve};
use ever_one_plugin_api::{Action, ActionContext, ActionRegistry};
use ever_one_resources_api::kinds::EnvCtx;
use ever_one_resources_api::model::EnvironmentKind;
use ever_one_secrets_api::SecretsBackends;
use ever_one_tenancy::TenancyAuthorizer;
use serde_json::{Map, Value, json};
use time::Date;

use crate::credentials::{Place, ensure};

/// `spec` naming the major and flavour its catalogue resolves it to on `today`. A spec
/// that does not read, names an engine no installed driver serves, or asks for what its catalogue
/// lacks is left as it is: `resources.create` refuses it, by pointer, where every write is
/// checked.
#[must_use]
pub fn pinned(spec: &Value, today: Date) -> Value {
    let Ok(parsed) = serde_json::from_value::<DbSpec>(spec.clone()) else {
        return spec.clone();
    };
    let drivers = crate::drivers();
    let Some(catalog) = drivers
        .get(&parsed.engine)
        .and_then(|d| d.catalog(&parsed.engine).cloned())
    else {
        return spec.clone();
    };
    let Ok(resolved) = resolve(&parsed, &catalog, today) else {
        return spec.clone();
    };
    let mut out = spec.clone();
    if let Value::Object(map) = &mut out {
        map.insert("version".to_owned(), Value::String(resolved.major));
        map.insert("flavour".to_owned(), Value::String(resolved.flavour));
    }
    out
}

/// The outputs `spec` gives a database named `name`, as references.
fn references(
    spec: &Value,
    name: &str,
    project: &str,
    environment: &str,
    cx: &ActionContext,
) -> Map<String, Value> {
    let env = EnvCtx {
        workspace: cx.workspace,
        project_id: project,
        environment,
        environment_kind: EnvironmentKind::of_name(environment),
        resource: name,
        cluster_namespace: None,
    };
    crate::kind::outputs(spec, &env)
        .into_keys()
        .map(|output| {
            (
                output.clone(),
                Value::String(format!("${{{{ {name}.{output} }}}}")),
            )
        })
        .collect()
}

/// `databases.create`.
pub(crate) struct Create {
    pub(crate) actions: ActionRegistry,
    pub(crate) tenancy: TenancyAuthorizer,
    pub(crate) backends: SecretsBackends,
    /// Where the database answers on a cluster, for its stored URLs.
    pub(crate) namespaces: ever_one_resources_api::ClusterNamespaces,
}

#[async_trait]
impl Action for Create {
    fn name(&self) -> &'static str {
        "databases.create"
    }

    fn description(&self) -> &'static str {
        "Create a managed database in a project's environment: the spec is checked against its engine's catalogue and stored naming its major and flavour, its credentials are made at once, and the answer is the database resource with its outputs as references (`${{ <name>.url }}`) to set as variables. `request_key` makes a retried call answer the database it made."
    }

    fn input_schema(&self) -> Value {
        json!({ "type": "object", "properties": {
            "project": { "type": "string", "description": "The project's slug" },
            "environment": { "type": "string", "description": "An environment's name" },
            "name": { "type": "string", "minLength": 1, "maxLength": 41, "description": "[a-z][a-z0-9-]{0,40}, unique in the environment" },
            "spec": { "type": "object", "description": "The database kind's spec: `engine` (from databases.engines.list), `version`, `flavour`, sizes, logical databases, roles" },
            "placement": { "type": "object", "description": "Where it runs, as resources.create takes it" },
            "labels": { "type": "object", "description": "Labels, as resources.create takes them" },
            "prevent_destroy": { "type": "boolean" },
            "request_key": { "type": "string", "minLength": 1, "maxLength": 200, "description": "The same key answers the database a first call made" }
        }, "required": ["project", "environment", "name", "spec"], "additionalProperties": false })
    }

    fn permission(&self) -> &'static str {
        crate::WRITE
    }

    async fn run(&self, cx: &ActionContext, input: Value) -> Result<Value, OneError> {
        let mut forward = input.clone();
        let today = time::OffsetDateTime::now_utc().date();
        if let Value::Object(map) = &mut forward {
            map.insert("kind".to_owned(), json!(crate::kind::DATABASE.id));
            map.insert("spec".to_owned(), pinned(&input["spec"], today));
        }
        let mut created = ever_one_plugin_api::invoke(
            &self.actions,
            &self.tenancy,
            cx,
            "resources.create",
            forward,
        )
        .await?;
        let environment = input["environment"].as_str().unwrap_or_default().to_owned();
        let (Some(project), Some(name)) = (
            created["project_id"].as_str().map(str::to_owned),
            created["name"].as_str().map(str::to_owned),
        ) else {
            return Err(OneError::internal(
                "databases: resources.create answered no project or name",
            ));
        };
        let spec = created["spec"].clone();
        let parsed = serde_json::from_value::<DbSpec>(spec.clone()).ok();
        if let Some((parsed, backend)) = parsed.and_then(|parsed| {
            let backend = self.backends.get(crate::credentials::backend_of(&parsed))?;
            Some((parsed, backend))
        }) {
            // Where it answers on a cluster, which its URLs name. A target that cannot say
            // leaves the credentials to the consumer, which waits with them.
            let namespace = match created["id"].as_str() {
                Some(id) => self.namespaces.of(cx.workspace, id).await,
                None => Ok(None),
            };
            if let Ok(namespace) = namespace {
                let place = Place {
                    workspace: cx.workspace,
                    project: &project,
                    environment: &environment,
                    resource: &name,
                    cluster_namespace: namespace.as_deref(),
                    backend: crate::credentials::backend_of(&parsed),
                };
                ensure(backend.as_ref(), place, &parsed).await?;
            }
        }
        let outputs = references(&spec, &name, &project, &environment, cx);
        if let Value::Object(map) = &mut created {
            map.insert("outputs".to_owned(), Value::Object(outputs));
        }
        Ok(created)
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use ever_one_database_engine_api::DatabaseEngine;
    use serde_json::json;
    use time::macros::date;

    use super::pinned;

    /// Over the fake engine: a spec without a version or a flavour is stored with the
    /// catalogue's defaults written in; one that names them keeps them; one that does not read,
    /// names an engine no driver serves, or asks for what the catalogue lacks is left for
    /// `resources.create` to refuse.
    #[test]
    fn a_created_database_names_its_major_and_flavour() {
        let fake: Arc<dyn DatabaseEngine> =
            Arc::new(ever_one_database_engine_api::testing::FakeEngine::new().unwrap());
        crate::drivers().register(&fake);
        let today = date!(2026 - 06 - 01);
        let spec = pinned(&json!({ "engine": "fake", "storage_gib": 2 }), today);
        assert_eq!(
            spec,
            json!({ "engine": "fake", "storage_gib": 2, "version": "2", "flavour": "standard" })
        );
        let named = json!({ "engine": "fake", "version": "1", "flavour": "vector" });
        assert_eq!(
            pinned(&named, today),
            named,
            "an EOL major is for the end-of-life check to refuse"
        );
        for left in [
            json!({ "engine": "nope" }),
            json!({ "engine": "fake", "version": "9" }),
            json!({ "engine": "fake", "unknown": true }),
            json!("not an object"),
        ] {
            assert_eq!(pinned(&left, today), left);
        }
    }
}
