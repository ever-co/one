//! The names a route answers (spec 027 / H06 decisions 6, 12 and 15): the
//! [`RouteNames`] the node target asks when it sends a workload's routes, and route bindings.
//!
//! - **Generated hosts** are allocated on first ask and kept (`p_domains.generated_hosts`): one
//!   per workload (`<environment>/<resource>[@instance]`), shared by its routes, unique per
//!   installation ([`crate::generated`]).
//! - **Bindings** put a verified domain on one resource route (`p_domains.bindings`); a
//!   `(host, path)` answers one route in the whole installation (A-H06-4: the refusal says
//!   nothing about who holds it).
//! - **Verified only** (A-H06-3): a route answers its generated host and the verified domains
//!   bound to it, nothing else; a host its spec names otherwise is refused with the reason.
//! - **Wildcards** (decision 13): a verified `*.<apex>` binds as itself or lets each
//!   host one label below it bind. A bound wildcard is served only with a certificate One holds
//!   for it (a node's ACME cannot obtain one); until then it is refused with the reason.

use std::sync::Arc;

use async_trait::async_trait;
use ever_one_core::{OneError, WorkspaceId};
use ever_one_edge_api::{
    AcmeSettings, EdgeSettings, HostOwner, IssuedCertificate, KeptCertificate, RefusedHost,
    RouteHosts, RouteNames, RouteOwner, Serving,
};
use ever_one_project_registry_api::ProjectDirectory;
use ever_one_resources_api::slots::ResourceSpecs;
use serde::Serialize;
use sqlx::PgPool;

use crate::generated::{Owner, Zones};
use crate::ops::{Held, pg};

/// Where generated hosts live and which ACME issuer nodes use (the plugin's settings).
#[derive(Debug, Clone)]
pub(crate) struct EdgeConfig {
    pub(crate) zones: Zones,
    pub(crate) acme_directory: String,
    pub(crate) acme_email: Option<String>,
}

/// The `domains` plugin's [`RouteNames`].
pub(crate) struct Names {
    pub(crate) pool: PgPool,
    pub(crate) projects: ProjectDirectory,
    pub(crate) specs: Option<ResourceSpecs>,
    pub(crate) config: EdgeConfig,
    /// Seals the keys of kept certificates (decision 10a), and the gate's host tokens.
    pub(crate) sealer: Option<Arc<ever_one_crypto::Sealer>>,
    /// One's own address: where a gated route's visitors sign in.
    pub(crate) public_url: String,
}

/// The workload a generated host belongs to.
fn owner_key(owner: &RouteOwner) -> String {
    match &owner.instance {
        Some(i) => format!("{}/{}@{i}", owner.environment, owner.resource),
        None => format!("{}/{}", owner.environment, owner.resource),
    }
}

/// Whether an environment named `name` is production (decision 12's prod zone).
fn production(name: &str) -> bool {
    matches!(name.to_ascii_lowercase().as_str(), "production" | "prod")
}

impl Names {
    /// The workload's generated host: kept, or allocated now.
    async fn generated(&self, owner: &RouteOwner) -> Result<String, OneError> {
        let key = owner_key(owner);
        if let Some(host) = self.kept(&key).await? {
            return Ok(host);
        }
        let snapshot = match &self.specs {
            Some(specs) => specs.get(&owner.resource).await?,
            None => None,
        };
        let (resource, environment) = snapshot.map_or_else(
            || (owner.resource.clone(), owner.environment.clone()),
            |s| (s.name, s.environment),
        );
        let project = self
            .projects
            .by_id(&owner.project)
            .await
            .map_or_else(|_| owner.project.clone(), |p| p.slug);
        let named = match (&owner.instance, production(&environment)) {
            (Some(reference), _) => Owner::Preview {
                resource: &resource,
                reference,
                project: &project,
            },
            (None, true) => Owner::Production {
                resource: &resource,
                project: &project,
            },
            (None, false) => Owner::Environment {
                resource: &resource,
                environment: &environment,
                project: &project,
            },
        };
        let workspace = owner.workspace.to_string();
        for host in named.candidates(&self.config.zones, &workspace, &key) {
            let inserted: Option<String> = sqlx::query_scalar(
                "INSERT INTO p_domains.generated_hosts
                     (host, owner, workspace_id, environment_id, resource_id)
                 VALUES ($1, $2, $3, $4, $5) ON CONFLICT DO NOTHING RETURNING host",
            )
            .bind(&host)
            .bind(&key)
            .bind(&workspace)
            .bind(&owner.environment)
            .bind(&owner.resource)
            .fetch_optional(&self.pool)
            .await
            .map_err(pg)?;
            if inserted.is_some() {
                return Ok(host);
            }
            // Another ask for the same workload may have won the race.
            if let Some(host) = self.kept(&key).await? {
                return Ok(host);
            }
        }
        Err(OneError::Conflict(format!(
            "no generated host is free for `{key}`"
        )))
    }

