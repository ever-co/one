//! The licence rule at placement (spec 035 / H14 decision 9) and a workspace's acknowledgements.
//!
//! A `database` placed on a target is held to its engine's and flavour's licence through
//! [`allowed_on`]: where it runs (a platform target is Ever-managed capacity, the workspace's own
//! target is not), where its image comes from (the catalogue's upstream image, one Ever builds,
//! or the workspace's `image_override`), and whether the workspace acknowledged a
//! service-restricted licence (`p_databases.licence_acks`, written by
//! `databases.licences.acknowledge`). A refusal is a placement problem that names its code and
//! the alternative the catalogue offers.

use async_trait::async_trait;
use ever_one_core::{OneError, WorkspaceId};
use ever_one_database_engine_api::{Catalog, DbSpec};
use ever_one_deploy_api::workload_target::TargetDirectory;
use ever_one_licences_api::{Class, Provenance, Refusal, Scope, allowed_on, classify};
use ever_one_plugin_api::{Action, ActionContext};
use ever_one_resources_api::schema::Problem;
use ever_one_resources_api::slots::{PlacementCheck, PlacementCheckRequest};
use serde_json::{Value, json};
use sqlx::PgPool;

/// Where a database's image comes from (decision 7).
#[must_use]
pub fn provenance(spec: &DbSpec, catalog: &Catalog, flavour: &str) -> Provenance {
    if spec.image_override.is_some() {
        Provenance::Custom
    } else if catalog.flavour(flavour).is_some_and(|f| f.ever_built) {
        Provenance::CatalogBuilt
    } else {
        Provenance::UpstreamUnmodified
    }
}

/// The service-restricted licences behind `flavour`: the engine's own and the flavour's, each
/// acknowledged on its own (decision 9: an acknowledgement names one SPDX id).
#[must_use]
pub fn restricted_licences(catalog: &Catalog, flavour: &str) -> Vec<String> {
    let own = catalog.flavour(flavour).and_then(|f| f.licence.clone());
    let mut out: Vec<String> = Vec::new();
    for licence in std::iter::once(catalog.licence.clone()).chain(own) {
        if classify(&licence) == Class::ServiceRestricted && !out.contains(&licence) {
            out.push(licence);
        }
    }
    if out.is_empty() && catalog.class_of(flavour) == Class::ServiceRestricted {
        out.push(catalog.licence_of(flavour));
    }
    out
}

/// The SPDX ids a workspace may acknowledge: every service-restricted licence an installed
/// engine's catalogue names, in the catalogue's own spelling. `classify` fails closed (an id it
/// does not know is service-restricted), so it cannot tell an acknowledgeable id from a typo.
#[must_use]
pub fn acknowledgeable(catalogs: &[Catalog]) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for catalog in catalogs {
        for flavour in &catalog.flavours {
            for licence in restricted_licences(catalog, &flavour.id) {
                if !out.contains(&licence) {
                    out.push(licence);
                }
            }
        }
    }
    out
}

/// The placement problem for `refusal`: its code, why, and what to do instead. `missing`: the
/// licences the workspace has yet to acknowledge.
#[must_use]
pub fn problem(
    refusal: &Refusal,
    spec: &DbSpec,
    catalog: &Catalog,
    flavour: &str,
    missing: &[String],
) -> Problem {
    let pointer = match refusal {
        Refusal::CustomImageOnManagedCapacity => "/image_override",
        Refusal::ModifiedNetworkCopyleft { .. } if spec.image_override.is_some() => {
            "/image_override"
        }
        _ if catalog
            .flavour(flavour)
            .is_some_and(|f| f.licence.is_some()) =>
        {
            "/flavour"
        }
        _ => "/engine",
    };
    let instead = match refusal {
        Refusal::RestrictedOnManagedCapacity { .. } => {
            match catalog.flavour(flavour).and_then(|f| f.alternative.as_deref()) {
                Some(other) => format!("; flavour `{other}` runs on Ever-managed capacity"),
                None => catalog.alternative.as_deref().map_or_else(
                    || "; place it on the workspace's own target".to_owned(),
                    |other| {
                        format!(
                            "; engine `{other}` runs on Ever-managed capacity, or place it on the workspace's own target"
                        )
                    },
                ),
            }
        }
        Refusal::NeedsAcknowledgement { .. } => format!(
            "; a workspace admin acknowledges `{}` first (`databases.licences.acknowledge`, POST /v1/databases/licences)",
            missing.join("`, `")
        ),
        Refusal::ModifiedNetworkCopyleft { .. } => {
            "; run the catalogue's upstream image (no `image_override`)".to_owned()
        }
        Refusal::CustomImageOnManagedCapacity => {
            "; place it on the workspace's own target, or drop `image_override`".to_owned()
        }
    };
    Problem::new(pointer, format!("{}: {refusal}{instead}", refusal.code()))
}

