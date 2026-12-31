//! Only the controller chooses a registered package repository, enrolled
//! gateway, target directory row, generated host and permanent App identity.
use super::{Reservation, denied};
use crate::{Deps, OneError, pipeline::PipelineState, store::pg};
use ever_one_app_gateway_api::AppRef;
use ever_one_app_release::{
    Authenticated, Source,
    private::{Candidate, Deployment, Destination, digest, placement_digest},
    registry::WorkspaceRelease,
};
use ever_one_app_target_api::{Bound, Installation};
use ever_one_core::{AccountId, WorkspaceId};
use ever_one_deploy_api::workload_target::{Subject, TargetRow};
use ever_one_edge_api::RouteOwner;
use ever_one_resources_api::slots::{
    NewRelease, PrivateAppBundle, ReleaseSource, ReleaseTarget, ResourceSnapshot,
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

/// Trusted deployment-plugin configuration, never an action input.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Profile {
    pub package_repository: String,
    pub installation: Installation,
}

/// Exact user selections and public digests. No credentials or host settings.
#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Input {
    pub workspace_id: WorkspaceId,
    pub resource: String,
    pub generation: i64,
    pub target: String,
    pub source: String,
    pub package: String,
    pub signature: String,
    pub publisher: String,
    pub attachment: String,
    pub document: String,
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Order {
    pub(super) input: Input,
    pub(super) account: AccountId,
    placement: String,
    installation: String,
    host: String,
    pub(super) image: String,
}

pub(super) struct Resolved {
    pub release: Authenticated,
    resource: ResourceSnapshot,
    target: TargetRow,
    subject: Subject,
    app: AppRef,
    gateway: Installation,
    host: String,
}

impl Input {
    fn profile<'a>(&self, profiles: &'a [Profile]) -> Result<&'a Profile, OneError> {
        let mut matches = profiles.iter().filter(|p| {
            let wish = &p.installation.wish;
            wish.workspace == self.workspace_id
                && wish.target == self.target
                && [&self.package, &self.signature].into_iter().all(|pin| {
                    pin.split_once('@')
                        .is_some_and(|(path, _)| path == p.package_repository)
                })
        });
        let profile = matches.next().ok_or_else(denied)?;
        if matches.next().is_some() {
            return Err(denied());
        }
        Ok(profile)
    }

    async fn resolve(&self, deps: &Deps, live: Option<&str>) -> Result<Resolved, OneError> {
        let workspace = self.workspace_id;
        let profile = self.profile(&deps.settings.private_app_gateways)?;
        deps.app_gateways.get()?;
        deps.app_stages.journal()?;
        let source = Source::parse(&self.source).map_err(|_| denied())?;
        let tag = source.tag().ok_or_else(denied)?;
        if self.source != format!("{}/releases/tag/{tag}", source.repository()) {
            return Err(denied());
        }
        let resource = deps
            .specs
            .get(&self.resource)
            .await?
            .filter(|r| {
                r.workspace == workspace
                    && !r.deleted
                    && !r.untrusted
                    && r.ref_key.is_empty()
                    && r.current_release_id
                        .as_deref()
                        .is_none_or(|id| Some(id) == live)
                    && r.kind == "app"
                    && r.environment == "development"
                    && r.generation == self.generation
                    && r.placement.as_ref().is_some_and(|p| {
                        p.target == self.target
                            && p.pool.is_none()
                            && (p.constraints.is_null()
                                || p.constraints
                                    .as_object()
                                    .is_some_and(serde_json::Map::is_empty))
                    })
            })
            .ok_or_else(denied)?;
        let target = deps
            .directory
            .resolve(&self.target)
            .await?
            .filter(|t| t.workspace == Some(workspace) && deps.app_hosts.supports(t.kind))
            .ok_or_else(denied)?;
        let subject = Subject::new(
            workspace,
            &resource.project_id,
            &resource.environment_id,
            &resource.id,
        );
        let app = AppRef {
            workspace,
            app: format!(
                "app_{}",
                resource.id.strip_prefix("res_").ok_or_else(denied)?
            ),
            environment: resource.environment.clone(),
        };
        let owner = RouteOwner {
            workspace,
            project: subject.project.clone(),
            environment: subject.environment.clone(),
            resource: subject.resource.clone(),
            instance: None,
            route: "web".into(),
        };
        let host = deps
            .names
            .generated_host(&owner)
            .await?
            .ok_or_else(denied)?;
        let owners = deps.names.owners_of(&host).await?;
        if !matches!(owners.as_slice(),[only] if only.workspace==workspace && only.resource==subject.resource && only.environment==subject.environment)
        {
            return Err(denied());
        }
        let release = WorkspaceRelease {
            workspace,
            source: &source,
            package: &self.package,
            signature: &self.signature,
            attachment: &self.attachment,
            document: &self.document,
            publisher: &self.publisher,
        }
        .restore(&deps.app_registries, &deps.app_signers)
        .await?;
        Ok(Resolved {
            release,
            resource,
            target,
            subject,
            app,
            gateway: profile.installation.clone(),
            host,
        })
    }

    pub(super) async fn receipt(
        &self,
        deps: &Deps,
        account: AccountId,
        hash: &str,
    ) -> Result<Option<Value>, OneError> {
        let row: Option<(String, String)> = sqlx::query_as(
            "SELECT d.id,d.program_id FROM p_deployments.deployments d
             JOIN p_deployments.private_app_orders o ON o.deployment_id=d.id
             WHERE d.resource_id=$1 AND d.workspace_id=$2 AND d.created_by=$3
               AND d.request_key=$4 AND d.program_id IS NOT NULL
               AND o.request->>'account'=$3 AND o.request->'input'=$5",
        )
        .bind(&self.resource)
        .bind(self.workspace_id.to_string())
        .bind(account.to_string())
        .bind(format!("private-app:{hash}"))
        .bind(json!(self))
        .fetch_optional(&deps.pool)
        .await
        .map_err(pg)?;
        Ok(row.map(|(id, program)| {
            json!({"status":"requested","plan":hash,"deployment":id,
            "program":program,"queued":false,"replayed":true})
        }))
    }

    pub(super) async fn prepare(self, deps: &Deps, account: AccountId) -> Result<Order, OneError> {
        let resolved = self.resolve(deps, None).await?;
        // Compiling the candidate checks the private profile without creating a
        // program, allocating a hostname, or contacting the workload target.
        resolved.candidate("preflight")?;
        resolved.order(self, account)
    }
}

