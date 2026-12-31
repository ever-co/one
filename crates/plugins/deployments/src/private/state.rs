//! Read the current owner through each plugin's contract. Never allocate a
//! host while checking a decision.

use super::{Approval, Current, Principal, Reservation, denied};
use crate::{Access, Deps, GatedAction, OneError, scope};
use async_trait::async_trait;
use ever_one_app_release::private::placement_digest;
use ever_one_deploy_api::workload_target::TargetHealth;
use ever_one_edge_api::{HostOwner, RouteOwner};
use ever_one_resources_api::slots::ResourceSnapshot;

fn placed(r: &ResourceSnapshot, row: &Reservation, app: &Approval) -> bool {
    let subject = &app.subject;
    !r.deleted
        && !r.untrusted
        && r.ref_key.is_empty()
        && subject.instance.is_none()
        && r.current_release_id
            .as_ref()
            .is_none_or(|id| id == &row.release)
        && r.generation == row.generation
        && r.workspace == subject.workspace
        && r.id == subject.resource
        && r.project_id == subject.project
        && r.environment_id == subject.environment
        && r.environment == "development"
        && r.environment == app.route.app.environment
        && r.name == app.name
        && r.kind == "app"
        && r.placement.as_ref().is_some_and(|p| {
            p.target == app.route.target
                && p.pool.is_none()
                && (p.constraints.is_null()
                    || p.constraints
                        .as_object()
                        .is_some_and(serde_json::Map::is_empty))
        })
}

#[async_trait]
impl Current for Deps {
    async fn check(
        &self,
        operator: &Principal,
        row: &Reservation,
        app: &Approval,
    ) -> Result<(), OneError> {
        let subject = &app.subject;
        let workspace = subject.workspace;
        let session = operator.session().ok_or_else(denied)?;
        if !self.tenancy.session_live(&session.to_string()).await? {
            return Err(denied());
        }
        let scope = scope::resource(self, workspace, &subject.resource).await?;
        let actor = Access::require_scoped(
            &self.pool,
            &self.tenancy,
            operator,
            "deployments:create",
            &scope,
        )
        .await?;
        if actor.workspace != workspace {
            return Err(denied());
        }
        self.gates.check(workspace, GatedAction::Deploy).await?;
        let owner = RouteOwner {
            workspace,
            project: subject.project.clone(),
            environment: subject.environment.clone(),
            resource: subject.resource.clone(),
            instance: None,
            route: "web".into(),
        };
        // Restrict the first profile to the already reserved generated name.
        // owners_of alone can also include a binding waiting for verification.
        let host = self.names.generated_host(&owner).await?;
        let owners = self.names.owners_of(&app.route.host).await?;
        let release = self
            .catalog
            .release(workspace, &row.release)
            .await?
            .ok_or_else(denied)?;
        let target = self
            .directory
            .resolve(&app.route.target)
            .await?
            .ok_or_else(denied)?;
        let resource = self
            .specs
            .get(&subject.resource)
            .await?
            .ok_or_else(denied)?;
        if !matches_live(
            row,
            app,
            &resource,
            &release,
            &target,
            host.as_deref(),
            &owners,
        ) {
            return Err(denied());
        }
        Ok(())
    }
}

pub(super) fn matches_live(
    row: &Reservation,
    app: &Approval,
    resource: &ResourceSnapshot,
    release: &ever_one_resources_api::slots::ReleaseInfo,
    target: &ever_one_deploy_api::workload_target::TargetRow,
    generated: Option<&str>,
    owners: &[HostOwner],
) -> bool {
    let subject = &app.subject;
    let [owner] = owners else {
        return false;
    };
    generated == Some(app.route.host.as_str())
        && owner.workspace == subject.workspace
        && owner.environment == subject.environment
        && owner.resource == subject.resource
        && placed(resource, row, app)
        && release.id == row.release
        && release.deployment_id.as_ref() == Some(&row.deployment)
        && release
            .package
            .as_deref()
            .and_then(|p| p.split_once('@'))
            .is_some_and(|(_, d)| d == app.package)
        && release.private_app.as_ref().is_some_and(|b| {
            b.attachment == app.envelope
                && b.publisher == app.publisher
                && b.document == app.document
        })
        && release.resource_id == subject.resource
        && release.workload_hash == app.workload
        && release.workload.hash() == app.workload
        && target.workspace == Some(subject.workspace)
        && target.kind == app.target_kind
        && target.health == TargetHealth::Healthy
        && placement_digest(target) == app.placement
}