/// Which of `licences` `workspace` has not acknowledged.
async fn unacknowledged(
    pool: &PgPool,
    workspace: WorkspaceId,
    licences: &[String],
) -> Result<Vec<String>, OneError> {
    let acked: Vec<String> = sqlx::query_scalar(
        "SELECT spdx FROM p_databases.licence_acks WHERE workspace_id = $1 AND spdx = ANY($2)",
    )
    .bind(workspace.to_string())
    .bind(licences)
    .fetch_all(pool)
    .await
    .map_err(OneError::internal)?;
    Ok(licences
        .iter()
        .filter(|l| !acked.contains(l))
        .cloned()
        .collect())
}

fn started(pool: Option<&PgPool>) -> Result<&PgPool, OneError> {
    pool.ok_or_else(|| OneError::NotConfigured("the databases plugin is not started".into()))
}

/// The [`PlacementCheck`] the plugin installs.
pub(crate) struct LicenceCheck {
    pub(crate) pool: PgPool,
    pub(crate) targets: TargetDirectory,
}

#[async_trait]
impl PlacementCheck for LicenceCheck {
    async fn check(&self, request: PlacementCheckRequest<'_>) -> Result<Vec<Problem>, OneError> {
        if request.kind != crate::kind::DATABASE.id {
            return Ok(Vec::new());
        }
        // A spec that does not read, an engine no driver serves, a target that does not exist:
        // the kind's schema, its compile and the placement validator have said so already.
        let Ok(spec) = serde_json::from_value::<DbSpec>(request.spec.clone()) else {
            return Ok(Vec::new());
        };
        let Some(catalog) = crate::drivers()
            .get(&spec.engine)
            .and_then(|d| d.catalog(&spec.engine).cloned())
        else {
            return Ok(Vec::new());
        };
        let Some(target) = self.targets.resolve(&request.placement.target).await? else {
            return Ok(Vec::new());
        };
        let scope = if target.workspace.is_some() {
            Scope::Workspace
        } else {
            Scope::Platform
        };
        let flavour = spec
            .flavour
            .clone()
            .unwrap_or_else(|| catalog.default_flavour.clone());
        let spdx = catalog.licence_of(&flavour);
        let restricted = restricted_licences(&catalog, &flavour);
        let missing = if scope == Scope::Workspace && !restricted.is_empty() {
            unacknowledged(&self.pool, request.workspace, &restricted).await?
        } else {
            restricted
        };
        let provenance = provenance(&spec, &catalog, &flavour);
        match allowed_on(scope, provenance, &spdx, missing.is_empty()) {
            Ok(_) => Ok(Vec::new()),
            Err(refusal) => Ok(vec![problem(&refusal, &spec, &catalog, &flavour, &missing)]),
        }
    }
}

/// `databases.licences.acknowledge`: the workspace accepts a service-restricted licence, so its
/// own targets may run software under it (decision 9). Idempotent: a second acknowledgement
/// keeps the first one's who and when.
/// Without a pool (the `OpenAPI` description of a plugin not started) it answers "not started".
pub(crate) struct Acknowledge(pub(crate) Option<PgPool>);