    async fn kept(&self, key: &str) -> Result<Option<String>, OneError> {
        sqlx::query_scalar("SELECT host FROM p_domains.generated_hosts WHERE owner = $1")
            .bind(key)
            .fetch_optional(&self.pool)
            .await
            .map_err(pg)
    }

    /// The verified domains bound to the route.
    async fn bound(&self, owner: &RouteOwner) -> Result<Vec<String>, OneError> {
        sqlx::query_scalar(
            "SELECT b.host FROM p_domains.bindings b
               JOIN p_domains.domains d ON d.id = b.domain_id
              WHERE b.workspace_id = $1 AND b.resource_id = $2 AND b.environment_id = $3
                AND b.route = $4 AND d.status = 'verified'
              ORDER BY b.host",
        )
        .bind(owner.workspace.to_string())
        .bind(&owner.resource)
        .bind(&owner.environment)
        .bind(&owner.route)
        .fetch_all(&self.pool)
        .await
        .map_err(pg)
    }

    /// Why `host`, named by the route's spec, is not served.
    async fn why_not(&self, workspace: WorkspaceId, host: &str) -> Result<String, OneError> {
        let mut conn = self.pool.acquire().await.map_err(pg)?;
        Ok(match crate::ops::held(&mut conn, workspace, host).await? {
            Held::Missing => "add the domain and verify it, then bind it to this route".into(),
            Held::Verified(_) => "bind the domain to this route (`domains.bind`)".into(),
            Held::Unverified => "verify the domain, then bind it to this route".into(),
        })
    }
}

#[async_trait]
impl RouteNames for Names {
    async fn host_rules(
        &self,
        owner: &RouteOwner,
        hosts: &[String],
    ) -> Result<Vec<ever_one_edge_api::HostRule>, OneError> {
        // A generated host of a non-production environment, or of a preview, is not indexed.
        let environment = match &self.specs {
            Some(specs) => specs.get(&owner.resource).await?.map(|s| s.environment),
            None => None,
        };
        let quiet = owner.instance.is_some() || !environment.as_deref().is_some_and(production);
        let generated = if quiet {
            self.generated_host(owner).await?
        } else {
            None
        };
        let settings = crate::ops::host_settings(&self.pool, owner.workspace, hosts).await?;
        Ok(hosts
            .iter()
            .map(|h| {
                let set = settings.iter().find(|(x, _, _)| x == h);
                ever_one_edge_api::HostRule {
                    host: h.clone(),
                    noindex: generated.as_deref() == Some(h.as_str()),
                    hsts: set.is_some_and(|(_, on, _)| *on),
                    redirect_to: set.and_then(|(_, _, to)| to.clone()),
                }
            })
            .filter(|r| r.noindex || r.hsts || r.redirect_to.is_some())
            .collect())
    }

    async fn maintenance(
        &self,
        owner: &RouteOwner,
    ) -> Result<Option<ever_one_edge_api::Maintenance>, OneError> {
        crate::flags::maintenance(&self.pool, owner).await
    }