impl Resolved {
    fn order(&self, input: Input, account: AccountId) -> Result<Order, OneError> {
        Ok(Order {
            input,
            account,
            host: self.host.clone(),
            placement: placement_digest(&self.target),
            installation: digest(&json!(self.gateway)),
            image: self.release.details().image.clone().ok_or_else(denied)?,
        })
    }

    fn candidate<'a>(&'a self, program: &'a str) -> Result<Candidate<'a>, OneError> {
        self.release
            .private_container(Destination {
                wish: &self.gateway.wish,
                target: &self.target,
                subject: &self.subject,
                app: &self.app,
                name: &self.resource.name,
                host: &self.host,
                program,
            })
            .map_err(|_| denied())
    }

    pub(super) async fn plan(
        &self,
        deps: &Deps,
        program: &str,
    ) -> Result<Deployment<Bound>, OneError> {
        self.candidate(program)?
            .plan(&deps.app_hosts, &self.gateway)
            .await
            .map_err(OneError::from)
    }
}

impl Order {
    pub(crate) fn hash(&self) -> String {
        digest(&json!(["one.private-order.v1", self]))
    }

    pub(super) async fn resolve(
        &self,
        deps: &Deps,
        row: Option<&Reservation>,
    ) -> Result<Resolved, OneError> {
        let resolved = self
            .input
            .resolve(deps, row.map(|r| r.release.as_str()))
            .await?;
        if resolved.order(self.input.clone(), self.account)?.hash() != self.hash() {
            return Err(denied());
        }
        Ok(resolved)
    }

    pub(crate) async fn record(
        &self,
        conn: &mut sqlx::PgConnection,
        deployment: &str,
    ) -> Result<(), OneError> {
        sqlx::query(
            "INSERT INTO p_deployments.private_app_orders(deployment_id,request) VALUES($1,$2)",
        )
        .bind(deployment)
        .bind(json!(self))
        .execute(conn)
        .await
        .map_err(pg)?;
        Ok(())
    }
}

pub(crate) async fn load(
    deps: &Deps,
    workspace: WorkspaceId,
    resource: &str,
    id: &str,
) -> Result<Order, OneError> {
    let value:Value=sqlx::query_scalar(
        "SELECT o.request FROM p_deployments.private_app_orders o
         JOIN p_deployments.deployments d ON d.id=o.deployment_id
         WHERE d.id=$1 AND d.workspace_id=$2 AND d.resource_id=$3 AND d.created_by=o.request->>'account'")
        .bind(id).bind(workspace.to_string()).bind(resource)
        .fetch_optional(&deps.pool).await.map_err(pg)?.ok_or_else(denied)?;
    let order: Order = serde_json::from_value(value).map_err(|_| denied())?;
    if order.input.workspace_id != workspace || order.input.resource != resource {
        return Err(denied());
    }
    Ok(order)
}

pub(crate) async fn cut(deps: &Deps, state: &PipelineState) -> Result<String, OneError> {
    let order = load(deps, state.workspace, &state.resource, &state.deployment).await?;
    if state.private_order.as_deref() != Some(&order.hash()) {
        return Err(denied());
    }
    let resolved = order.resolve(deps, None).await?;
    let workload = resolved.candidate(&state.deployment)?.workload().clone();
    let input = &order.input;
    let release = NewRelease {
        target: ReleaseTarget::Resource(state.resource.clone()),
        workload,
        config_hash: order.hash(),
        source: ReleaseSource {
            deployment_id: Some(state.deployment.clone()),
            package: Some(input.package.clone()),
            private_app: Some(PrivateAppBundle {
                signature: input.signature.clone(),
                attachment: input.attachment.clone(),
                publisher: input.publisher.clone(),
                document: input.document.clone(),
            }),
            ..ReleaseSource::default()
        },
        reason: Some("private-app".into()),
        created_by: Some(order.account),
    };
    Ok(deps.releases.create(release).await?.id)
}