#[async_trait]
impl Action for Acknowledge {
    fn name(&self) -> &'static str {
        "databases.licences.acknowledge"
    }

    fn description(&self) -> &'static str {
        "Acknowledge a service-restricted licence (SSPL, BUSL, Elastic and the like, as the engine catalogue names it) for this workspace, so databases under it may run on the workspace's own targets. Ever-managed capacity never runs them."
    }

    fn input_schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "spdx": { "type": "string", "minLength": 1, "maxLength": 200,
                          "description": "A service-restricted SPDX id as the engine catalogue names it (`SSPL-1.0`; case does not matter)." }
            },
            "required": ["spdx"],
            "additionalProperties": false
        })
    }

    fn permission(&self) -> &'static str {
        crate::ACKNOWLEDGE
    }

    fn destructive(&self) -> bool {
        false
    }

    async fn run(&self, cx: &ActionContext, input: Value) -> Result<Value, OneError> {
        let pool = started(self.0.as_ref())?;
        let asked = input["spdx"].as_str().unwrap_or_default().trim();
        let Some(spdx) = acknowledgeable(&crate::drivers().catalogs())
            .into_iter()
            .find(|known| known.eq_ignore_ascii_case(asked))
        else {
            return Err(OneError::invalid(format!(
                "invalid-input: `{asked}` is not a service-restricted licence of an engine this platform runs: only those take an acknowledgement (`GET /v1/databases/engines` shows each flavour's licence)"
            )));
        };
        let class = classify(&spdx);
        let by = cx
            .principal
            .account()
            .map(|a| a.to_string())
            .ok_or_else(|| OneError::forbidden("a person acknowledges a licence"))?;
        sqlx::query(
            "INSERT INTO p_databases.licence_acks (workspace_id, spdx, accepted_by)
             VALUES ($1, $2, $3) ON CONFLICT (workspace_id, spdx) DO NOTHING",
        )
        .bind(cx.workspace.to_string())
        .bind(&spdx)
        .bind(&by)
        .execute(pool)
        .await
        .map_err(OneError::internal)?;
        let (accepted_by, accepted_at): (String, time::OffsetDateTime) = sqlx::query_as(
            "SELECT accepted_by, accepted_at FROM p_databases.licence_acks
              WHERE workspace_id = $1 AND spdx = $2",
        )
        .bind(cx.workspace.to_string())
        .bind(&spdx)
        .fetch_one(pool)
        .await
        .map_err(OneError::internal)?;
        Ok(json!({
            "spdx": spdx,
            "class": class.as_str(),
            "accepted_by": accepted_by,
            "accepted_at": accepted_at
                .format(&time::format_description::well_known::Rfc3339)
                .map_err(OneError::internal)?,
        }))
    }
}

/// `databases.licences.list`: the workspace's acknowledged licences.
/// Without a pool it answers "not started", as [`Acknowledge`] does.
pub(crate) struct Acknowledged(pub(crate) Option<PgPool>);

#[async_trait]
impl Action for Acknowledged {
    fn name(&self) -> &'static str {
        "databases.licences.list"
    }

    fn description(&self) -> &'static str {
        "List the service-restricted licences this workspace acknowledged, with who acknowledged each and when."
    }

    fn input_schema(&self) -> Value {
        json!({ "type": "object", "properties": {}, "additionalProperties": false })
    }

    fn permission(&self) -> &'static str {
        crate::READ
    }

    fn destructive(&self) -> bool {
        false
    }

    async fn run(&self, cx: &ActionContext, _input: Value) -> Result<Value, OneError> {
        let pool = started(self.0.as_ref())?;
        let rows: Vec<(String, String, time::OffsetDateTime)> = sqlx::query_as(
            "SELECT spdx, accepted_by, accepted_at FROM p_databases.licence_acks
              WHERE workspace_id = $1 ORDER BY spdx",
        )
        .bind(cx.workspace.to_string())
        .fetch_all(pool)
        .await
        .map_err(OneError::internal)?;
        let mut out = Vec::with_capacity(rows.len());
        for (spdx, accepted_by, accepted_at) in rows {
            out.push(json!({
                "spdx": spdx,
                "class": classify(&spdx).as_str(),
                "accepted_by": accepted_by,
                "accepted_at": accepted_at
                    .format(&time::format_description::well_known::Rfc3339)
                    .map_err(OneError::internal)?,
            }));
        }
        Ok(json!({ "licences": out }))
    }
}