    async fn generated_host(&self, owner: &RouteOwner) -> Result<Option<String>, OneError> {
        self.kept(&owner_key(owner)).await
    }

    async fn hosts(&self, owner: &RouteOwner, declared: &[String]) -> Result<RouteHosts, OneError> {
        let generated = self.generated(owner).await?;
        let mut bound = self.bound(owner).await?;
        let mut refused = Vec::new();
        // A bound wildcard waits for a certificate One holds (decision 13), unless its TLS
        // ends at a trusted proxy in front.
        let wildcards: Vec<String> = bound
            .iter()
            .filter(|h| h.starts_with("*."))
            .cloned()
            .collect();
        let behind: Vec<String> = crate::ops::terminated(&self.pool, owner.workspace, &wildcards)
            .await?
            .into_iter()
            .map(|(h, _)| h)
            .collect();
        let mut waiting = Vec::new();
        for host in wildcards.iter().filter(|h| !behind.contains(h)) {
            if !crate::kept::holds(&self.pool, owner.workspace, host).await? {
                waiting.push(host.clone());
            }
        }
        bound.retain(|h| !waiting.contains(h));
        for host in &waiting {
            let reason = match crate::acme::progress(&self.pool, owner.workspace, host).await? {
                Some(None) => format!(
                    "One is obtaining a certificate for {host} by DNS-01 through its connected zone"
                ),
                Some(Some(why)) => format!(
                    "One's last attempt at a certificate for {host} by DNS-01 failed ({why}); it tries again within 10 minutes"
                ),
                None => format!(
                    "a wildcard is served with a certificate One holds for it: connect its zone's DNS provider (One then obtains one by DNS-01) or upload one for {host} (`domains.certificate-upload`)"
                ),
            };
            refused.push(RefusedHost {
                host: host.clone(),
                reason,
            });
        }
        for host in declared {
            let host = host.trim().to_ascii_lowercase();
            if host == generated || bound.contains(&host) || waiting.contains(&host) {
                continue;
            }
            refused.push(RefusedHost {
                reason: self.why_not(owner.workspace, &host).await?,
                host,
            });
        }
        Ok(RouteHosts {
            generated,
            bound,
            refused,
        })
    }

    fn settings(&self) -> EdgeSettings {
        EdgeSettings {
            acme: Some(AcmeSettings {
                email: self.config.acme_email.clone(),
                ..AcmeSettings::at(&self.config.acme_directory)
            }),
            ..EdgeSettings::default()
        }
    }

    async fn owners_of(&self, host: &str) -> Result<Vec<HostOwner>, OneError> {
        crate::kept::owners_of(&self.pool, host).await
    }

    async fn keep(
        &self,
        owner: &HostOwner,
        certificate: &IssuedCertificate,
    ) -> Result<bool, OneError> {
        crate::kept::keep(&self.pool, self.sealer.as_deref(), owner, certificate).await
    }

    async fn kept(
        &self,
        owner: &HostOwner,
        host: &str,
    ) -> Result<Option<KeptCertificate>, OneError> {
        crate::kept::kept(&self.pool, self.sealer.as_deref(), owner, host).await
    }

    async fn serving(&self, serving: &Serving) -> Result<(), OneError> {
        crate::served::record(&self.pool, serving).await
    }

    async fn provided(
        &self,
        workspace: WorkspaceId,
        hosts: &[String],
        platform: bool,
    ) -> Result<Vec<ever_one_edge_api::CertificateBundle>, OneError> {
        crate::kept::provided(
            &self.pool,
            self.sealer.as_deref(),
            workspace,
            hosts,
            platform,
        )
        .await
    }

    async fn terminated(
        &self,
        workspace: WorkspaceId,
        hosts: &[String],
    ) -> Result<Vec<(String, Vec<String>)>, OneError> {
        crate::ops::terminated(&self.pool, workspace, hosts).await
    }

