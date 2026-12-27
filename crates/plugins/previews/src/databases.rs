//! A preview's databases (spec 033 / H12 decisions 15–17).
//!
//! Each `database` resource of the template environment becomes a member of the preview with its
//! mode: the project's `previews.databases` names it, else the spec's default (a
//! database on the preview environment's instance of the same engine, else an instance).
//!
//! - **`shared`** reaches the template's own database. The resource model's lookup by name
//!   (decision 5: the same-ref sibling, then the preview environment's base resource) asks the
//!   [`Share`] provider last, so an instance's `${{ db.url }}` and `refs` find it. It is
//!   refused, failing the preview by name, for an untrusted head (decision 11, A-H12-5) and for
//!   a template in production or a protected environment; the resource model checks the second
//!   again on every lookup. The comment shows it as a warning. Nothing of it is removed with the
//!   preview: the member has no instance.
//! - **`database`** and **`instance`** wait for H14's engines: the member is recorded and
//!   nothing is made, so references to it fail by name and the comment says so.
//! - **`copy`** and **`fork`** are not offered until H15 and H29 (the settings refuse them).

use std::sync::Arc;

use async_trait::async_trait;
use ever_one_core::{OneError, WorkspaceId};
use ever_one_programs::StepError;
use ever_one_resources_api::model::EnvironmentKind;
use ever_one_resources_api::slots::{
    CatalogScope, EnvironmentInfo, PreviewShare, PreviewShares, ResourceInfo,
};

use crate::settings::{DatabaseMode, Settings};
use crate::{Deps, store};

/// The resource kind a preview treats as a database.
pub const KIND: &str = "database";

/// Why a template database cannot be shared with this preview, when it cannot.
#[must_use]
pub fn refusal(name: &str, untrusted: bool, template: &EnvironmentInfo) -> Option<String> {
    if untrusted {
        return Some(format!(
            "untrusted-shared-database: `{name}` is shared with trusted previews only; an \
             untrusted head never reaches the template's data (decision 11)"
        ));
    }
    if template.protected || template.kind == EnvironmentKind::Production {
        return Some(format!(
            "shared-production-database: `{name}` is in `{}`, a production or protected \
             environment; only a non-production template's database is shared (decision 15)",
            template.name
        ));
    }
    None
}

/// The template databases and each one's mode; `Err` names the first one this preview may not
/// have.
///
/// # Errors
/// Storage failures.
pub(crate) async fn modes(
    deps: &Deps,
    workspace: WorkspaceId,
    settings: &Settings,
    template: &EnvironmentInfo,
    databases: &[ResourceInfo],
    untrusted: bool,
) -> Result<Result<Vec<(String, DatabaseMode)>, String>, StepError> {
    if databases.is_empty() {
        return Ok(Ok(Vec::new()));
    }
    let base_engines: Vec<String> = match deps
        .catalog
        .environment_named(workspace, &template.project_id, "preview")
        .await?
    {
        Some(preview) => deps
            .catalog
            .resources(workspace, CatalogScope::Environment(preview.id))
            .await?
            .into_iter()
            .filter(|r| r.kind == KIND && r.ref_key.is_empty())
            .filter_map(|r| r.spec["engine"].as_str().map(str::to_owned))
            .collect(),
        None => Vec::new(),
    };
    let mut out = Vec::new();
    for db in databases {
        let mode = settings
            .databases
            .get(&db.name)
            .copied()
            .unwrap_or_else(|| {
                let engine = db.spec["engine"].as_str().unwrap_or_default();
                DatabaseMode::default_for(base_engines.iter().any(|e| e == engine))
            });
        if mode == DatabaseMode::Shared
            && let Some(why) = refusal(&db.name, untrusted, template)
        {
            return Ok(Err(why));
        }
        out.push((db.id.clone(), mode));
    }
    Ok(Ok(out))
}

/// The [`PreviewShare`] provider: a live, trusted preview's `shared` members.
pub(crate) struct Share(pub(crate) Deps);

#[async_trait]
impl PreviewShare for Share {
    async fn shared(
        &self,
        workspace: WorkspaceId,
        project_id: &str,
        ref_key: &str,
    ) -> Result<Vec<String>, OneError> {
        let mut conn = self.0.pool.acquire().await.map_err(store::pg)?;
        store::shared(&mut conn, workspace, project_id, ref_key).await
    }
}

/// Fills the resource model's [`PreviewShares`] slot.
///
/// # Errors
/// The slot's refusal, through a copy not bound to this plugin.
pub(crate) fn install(slot: &PreviewShares, deps: &Deps) -> Result<(), ever_one_core::OneError> {
    slot.install(Arc::new(Share(deps.clone())))
}

#[cfg(test)]
mod tests {
    use ever_one_core::WorkspaceId;
    use ever_one_resources_api::deploy::EnvironmentDeploy;
    use ever_one_resources_api::model::EnvironmentKind;
    use ever_one_resources_api::slots::EnvironmentInfo;

    use super::refusal;

    fn env(name: &str, kind: EnvironmentKind, protected: bool) -> EnvironmentInfo {
        EnvironmentInfo {
            id: "env_1".into(),
            workspace: WorkspaceId::new(),
            project_id: "prj_1".into(),
            name: name.into(),
            kind,
            protected,
            deploy: EnvironmentDeploy::default(),
        }
    }

    /// A-H12-5 and decision 15: only a trusted head, and only a non-production template.
    #[test]
    fn only_a_trusted_preview_of_a_non_production_template_shares() {
        let staging = env("staging", EnvironmentKind::Custom, false);
        assert_eq!(refusal("db", false, &staging), None);
        assert_eq!(
            refusal(
                "db",
                false,
                &env("development", EnvironmentKind::Development, false)
            ),
            None
        );
        let untrusted = refusal("db", true, &staging).unwrap();
        assert!(
            untrusted.starts_with("untrusted-shared-database: `db`"),
            "{untrusted}"
        );
        for template in [
            env("production", EnvironmentKind::Production, true),
            env("prod", EnvironmentKind::Production, false),
            env("qa", EnvironmentKind::Custom, true),
        ] {
            let why = refusal("db", false, &template).unwrap();
            assert!(why.starts_with("shared-production-database: `db`"), "{why}");
            assert!(why.contains(&format!("`{}`", template.name)), "{why}");
        }
    }
}