#[cfg(test)]
mod tests {
    use ever_one_database_engine_api::DbSpec;
    use ever_one_database_engine_api::catalog::Catalog;
    use ever_one_licences_api::{Provenance, Scope, allowed_on};
    use serde_json::json;

    use super::{acknowledgeable, problem, provenance, restricted_licences};

    fn catalog() -> Catalog {
        Catalog::from_toml(include_str!(
            "../../../contracts/database-engine/fake-catalog.toml"
        ))
        .unwrap()
    }

    fn spec(value: serde_json::Value) -> DbSpec {
        serde_json::from_value(value).unwrap()
    }

    /// Decision 9 through the fake catalogue: a service-restricted flavour is refused on a
    /// platform target naming the permissive flavour, refused on the workspace's own target until
    /// acknowledged; a custom image never runs on Ever-managed capacity; a network-copyleft
    /// flavour runs only from the upstream image. Control: the standard flavour runs anywhere.
    #[test]
    fn a_database_is_placed_by_its_licence() {
        let catalog = catalog();
        let decide = |value: serde_json::Value, scope: Scope, acknowledged: bool| {
            let spec = spec(value);
            let flavour = spec.flavour.clone().unwrap_or_else(|| "standard".into());
            let missing = if acknowledged {
                Vec::new()
            } else {
                restricted_licences(&catalog, &flavour)
            };
            allowed_on(
                scope,
                provenance(&spec, &catalog, &flavour),
                &catalog.licence_of(&flavour),
                acknowledged,
            )
            .map_err(|r| problem(&r, &spec, &catalog, &flavour, &missing))
        };
        let restricted = json!({ "engine": "fake", "flavour": "sspl" });
        let refused = decide(restricted.clone(), Scope::Platform, true).unwrap_err();
        assert_eq!(refused.pointer, "/flavour");
        assert!(
            refused
                .message
                .starts_with("licence_restricted_on_managed_capacity: "),
            "{refused:?}"
        );
        assert!(
            refused.message.contains("flavour `standard`"),
            "{refused:?}"
        );
        let unacked = decide(restricted.clone(), Scope::Workspace, false).unwrap_err();
        assert!(
            unacked
                .message
                .starts_with("licence_needs_acknowledgement: "),
            "{unacked:?}"
        );
        assert!(
            unacked.message.contains("acknowledges `SSPL-1.0` first"),
            "one SPDX id, not the expression: {unacked:?}"
        );
        assert_eq!(restricted_licences(&catalog, "sspl"), ["SSPL-1.0"]);
        assert_eq!(
            restricted_licences(&catalog, "standard"),
            Vec::<String>::new()
        );
        assert_eq!(
            acknowledgeable(std::slice::from_ref(&catalog)),
            ["SSPL-1.0"],
            "the one restricted id the catalogue names"
        );
        assert!(decide(restricted, Scope::Workspace, true).is_ok());

        let custom = json!({ "engine": "fake",
                             "image_override": "registry.example/me/db@sha256:".to_owned() + &"4".repeat(64) });
        let refused = decide(custom.clone(), Scope::Platform, false).unwrap_err();
        assert_eq!(refused.pointer, "/image_override");
        assert!(
            refused
                .message
                .starts_with("custom_image_on_managed_capacity: "),
            "{refused:?}"
        );
        assert!(decide(custom, Scope::Workspace, false).is_ok());

        let agpl = json!({ "engine": "fake", "flavour": "agpl" });
        assert!(decide(agpl.clone(), Scope::Platform, false).is_ok());
        let mut modified = agpl;
        modified["image_override"] =
            json!(format!("registry.example/me/db@sha256:{}", "5".repeat(64)));
        let refused = decide(modified, Scope::Workspace, true).unwrap_err();
        assert!(
            refused
                .message
                .starts_with("licence_modified_network_copyleft: "),
            "{refused:?}"
        );

        assert!(decide(json!({ "engine": "fake" }), Scope::Platform, false).is_ok());
        assert_eq!(
            provenance(&spec(json!({ "engine": "fake" })), &catalog, "standard"),
            Provenance::UpstreamUnmodified
        );
    }
}