    async fn delivering(
        &self,
        workspace: WorkspaceId,
        environment: &str,
        resource: &str,
        hosts: &[String],
    ) -> Result<(), OneError> {
        crate::refresh::delivering(&self.pool, workspace, environment, resource, hosts).await
    }

    async fn delivers(
        &self,
        workspace: WorkspaceId,
        environment: &str,
        resource: &str,
        host: &str,
    ) -> Result<bool, OneError> {
        sqlx::query_scalar(
            "SELECT EXISTS (SELECT 1 FROM p_domains.delivered
                             WHERE workspace_id = $1 AND environment_id = $2
                               AND resource_id = $3 AND host = $4)",
        )
        .bind(workspace.to_string())
        .bind(environment)
        .bind(resource)
        .bind(host)
        .fetch_one(&self.pool)
        .await
        .map_err(crate::ops::pg)
    }

    async fn for_files(
        &self,
        workspace: WorkspaceId,
        resource: &str,
        hosts: &[String],
        platform: bool,
    ) -> Result<Vec<ever_one_edge_api::CertificateBundle>, OneError> {
        crate::kept::for_files(
            &self.pool,
            self.sealer.as_deref(),
            workspace,
            resource,
            hosts,
            platform,
        )
        .await
    }

    async fn gate(
        &self,
        check: &ever_one_edge_api::GateCheck,
    ) -> Result<ever_one_edge_api::GateVerdict, OneError> {
        crate::gate::verdict(&self.pool, self.sealer.as_deref(), &self.public_url, check).await
    }

    async fn gate_grant(&self, grant: &ever_one_edge_api::GateGrant) -> Result<String, OneError> {
        crate::gate::grant(&self.pool, grant).await
    }

    async fn gate_session(
        &self,
        host: &str,
        code: &str,
    ) -> Result<Option<ever_one_edge_api::GateSession>, OneError> {
        crate::gate::session(&self.pool, self.sealer.as_deref(), host, code).await
    }

    async fn put_certificate(
        &self,
        certificate: &ever_one_edge_api::PluginCertificate,
    ) -> Result<String, OneError> {
        crate::uploads::put_by_plugin(&self.pool, self.sealer.as_deref(), certificate).await
    }

    async fn withdraw_certificate(
        &self,
        workspace: WorkspaceId,
        plugin: &str,
        host: &str,
    ) -> Result<bool, OneError> {
        crate::uploads::withdraw_by_plugin(&self.pool, workspace, plugin, host).await
    }
}

/// A route binding as the API shows it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, sqlx::FromRow)]
pub(crate) struct Binding {
    /// `bnd_…`.
    pub(crate) id: String,
    /// The domain bound.
    pub(crate) host: String,
    /// The path prefix it answers.
    pub(crate) path: String,
    /// The environment (`env_…`).
    pub(crate) environment_id: String,
    /// The resource (`res_…`).
    pub(crate) resource_id: String,
    /// The route's name.
    pub(crate) route: String,
}

/// What a bind names.
pub(crate) struct BindRequest<'a> {
    pub(crate) host: &'a str,
    pub(crate) path: &'a str,
    pub(crate) environment: &'a str,
    pub(crate) resource: &'a str,
    pub(crate) route: &'a str,
}

/// Binds the workspace's verified domain `host` to a resource route (decision 15): the domain
/// itself, or a host one label below a verified wildcard (decision 13). A domain not verified is
/// refused (A-H06-3); a `(host, path)` already answering a route anywhere is a conflict that names
/// nobody (A-H06-4), coded `host-bound`. A bind sent again, after the same checks as the first,
/// answers the binding it made and writes nothing (spec 083: a deploy flow's step run again).
///
/// # Errors
/// `NotFound` (no such domain or resource in the workspace), `Invalid` (not verified, a bad
/// path), `Conflict` (`host-bound: …`).
pub(crate) async fn bind(
    pool: &PgPool,
    specs: Option<&ResourceSpecs>,
    workspace: WorkspaceId,
    created_by: &str,
    request: &BindRequest<'_>,
) -> Result<Binding, OneError> {
    let host = request.host.trim().to_ascii_lowercase();
    if !request.path.starts_with('/') || request.path.contains("..") {
        return Err(OneError::invalid("the path is a prefix such as / or /api"));
    }
    let mut conn = pool.acquire().await.map_err(pg)?;
    let held = crate::ops::held(&mut conn, workspace, &host).await?;
    drop(conn);
    let domain_id = match held {
        Held::Verified(id) => id,
        Held::Unverified => {
            return Err(OneError::invalid(
                "only a verified domain is bound: verify it first",
            ));
        }
        Held::Missing => return Err(OneError::not_found(format!("domain {host}"))),
    };
    if let Some(specs) = specs {
        let found = specs
            .get(request.resource)
            .await?
            .filter(|r| r.workspace == workspace && !r.deleted);
        if found.is_none() {
            return Err(OneError::not_found(format!(
                "resource {}",
                request.resource
            )));
        }
    }
    let id = format!("bnd_{}", ulid::Ulid::new().to_string().to_lowercase());
    let mut tx = pool.begin().await.map_err(pg)?;
    let inserted = sqlx::query_as::<_, Binding>(
        "INSERT INTO p_domains.bindings
             (id, domain_id, workspace_id, host, path, environment_id, resource_id, route, created_by)
         VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9)
         ON CONFLICT (host, path) DO NOTHING
         RETURNING id, host, path, environment_id, resource_id, route",
    )
    .bind(&id)
    .bind(&domain_id)
    .bind(workspace.to_string())
    .bind(&host)
    .bind(request.path)
    .bind(request.environment)
    .bind(request.resource)
    .bind(request.route)
    .bind(created_by)
    .fetch_optional(&mut *tx)
    .await
    .map_err(pg)?;
    let Some(bound) = inserted else {
        // The same binding, of this workspace's same resource route, is a bind sent again (its
        // caller lost the first answer): answered as it was, nothing written twice. Anything else
        // is a conflict that names nobody. Its `host-bound:` code tells a caller that sending it
        // again will not help: a conflict without a code reads as a row locked for a moment,
        // which a caller such as the deploy flow retries.
        let same = sqlx::query_as::<_, Binding>(
            "SELECT id, host, path, environment_id, resource_id, route FROM p_domains.bindings
             WHERE host = $1 AND path = $2 AND workspace_id = $3 AND environment_id = $4
               AND resource_id = $5 AND route = $6",
        )
        .bind(&host)
        .bind(request.path)
        .bind(workspace.to_string())
        .bind(request.environment)
        .bind(request.resource)
        .bind(request.route)
        .fetch_optional(&mut *tx)
        .await
        .map_err(pg)?;
        return same.ok_or_else(|| {
            OneError::Conflict(format!(
                "host-bound: {host}{} already answers a route; unbind it there first",
                request.path
            ))
        });
    };
    // The resource's nodes answer the domain now, without a rollout.
    crate::refresh::queue(&mut tx, workspace, request.environment, request.resource).await?;
    tx.commit().await.map_err(pg)?;
    Ok(bound)
}

/// Removes a binding of the workspace.
///
/// # Errors
/// `NotFound`.
pub(crate) async fn unbind(
    pool: &PgPool,
    workspace: WorkspaceId,
    id: &str,
) -> Result<(), OneError> {
    let mut tx = pool.begin().await.map_err(pg)?;
    let removed: Option<(String, String)> = sqlx::query_as(
        "DELETE FROM p_domains.bindings WHERE workspace_id = $1 AND id = $2
         RETURNING environment_id, resource_id",
    )
    .bind(workspace.to_string())
    .bind(id)
    .fetch_optional(&mut *tx)
    .await
    .map_err(pg)?;
    let (environment, resource) =
        removed.ok_or_else(|| OneError::not_found(format!("binding {id}")))?;
    // The resource's nodes stop answering the domain.
    crate::refresh::queue(&mut tx, workspace, &environment, &resource).await?;
    tx.commit().await.map_err(pg)?;
    Ok(())
}

/// The workspace's bindings, of one resource when given.
///
/// # Errors
/// The store's.
pub(crate) async fn bindings(
    pool: &PgPool,
    workspace: WorkspaceId,
    resource: Option<&str>,
) -> Result<Vec<Binding>, OneError> {
    sqlx::query_as::<_, Binding>(
        "SELECT id, host, path, environment_id, resource_id, route FROM p_domains.bindings
          WHERE workspace_id = $1 AND ($2::text IS NULL OR resource_id = $2)
          ORDER BY host, path",
    )
    .bind(workspace.to_string())
    .bind(resource)
    .fetch_all(pool)
    .await
    .map_err(pg)
}

/// The names provider for the slot.
pub(crate) fn provider(deps: &crate::Deps) -> Arc<dyn RouteNames> {
    Arc::new(names(deps))
}

fn names(deps: &crate::Deps) -> Names {
    Names {
        pool: deps.pool.clone(),
        projects: deps.projects.clone(),
        specs: deps.specs.clone(),
        config: deps.edge.clone(),
        sealer: deps.sealer.clone(),
        public_url: deps.public_url.clone(),
    }
}

/// One route of a resource and the hosts it answers (spec §5: `domains.routes`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub(crate) struct RouteState {
    /// The route's name.
    pub(crate) route: String,
    /// Its path prefix.
    pub(crate) path: String,
    /// Its hosts: the generated one, the verified domains bound to it, and those its spec names
    /// that are not served.
    #[serde(flatten)]
    pub(crate) hosts: RouteHosts,
    /// Its maintenance flag, while set.
    pub(crate) maintenance: Option<crate::flags::Flag>,
}

/// The routes of `resource` (in `workspace`) with the hosts each answers; the generated host is
/// allocated on first ask.
///
/// # Errors
/// `NotFound` for a resource the workspace does not have; the store's.
pub(crate) async fn routes(
    deps: &crate::Deps,
    workspace: WorkspaceId,
    resource: &str,
) -> Result<Vec<RouteState>, OneError> {
    let snapshot = match &deps.specs {
        Some(specs) => specs.get(resource).await?,
        None => None,
    }
    .filter(|r| r.workspace == workspace && !r.deleted)
    .ok_or_else(|| OneError::not_found(format!("resource {resource}")))?;
    let names = names(deps);
    let mut out = Vec::new();
    for route in snapshot
        .spec
        .get("routes")
        .and_then(serde_json::Value::as_array)
        .into_iter()
        .flatten()
    {
        let Some(name) = route.get("name").and_then(serde_json::Value::as_str) else {
            continue;
        };
        let declared: Vec<String> = route
            .get("hosts")
            .and_then(serde_json::Value::as_array)
            .into_iter()
            .flatten()
            .filter_map(serde_json::Value::as_str)
            .map(str::to_owned)
            .collect();
        let owner = RouteOwner {
            workspace,
            project: snapshot.project_id.clone(),
            environment: snapshot.environment_id.clone(),
            resource: snapshot.id.clone(),
            instance: None,
            route: name.to_owned(),
        };
        out.push(RouteState {
            route: name.to_owned(),
            path: route
                .get("path")
                .and_then(serde_json::Value::as_str)
                .unwrap_or("/")
                .to_owned(),
            hosts: names.hosts(&owner, &declared).await?,
            maintenance: crate::flags::flag(&deps.pool, workspace, &snapshot.id, name).await?,
        });
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::{owner_key, production};

    #[test]
    fn owners_and_production() {
        let owner = ever_one_edge_api::RouteOwner {
            workspace: ever_one_core::WorkspaceId::new(),
            project: "prj_1".into(),
            environment: "env_1".into(),
            resource: "res_1".into(),
            instance: Some("pr-7".into()),
            route: "web".into(),
        };
        assert_eq!(owner_key(&owner), "env_1/res_1@pr-7");
        assert!(production("Production"));
        assert!(production("prod"));
        assert!(!production("staging"));
    }
}
