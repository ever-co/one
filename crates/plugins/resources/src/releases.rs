//! Releases (spec 022 / H01 decisions 15–17): immutable rows of a resource's resolved workload,
//! its configuration hash and where it came from. The `Releases` slot of the contract is this
//! plugin's: spec H10's pipeline and the `deployments` plugin (Zero renders, decision 16) create
//! them through it; nobody updates one (a trigger refuses), and only retention and purge delete.

use async_trait::async_trait;
use ever_one_core::{OneError, Principal, WorkspaceId};
use ever_one_db::PgConnection;
use ever_one_project_registry_api::ProjectRef;
use ever_one_resources_api::ids;
use ever_one_resources_api::labels::Labels;
use ever_one_resources_api::model::{EnvironmentKind, Status};
use ever_one_resources_api::slots::{
    CreatedRelease, KeepScope, NewRelease, PrivateActivation, ReleaseStore, ReleaseTarget,
    SpecRelease, StatusReport,
};
use ever_one_resources_api::{ResourcePlace, out_of_reach};
use serde::Serialize;
use serde_json::{Value, json};
use sqlx::Row;
use sqlx::postgres::PgRow;
use time::OffsetDateTime;

use crate::Deps;
use crate::ops::{self, Actor};
use crate::store::{self, NewEnvironment, NewResource, pg};

/// Releases kept per resource, besides the current one (Q-H01-4).
pub(crate) const KEEP: i64 = 50;

/// The name of the `zero-site` resource a Zero project's environment gets on its first release.
pub(crate) const ZERO_SITE_NAME: &str = "site";

/// Accept only immutable OCI references. No embedded user, tag or URL.
fn validate_package_pin(reference: &str) -> Result<(), OneError> {
    use ever_one_resources_api::kinds::{NoReferences, Resolver};
    let invalid = || OneError::invalid("expected an App package registry/repository@sha256 digest");
    let image = NoReferences.image(reference).ok_or_else(invalid)?;
    let (host, port) = image
        .registry
        .split_once(':')
        .map_or((image.registry.as_str(), None), |(h, p)| (h, Some(p)));
    if reference.len() > 512
        || host.split('.').any(|label| {
            label.is_empty()
                || label.len() > 63
                || label.starts_with('-')
                || label.ends_with('-')
                || !label
                    .bytes()
                    .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
        })
        || port.is_some_and(|p| {
            !p.bytes().all(|b| b.is_ascii_digit()) || p.parse::<u16>().unwrap_or_default() == 0
        })
        || image.repository.split('/').any(|part| {
            !part
                .as_bytes()
                .first()
                .is_some_and(u8::is_ascii_alphanumeric)
                || !part
                    .as_bytes()
                    .last()
                    .is_some_and(u8::is_ascii_alphanumeric)
                || !part
                    .bytes()
                    .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b"._-".contains(&b))
        })
    {
        return Err(invalid());
    }
    Ok(())
}

fn validate_private(r: &NewRelease) -> Result<(), OneError> {
    use ever_one_deploy_api::workload::valid_digest as digest;
    let Some(app) = r.source.private_app.as_ref() else {
        return Ok(());
    };
    let invalid = || {
        OneError::invalid(
            "private App releases require matching package and signature references and original deployment",
        )
    };
    let package = r.source.package.as_deref().ok_or_else(invalid)?;
    validate_package_pin(&app.signature)?;
    if !matches!(r.target, ReleaseTarget::Resource(_))
        || app.signature == package
        || app.signature.split_once('@').map(|v| v.0) != package.split_once('@').map(|v| v.0)
        || r.source.deployment_id.as_ref().is_none_or(String::is_empty)
        || !digest(&app.publisher)
        || !digest(&app.document)
        || !digest(&app.attachment)
    {
        return Err(invalid());
    }
    Ok(())
}

/// A release as the API shows it.
#[derive(Debug, Clone, Serialize)]
pub(crate) struct Release {
    /// `rel_<ULID>`.
    pub(crate) id: String,
    /// The resource.
    pub(crate) resource_id: String,
    /// The environment.
    pub(crate) environment_id: String,
    /// The resolved workload (references, never secret values).
    pub(crate) workload: Value,
    /// `sha256:` of the workload's canonical JSON.
    pub(crate) workload_hash: String,
    /// The hash of the non-secret configuration it was compiled with.
    pub(crate) config_hash: String,
    /// Commit, ref, build, image digests, the deployment that recorded it.
    pub(crate) source: Value,
    /// Why it was made.
    pub(crate) reason: Option<String>,
    /// Who.
    pub(crate) created_by: Option<String>,
    /// When.
    #[serde(with = "time::serde::rfc3339")]
    pub(crate) created_at: OffsetDateTime,
    /// Whether the resource runs it now.
    pub(crate) current: bool,
}

const COLUMNS: &str = "l.id, l.resource_id, l.environment_id, l.workload, l.workload_hash, \
     l.config_hash, l.source, l.reason, l.created_by, l.created_at, \
     (r.current_release_id = l.id) IS TRUE AS current";

fn release(r: &PgRow) -> Result<Release, OneError> {
    Ok(Release {
        id: r.try_get("id").map_err(pg)?,
        resource_id: r.try_get("resource_id").map_err(pg)?,
        environment_id: r.try_get("environment_id").map_err(pg)?,
        workload: r.try_get("workload").map_err(pg)?,
        workload_hash: r.try_get("workload_hash").map_err(pg)?,
        config_hash: r.try_get("config_hash").map_err(pg)?,
        source: r.try_get("source").map_err(pg)?,
        reason: r.try_get("reason").map_err(pg)?,
        created_by: r.try_get("created_by").map_err(pg)?,
        created_at: r.try_get("created_at").map_err(pg)?,
        current: r.try_get("current").map_err(pg)?,
    })
}

/// A resource's latest releases plus retained rollback candidates, newest first.
pub(crate) async fn list(
    conn: &mut PgConnection,
    workspace: WorkspaceId,
    resource_id: &str,
    limit: i64,
) -> Result<Vec<Release>, OneError> {
    let rows = sqlx::query(sqlx::AssertSqlSafe(format!(
        "WITH latest AS (
             SELECT id FROM p_resources.releases
              WHERE workspace_id = $1 AND resource_id = $2
              ORDER BY created_at DESC, id DESC LIMIT $3)
         SELECT {COLUMNS} FROM p_resources.releases l
           JOIN p_resources.resources r ON r.id = l.resource_id
           LEFT JOIN p_resources.live_apps h ON h.resource_id = l.resource_id
          WHERE l.workspace_id = $1 AND l.resource_id = $2
            AND (l.id IN (SELECT id FROM latest) OR l.id = r.current_release_id OR l.id = ANY(h.recent))
          ORDER BY l.created_at DESC, l.id DESC"
    )))
    .bind(workspace.to_string())
    .bind(resource_id)
    .bind(limit)
    .fetch_all(&mut *conn)
    .await
    .map_err(pg)?;
    rows.iter().map(release).collect()
}

/// One release of the workspace.
pub(crate) async fn get(
    conn: &mut PgConnection,
    workspace: WorkspaceId,
    id: &str,
) -> Result<Option<Release>, OneError> {
    sqlx::query(sqlx::AssertSqlSafe(format!(
        "SELECT {COLUMNS} FROM p_resources.releases l
           JOIN p_resources.resources r ON r.id = l.resource_id
          WHERE l.workspace_id = $1 AND l.id = $2"
    )))
    .bind(workspace.to_string())
    .bind(id)
    .fetch_optional(&mut *conn)
    .await
    .map_err(pg)?
    .as_ref()
    .map(release)
    .transpose()
}

/// Lets this transaction delete release rows (retention, purge); the trigger refuses otherwise.
pub(crate) async fn allow_delete(conn: &mut PgConnection) -> Result<(), OneError> {
    sqlx::query("SELECT set_config('p_resources.release_delete', 'allow', true)")
        .execute(&mut *conn)
        .await
        .map_err(pg)?;
    Ok(())
}

/// Deletes releases past retention: all but the newest [`KEEP`] of each resource, never a
/// resource's current one or its last ten distinct live App releases. Returns the count removed.
pub(crate) async fn prune(conn: &mut PgConnection, keep: i64) -> Result<u64, OneError> {
    // Exclude switches during the prune snapshot. Ordinary switches only
    // take compatible row-exclusive locks and can proceed concurrently.
    sqlx::query("LOCK TABLE p_resources.live_apps IN SHARE ROW EXCLUSIVE MODE")
        .execute(&mut *conn)
        .await
        .map_err(pg)?;
    allow_delete(conn).await?;
    let done = sqlx::query(
        "DELETE FROM p_resources.releases l
          USING (SELECT id, row_number() OVER (PARTITION BY resource_id
                                               ORDER BY created_at DESC, id DESC) AS n
                   FROM p_resources.releases) ranked
          WHERE l.id = ranked.id AND ranked.n > $1
            AND NOT EXISTS (SELECT 1 FROM p_resources.resources s
                             WHERE s.current_release_id = l.id)
            AND NOT EXISTS (SELECT 1 FROM p_resources.live_apps h
                             WHERE h.resource_id = l.resource_id AND l.id = ANY(h.recent))",
    )
    .bind(keep)
    .execute(&mut *conn)
    .await
    .map_err(pg)?;
    Ok(done.rows_affected())
}

/// The image and package references of current, recent and rollback releases.
pub(crate) async fn keep_digests(
    conn: &mut PgConnection,
    scope: &KeepScope,
    keep: i64,
) -> Result<Vec<String>, OneError> {
    let (workspace, resource) = match scope {
        KeepScope::All => (None, None),
        KeepScope::Workspace(w) => (Some(w.to_string()), None),
        KeepScope::Resource(r) => (None, Some(r.clone())),
    };
    sqlx::query_scalar(
        "WITH ranked AS (
             SELECT l.id, l.workload, l.source, l.resource_id,
                    row_number() OVER (PARTITION BY l.resource_id
                                       ORDER BY l.created_at DESC, l.id DESC) AS n
               FROM p_resources.releases l
              WHERE ($1::text IS NULL OR l.workspace_id = $1)
                AND ($2::text IS NULL OR l.resource_id = $2)),
         kept AS (
             SELECT l.workload, l.source FROM ranked l
              WHERE l.n <= $3
                 OR EXISTS (SELECT 1 FROM p_resources.resources s
                             WHERE s.current_release_id = l.id)
                 OR EXISTS (SELECT 1 FROM p_resources.live_apps h
                             WHERE h.resource_id = l.resource_id AND l.id = ANY(h.recent)))
         SELECT (p->'image'->>'registry') || '/' || (p->'image'->>'repository')
                || '@' || (p->'image'->>'digest')
           FROM kept
           CROSS JOIN LATERAL jsonb_array_elements(kept.workload->'processes') p
         UNION
         SELECT source->>'package' FROM kept WHERE source->>'package' IS NOT NULL
         UNION
         SELECT source->'private_app'->>'signature' FROM kept
          WHERE source->'private_app'->>'signature' IS NOT NULL
         ORDER BY 1",
    )
    .bind(workspace)
    .bind(resource)
    .bind(keep)
    .fetch_all(&mut *conn)
    .await
    .map_err(pg)
}

/// The live `zero-site` resource of an environment, if it has one.
async fn find_site(
    conn: &mut PgConnection,
    workspace: WorkspaceId,
    project_id: &str,
    environment_id: &str,
) -> Result<Option<String>, OneError> {
    let found = store::resources(
        conn,
        workspace,
        &store::ResourceFilter {
            project_id: Some(project_id),
            environment_id: Some(environment_id),
            kind: Some("zero-site"),
            labels: None,
            deleted: false,
            limit: 1,
            refs: store::Refs::Base,
        },
    )
    .await?;
    Ok(found.into_iter().next().map(|r| r.id))
}

/// The environment a Zero deployment names, in the caller's transaction: a custom one the mirror
/// has not seen yet is mirrored now, with its event and audit entry (the deploy named it;
/// Git-first creation is the environment actions' job).
async fn site_environment(
    tx: &mut PgConnection,
    project: &ProjectRef,
    environment: &str,
) -> Result<store::Environment, OneError> {
    let workspace = project.workspace;
    if let Some(env) = store::environment_by_name(tx, workspace, &project.id, environment).await? {
        return Ok(env);
    }
    if EnvironmentKind::of_name(environment) != EnvironmentKind::Custom {
        return Err(OneError::internal("a built-in environment is missing"));
    }
    let created = store::insert_environment(
        tx,
        &NewEnvironment {
            project,
            name: environment,
            protected: false,
            default_placement: None,
            labels: &Labels::new(),
            source: "ever.yml",
            created_by: None,
        },
    )
    .await?;
    if let Some(env) = &created {
        ops::publish(
            tx,
            workspace,
            "environment.created",
            ops::environment_event(env),
        )
        .await?;
        ops::audit(
            tx,
            &Principal::System,
            workspace,
            "environment.created",
            &env.id,
            json!({ "project": project.slug, "name": env.name, "source": "ever.yml",
                    "by": "deployments" }),
        )
        .await?;
    }
    // Made meanwhile by another deployment or the mirror: that row.
    store::environment_by_name(tx, workspace, &project.id, environment)
        .await?
        .ok_or_else(|| OneError::internal("the environment vanished"))
}

/// The `zero-site` resource of a Zero project's environment, made on its first release (with
/// the environment row when a custom one is not mirrored yet), in one transaction with its
/// events and audit entries, as every other new row of the model. Its id.
async fn zero_site(
    deps: &Deps,
    workspace: WorkspaceId,
    project_id: &str,
    environment: &str,
) -> Result<String, OneError> {
    let project: ProjectRef = deps.projects.by_id(project_id).await?;
    if project.workspace != workspace {
        return Err(OneError::not_found("project"));
    }
    {
        let mut conn = deps.pool.acquire().await.map_err(pg)?;
        store::ensure_builtins(&mut conn, std::slice::from_ref(&project)).await?;
    }
    let mut tx = deps.pool.begin().await.map_err(pg)?;
    let env = site_environment(&mut tx, &project, environment).await?;
    if let Some(id) = find_site(&mut tx, workspace, project_id, &env.id).await? {
        tx.commit().await.map_err(pg)?;
        return Ok(id);
    }
    // Deleted since it was looked up? Asked under the holds every new resource takes (spec 022 /
    // H01, Q-H01-9).
    if let Some(gone) = ops::still_open(deps, &mut tx, workspace, project_id, &env.id).await? {
        return Err(ops::refuse_gone(gone, &env.name));
    }
    let mut labels = Labels::new();
    labels.insert("ever.managed-by".into(), "deployments".into());
    let spec = json!({});
    let inserted = store::insert_resource(
        &mut tx,
        &NewResource {
            workspace,
            project_id,
            environment_id: &env.id,
            kind: "zero-site",
            name: ZERO_SITE_NAME,
            spec: &spec,
            placement: None,
            labels: &labels,
            prevent_destroy: false,
            created_by: None,
            instance: None,
        },
    )
    .await?;
    let id = if let Some(id) = inserted {
        let row = store::resource_by_id(&mut tx, workspace, &id, false)
            .await?
            .ok_or_else(|| OneError::internal("the site vanished"))?;
        ops::publish(
            &mut tx,
            workspace,
            "resource.created",
            ops::resource_event(&row),
        )
        .await?;
        ops::audit(
            &mut tx,
            &Principal::System,
            workspace,
            "resource.created",
            &row.id,
            json!({ "project": project.slug, "environment": env.name, "kind": row.kind,
                    "name": row.name, "managed_by": "deployments" }),
        )
        .await?;
        id
    } else {
        // Made meanwhile by another deployment, or the name is taken by another kind.
        find_site(&mut tx, workspace, project_id, &env.id)
            .await?
            .ok_or_else(|| {
                OneError::Conflict(format!(
                    "name-taken: `{environment}` has a resource `{ZERO_SITE_NAME}` of another kind"
                ))
            })?
    };
    tx.commit().await.map_err(pg)?;
    Ok(id)
}

/// The plugin's [`ReleaseStore`].
pub(crate) struct Store(pub(crate) Deps);

/// What a spec's `refs` resolve to while it compiles (H01 decision 14): every output of the
/// environment's resources, read before the (synchronous) compile.
struct SpecRefs {
    outputs: std::collections::BTreeMap<(String, String), ever_one_deploy_api::workload::SecretRef>,
    /// The address outputs this resource may not take, with why (spec 035 / H14).
    refused: std::collections::BTreeMap<(String, String), String>,
    /// The environment's live `volume` resources, for the named volumes a spec mounts (spec 034
    /// / H13).
    volumes: crate::volume_refs::Volumes,
}

impl ever_one_resources_api::kinds::Resolver for SpecRefs {
    fn image(&self, reference: &str) -> Option<ever_one_deploy_api::workload::ImageRef> {
        // Tags are resolved by the build (spec H11); a release from a spec takes digests.
        ever_one_resources_api::kinds::NoReferences.image(reference)
    }

    fn output(
        &self,
        resource: &str,
        output: &str,
    ) -> Option<ever_one_deploy_api::workload::SecretRef> {
        self.outputs
            .get(&(resource.to_owned(), output.to_owned()))
            .cloned()
    }

    fn refusal(&self, resource: &str, output: &str) -> Option<String> {
        self.refused
            .get(&(resource.to_owned(), output.to_owned()))
            .cloned()
    }
}

/// The target `r` is placed on, if it is.
fn target_of(r: &store::Resource) -> Option<&str> {
    r.placement
        .as_ref()
        .and_then(|p| p.get("target"))
        .and_then(Value::as_str)
}

/// Where `r` runs, given the namespace it answers in there (spec 035 / H14); `None` unplaced.
fn place_at(r: &store::Resource, cluster_namespace: Option<String>) -> Option<ResourcePlace> {
    target_of(r).map(|target| ResourcePlace {
        target: target.to_owned(),
        cluster_namespace,
    })
}

/// The live resources of `resource`'s environment. A per-ref instance (spec 033 / H12 decision
/// 5) reads its same-ref siblings over the base resources of the same name: they come last, so
/// their outputs win.
async fn neighbours(
    conn: &mut PgConnection,
    workspace: WorkspaceId,
    resource: &store::Resource,
) -> Result<Vec<store::Resource>, OneError> {
    let mut neighbours = store::resources(
        conn,
        workspace,
        &store::ResourceFilter {
            environment_id: Some(&resource.environment_id),
            limit: 5_000,
            ..store::ResourceFilter::default()
        },
    )
    .await?;
    if resource.is_instance() {
        neighbours.extend(
            store::resources(
                conn,
                workspace,
                &store::ResourceFilter {
                    environment_id: Some(&resource.environment_id),
                    limit: 5_000,
                    refs: store::Refs::Of(&resource.ref_key),
                    ..store::ResourceFilter::default()
                },
            )
            .await?,
        );
    }
    Ok(neighbours)
}

impl Store {
    /// Where neighbour `n` answers on its cluster (spec 035 / H14), asked once per target and
    /// instance (the same for every resource of one environment there, so `seen` keeps it).
    /// `Some(None)` off a cluster or unplaced; `None` when its target cannot say now, which
    /// leaves its outputs out, so only a spec naming one fails.
    async fn namespace_of(
        &self,
        workspace: WorkspaceId,
        n: &store::Resource,
        seen: &mut std::collections::BTreeMap<(String, String), Option<String>>,
    ) -> Option<Option<String>> {
        let Some(target) = target_of(n) else {
            return Some(None);
        };
        let key = (target.to_owned(), n.ref_key.clone());
        if let Some(found) = seen.get(&key) {
            return Some(found.clone());
        }
        let subject = crate::subject_of(
            workspace,
            &n.project_id,
            &n.environment_id,
            &n.id,
            &n.ref_key,
        );
        match crate::namespace_on(&self.0, target, &subject).await {
            Ok(found) => {
                seen.insert(key, found.clone());
                Some(found)
            }
            Err(e) => {
                tracing::warn!(resource = %n.id, error = %e,
                    "resources: where a neighbour answers on its cluster is unknown now; its outputs are left out");
                None
            }
        }
    }

    /// The outputs of every live resource of an environment, as references a spec's `refs` may
    /// name (plain outputs pinned as text, secret ones by address).
    async fn spec_refs(
        &self,
        workspace: WorkspaceId,
        resource: &store::Resource,
        environment_kind: ever_one_resources_api::model::EnvironmentKind,
    ) -> Result<SpecRefs, OneError> {
        use ever_one_deploy_api::workload::{SecretPiece, SecretRef};
        use ever_one_resources_api::kinds::{EnvCtx, OutputValue};
        let mut conn = self.0.pool.acquire().await.map_err(pg)?;
        let neighbours = neighbours(&mut conn, workspace, resource).await?;
        let mut outputs = std::collections::BTreeMap::new();
        // A per-ref instance (spec 033 / H12) mounts its own ref's volumes, never the base
        // environment's data.
        let instance_volumes = if resource.ref_key.is_empty() {
            Vec::new()
        } else {
            store::resources(
                &mut conn,
                workspace,
                &store::ResourceFilter {
                    environment_id: Some(&resource.environment_id),
                    kind: Some(crate::volume_refs::VOLUME_KIND),
                    limit: 5_000,
                    refs: store::Refs::Of(&resource.ref_key),
                    ..store::ResourceFilter::default()
                },
            )
            .await?
        };
        let volumes = if resource.ref_key.is_empty() {
            &neighbours
        } else {
            &instance_volumes
        }
        .iter()
        .filter(|n| n.kind == crate::volume_refs::VOLUME_KIND)
        .map(|n| {
            (
                n.name.clone(),
                (n.id.clone(), n.spec.clone(), n.placement.clone()),
            )
        })
        .collect();
        // Spec 035 / H14: where each neighbour answers on a cluster, asked once per target and
        // instance, and where this resource runs, which a neighbour's address outputs must reach.
        let mut namespaces = std::collections::BTreeMap::new();
        let mut refused = std::collections::BTreeMap::new();
        let consumer = self
            .namespace_of(workspace, resource, &mut namespaces)
            .await
            .and_then(|cluster_namespace| place_at(resource, cluster_namespace));
        for n in &neighbours {
            let Some(namespace) = self.namespace_of(workspace, n, &mut namespaces).await else {
                continue;
            };
            let producer = place_at(n, namespace.clone());
            let cx = EnvCtx {
                workspace,
                project_id: &n.project_id,
                environment: &n.environment,
                environment_kind,
                resource: &n.name,
                cluster_namespace: namespace.as_deref(),
            };
            for (name, value) in self.0.kinds.output_values(&n.kind, &n.spec, &cx) {
                if let Some(why) = producer
                    .as_ref()
                    .filter(|_| self.0.kinds.is_address_output(&n.kind, &name))
                    .and_then(|at| out_of_reach(&n.name, &name, at, consumer.as_ref()))
                {
                    refused.insert((n.name.clone(), name), why);
                    continue;
                }
                let piece = match value {
                    OutputValue::Plain(text) => SecretPiece::Text(text),
                    OutputValue::Secret(address) => SecretPiece::Secret(address),
                };
                outputs.insert(
                    (n.name.clone(), name.clone()),
                    SecretRef {
                        name: format!("{}.{name}", n.name),
                        pinned: vec![piece],
                    },
                );
            }
        }
        Ok(SpecRefs {
            outputs,
            refused,
            volumes,
        })
    }
}

/// Reuse the exact immutable release on an interrupted private cut. A
/// generic cut sharing that deployment id cannot discard the marker.
async fn private_retry(
    conn: &mut PgConnection,
    resource: &store::Resource,
    r: &NewRelease,
    workload_hash: &str,
    source: &Value,
) -> Result<Option<String>, OneError> {
    let Some(deployment) = &r.source.deployment_id else {
        return Ok(None);
    };
    let previous = sqlx::query(
        "SELECT id, (source=$3 AND workload_hash=$4 AND config_hash=$5 AND spec_hash=$6
           AND created_by IS NOT DISTINCT FROM $7 AND reason IS NOT DISTINCT FROM $8) AS same
         FROM p_resources.releases
         WHERE resource_id=$1 AND source->>'deployment_id'=$2
           AND ($9 OR source ? 'private_app')
         LIMIT 2",
    )
    .bind(&resource.id)
    .bind(deployment)
    .bind(source)
    .bind(workload_hash)
    .bind(&r.config_hash)
    .bind(spec_hash(&resource.spec))
    .bind(r.created_by.map(|a| a.to_string()))
    .bind(&r.reason)
    .bind(r.source.private_app.is_some())
    .fetch_all(conn)
    .await
    .map_err(pg)?;
    let Some(first) = previous.first() else {
        return Ok(None);
    };
    if previous.len() != 1
        || r.source.private_app.is_none()
        || first.try_get::<Option<bool>, _>("same").map_err(pg)? != Some(true)
    {
        return Err(OneError::conflict(
            "the private App deployment already names a different release",
        ));
    }
    Ok(Some(first.try_get("id").map_err(pg)?))
}

async fn check_activation(
    conn: &mut PgConnection,
    release_id: &str,
    private: Option<PrivateActivation<'_>>,
) -> Result<(), OneError> {
    // Lock the pointer before checking both sides of the transition.
    let candidate = sqlx::query(
        "SELECT r.workspace_id, r.id, r.generation, r.current_release_id, r.deleted_at,
                    l.source ? 'private_app' AS private, l.source->>'deployment_id' AS deployment
             FROM p_resources.releases l JOIN p_resources.resources r ON r.id=l.resource_id
             WHERE l.id=$1 FOR UPDATE OF r",
    )
    .bind(release_id)
    .fetch_optional(&mut *conn)
    .await
    .map_err(pg)?
    .ok_or_else(|| OneError::not_found("release"))?;
    let current: Option<String> = candidate.try_get("current_release_id").map_err(pg)?;
    let marked: bool = candidate.try_get("private").map_err(pg)?;
    let changed = || OneError::conflict("private-app: wrong controller, release or placement");
    if let Some(a) = private {
        if !marked
            || current.as_deref().is_some_and(|id| id != release_id)
            || candidate
                .try_get::<Option<OffsetDateTime>, _>("deleted_at")
                .map_err(pg)?
                .is_some()
            || candidate.try_get::<&str, _>("workspace_id").map_err(pg)? != a.workspace.to_string()
            || candidate.try_get::<&str, _>("id").map_err(pg)? != a.resource
            || candidate.try_get::<i64, _>("generation").map_err(pg)? != a.generation
            || candidate
                .try_get::<Option<&str>, _>("deployment")
                .map_err(pg)?
                != Some(a.deployment)
        {
            return Err(changed());
        }
    } else if marked
        || (current.is_some()
            && sqlx::query_scalar::<_, bool>(
                "SELECT source ? 'private_app' FROM p_resources.releases WHERE id=$1",
            )
            .bind(&current)
            .fetch_optional(&mut *conn)
            .await
            .map_err(pg)?
            .unwrap_or(false))
    {
        return Err(changed());
    }
    Ok(())
}

impl Store {
    /// Inserts an immutable release row under `id`, with its event and audit entry.
    async fn insert(&self, id: String, r: NewRelease) -> Result<CreatedRelease, OneError> {
        if let Some(package) = r.source.package.as_deref() {
            validate_package_pin(package)?;
        }
        validate_private(&r)?;
        let problems = r.workload.problems();
        if !problems.is_empty() {
            return Err(OneError::invalid(format!(
                "invalid-workload: {}",
                problems
                    .iter()
                    .map(|p| format!("{}: {}", p.pointer, p.message))
                    .collect::<Vec<_>>()
                    .join("; ")
            )));
        }
        let resource_id = match &r.target {
            ReleaseTarget::Resource(id) => id.clone(),
            ReleaseTarget::ZeroSite {
                workspace,
                project_id,
                environment,
            } => zero_site(&self.0, *workspace, project_id, environment).await?,
        };
        let workload = serde_json::to_value(&r.workload).map_err(OneError::internal)?;
        let workload_hash = r.workload.hash();
        let source = serde_json::to_value(&r.source).map_err(OneError::internal)?;
        let mut tx = self.0.pool.begin().await.map_err(pg)?;
        if r.source.deployment_id.is_some() {
            // Serialize release cuts for this deployment before taking the
            // shared resource lock. A generic retry cannot race a private cut.
            sqlx::query("SELECT id FROM p_resources.resources WHERE id=$1 FOR UPDATE")
                .bind(&resource_id)
                .execute(&mut *tx)
                .await
                .map_err(pg)?;
        }
        let resource = store::resource_for_release(&mut tx, &resource_id).await?;
        if r.source.package.is_some() && resource.kind != "app" {
            return Err(OneError::invalid("only App releases can retain a package"));
        }
        no_release_of_managed_elsewhere(&self.0, &resource)?;
        if let Some(id) = private_retry(&mut tx, &resource, &r, &workload_hash, &source).await? {
            tx.commit().await.map_err(pg)?;
            return Ok(CreatedRelease {
                id,
                resource_id,
                workload_hash,
            });
        }
        let workspace: WorkspaceId = resource
            .workspace_id
            .parse()
            .map_err(|_| OneError::internal("a resource's workspace id"))?;
        sqlx::query(
            "INSERT INTO p_resources.releases
                 (id, workspace_id, resource_id, environment_id, workload, workload_hash,
                  config_hash, source, reason, created_by, spec_hash)
             VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11)",
        )
        .bind(&id)
        .bind(&resource.workspace_id)
        .bind(&resource.id)
        .bind(&resource.environment_id)
        .bind(&workload)
        .bind(&workload_hash)
        .bind(&r.config_hash)
        .bind(&source)
        .bind(&r.reason)
        .bind(r.created_by.map(|a| a.to_string()))
        .bind(spec_hash(&resource.spec))
        .execute(&mut *tx)
        .await
        .map_err(pg)?;
        let event = json!({
            "id": id,
            "project_id": resource.project_id,
            "environment_id": resource.environment_id,
            "kind": resource.kind,
            "name": resource.name,
            "generation": resource.generation,
            "observed_generation": resource.observed_generation,
        });
        ops::publish(&mut tx, workspace, "release.created", event).await?;
        // Releases are made by the platform's programs (a deploy, a re-bake); who asked is in the
        // facts.
        ops::audit(
            &mut tx,
            &Principal::System,
            workspace,
            "release.created",
            &id,
            json!({ "resource": resource.id, "workload_hash": workload_hash,
                    "config_hash": r.config_hash, "reason": r.reason, "source": source,
                    "created_by": r.created_by.map(|a| a.to_string()) }),
        )
        .await?;
        tx.commit().await.map_err(pg)?;
        Ok(CreatedRelease {
            id,
            resource_id: resource.id,
            workload_hash,
        })
    }
}

/// The spec with the images a build made (spec 031 / H10): `images[""]` replaces the spec's
/// `image`, `images[<process>]` that process's. The kinds that build (`app`) name images there;
/// for the others the map is empty and the spec is used as it is.
fn with_images(spec: &Value, images: &std::collections::BTreeMap<String, String>) -> Value {
    if images.is_empty() {
        return spec.clone();
    }
    let mut out = spec.clone();
    if let Some(image) = images.get("")
        && let Some(map) = out.as_object_mut()
    {
        map.insert("image".to_owned(), Value::String(image.clone()));
    }
    if let Some(processes) = out.get_mut("processes").and_then(Value::as_array_mut) {
        for p in processes {
            let named = p
                .get("name")
                .and_then(Value::as_str)
                .and_then(|n| images.get(n))
                .cloned();
            if let (Some(image), Some(map)) = (named, p.as_object_mut()) {
                map.insert("image".to_owned(), Value::String(image));
            }
        }
    }
    out
}

/// A resource of a kind managed elsewhere (spec 080 / H59: an adopted thing) runs where it is:
/// no release is cut of it, and no rollout planned.
pub(crate) fn no_release_of_managed_elsewhere(
    deps: &Deps,
    resource: &store::Resource,
) -> Result<(), OneError> {
    if deps.kinds.is_managed_elsewhere(&resource.kind) {
        return Err(OneError::Conflict(format!(
            "managed-elsewhere: `{}` stands for something that runs outside Ever One's deploys, \
             so it has no releases",
            resource.name
        )));
    }
    Ok(())
}

/// The hash of a resource's spec, as a release records it.
fn spec_hash(spec: &Value) -> String {
    ever_one_deploy_api::workload::sha256(&ever_one_deploy_api::workload::canonical_json(spec))
}

impl Store {
    /// The kind of `resource`'s environment: its row's, else what its name says.
    async fn environment_kind(
        &self,
        workspace: WorkspaceId,
        resource: &store::Resource,
    ) -> Result<ever_one_resources_api::model::EnvironmentKind, OneError> {
        let mut conn = self.0.pool.acquire().await.map_err(pg)?;
        Ok(
            store::environment_by_id(&mut conn, workspace, &resource.environment_id)
                .await?
                .and_then(|e| ever_one_resources_api::model::EnvironmentKind::parse(&e.kind))
                .unwrap_or_else(|| {
                    ever_one_resources_api::model::EnvironmentKind::of_name(&resource.environment)
                }),
        )
    }

    /// Compiles `resource`'s spec as it stands into the workload a release `id` would hold, with
    /// its resolved configuration, and that configuration's hash. Reads only: what a release is
    /// cut from, and what the plan dry run shows (spec 024 / H03, A-H03-8).
    pub(crate) async fn compile(
        &self,
        resource: &store::Resource,
        id: &str,
        r: &SpecRelease,
    ) -> Result<(ever_one_deploy_api::workload::Workload, String), OneError> {
        use ever_one_secrets_api::config::{Phase, ReleaseContext, ResolveRequest};
        no_release_of_managed_elsewhere(&self.0, resource)?;
        let workspace: WorkspaceId = resource
            .workspace_id
            .parse()
            .map_err(|_| OneError::internal("a resource's workspace id"))?;
        let environment_kind = self.environment_kind(workspace, resource).await?;
        let refs = self
            .spec_refs(workspace, resource, environment_kind)
            .await?;
        let cx = ever_one_resources_api::kinds::EnvCtx {
            workspace,
            project_id: &resource.project_id,
            environment: &resource.environment,
            environment_kind,
            resource: &resource.name,
            // Spec 035 / H14: a compile names no host; the outputs and stored URLs do.
            cluster_namespace: None,
        };
        let mut workload = match self.0.kinds.compile(
            &resource.kind,
            &with_images(&resource.spec, &r.source.images),
            &cx,
            &refs,
        ) {
            None => {
                return Err(OneError::invalid(format!(
                    "unknown-kind: no kind `{}` is installed",
                    resource.kind
                )));
            }
            Some(Err(problems)) => {
                return Err(OneError::invalid(format!(
                    "spec-does-not-compile: {}",
                    problems
                        .iter()
                        .map(|p| format!("{}: {}", p.pointer, p.message))
                        .collect::<Vec<_>>()
                        .join("; ")
                )));
            }
            Some(Ok(w)) => w,
        };
        crate::volume_refs::resolve_or_refuse(
            &mut workload,
            (&resource.id, &resource.kind),
            resource
                .placement
                .as_ref()
                .and_then(|p| p.get("target"))
                .and_then(Value::as_str),
            &refs.volumes,
            &self.0.kinds,
            &cx,
        )?;
        let mut config_hash = ever_one_secrets_api::config::config_hash(&[], &[]);
        if self.0.config.is_installed() {
            for process in &mut workload.processes {
                let resolved = self
                    .0
                    .config
                    .resolve(&ResolveRequest {
                        workspace,
                        resource_id: resource.id.clone(),
                        phase: Phase::Runtime,
                        process: Some(process.name.clone()),
                        principal: None,
                        release: ReleaseContext {
                            release_id: Some(id.to_owned()),
                            deployment_id: r.deployment_id.clone(),
                            git_sha: r.source.commit.clone(),
                            git_ref: r.source.git_ref.clone(),
                            build_id: r.source.build_id.clone(),
                            preview_ref: None,
                            pull_request: None,
                        },
                    })
                    .await?;
                config_hash.clone_from(&resolved.config_hash);
                let mut env: std::collections::BTreeMap<
                    String,
                    ever_one_deploy_api::workload::EnvVar,
                > = process.env.drain(..).map(|v| (v.name.clone(), v)).collect();
                for var in resolved.env_vars() {
                    env.insert(var.name.clone(), var);
                }
                process.env = env.into_values().collect();
                process.files =
                    with_config_files(std::mem::take(&mut process.files), resolved.file_mounts());
                pin_route_users(&mut workload.routes, &process.name, &resolved)?;
            }
        }
        if resource.untrusted {
            without_secrets(&mut workload);
        }
        Ok((workload, config_hash))
    }
}

/// A basic gate's users (spec H06) in the routes of `process`: the secret of that
/// process's configuration (`resolved`), pinned with the release as its variables are.
///
/// # Errors
/// `Invalid` for a name that is not a secret variable of the configuration.
fn pin_route_users(
    routes: &mut [ever_one_deploy_api::workload::Route],
    process: &str,
    resolved: &ever_one_secrets_api::config::ResolvedConfig,
) -> Result<(), OneError> {
    for route in routes.iter_mut().filter(|r| r.process == process) {
        let route_name = route.name.clone();
        if let ever_one_deploy_api::workload::RouteAuth::Basic {
            users_secret_ref: Some(users),
        } = &mut route.auth
            && users.pinned.is_empty()
        {
            let pinned = resolved
                .get(&users.name)
                .filter(|v| v.is_secret())
                .and_then(|v| v.to_env_var().secret_ref)
                .ok_or_else(|| {
                    OneError::invalid(format!(
                        "route `{route_name}`: `{}` is not a secret of the resource's configuration",
                        users.name
                    ))
                })?;
            *users = pinned;
        }
    }
    Ok(())
}

/// The kind's own files (a database's `postgresql.conf`, spec 035) with the configuration's file
/// variables over them: one file per mount path, where a variable's wins, as a variable of the
/// same name wins over the kind's environment. Sorted by mount path.
fn with_config_files(
    own: Vec<ever_one_deploy_api::workload::FileMount>,
    config: Vec<ever_one_deploy_api::workload::FileMount>,
) -> Vec<ever_one_deploy_api::workload::FileMount> {
    let mut files: std::collections::BTreeMap<_, _> =
        own.into_iter().map(|f| (f.mount_path.clone(), f)).collect();
    for file in config {
        files.insert(file.mount_path.clone(), file);
    }
    files.into_values().collect()
}

/// Spec 033 / H12 decision 11: an untrusted preview's workload references no secret. The kind's
/// own secret references, other resources' outputs (a database's URL) and secret files go, so
/// nothing a node agent fetches just in time is a secret of the project.
fn without_secrets(workload: &mut ever_one_deploy_api::workload::Workload) {
    for process in &mut workload.processes {
        process
            .env
            .retain(|v| v.secret_ref.is_none() && v.resource_ref.is_none());
        process.files.retain(|f| f.secret_ref.is_none());
    }
    for volume in &mut workload.volumes {
        volume.files.retain(|f| f.secret_ref.is_none());
    }
    // A basic gate keeps its secret's name but not where its value lives: the node refuses it,
    // saying an untrusted preview gets no secrets (H06).
    for route in &mut workload.routes {
        if let ever_one_deploy_api::workload::RouteAuth::Basic {
            users_secret_ref: Some(users),
        } = &mut route.auth
        {
            users.pinned.clear();
        }
    }
}

#[async_trait]
impl ReleaseStore for Store {
    async fn create(&self, r: NewRelease) -> Result<CreatedRelease, OneError> {
        self.insert(ids::new_id(ids::RELEASE), r).await
    }

    /// Spec H09: compile the current spec, resolve every process's configuration (its own
    /// `EVER_ONE_PROCESS`, the release's id), and store names, plain values and pinned secret
    /// references only. Resolved variables override the spec's own `env` of the same name.
    async fn create_from_spec(&self, r: SpecRelease) -> Result<CreatedRelease, OneError> {
        if r.source.private_app.is_some() {
            return Err(OneError::conflict(
                "a signed private App requires the App deployment controller",
            ));
        }
        let resource = {
            let mut conn = self.0.pool.acquire().await.map_err(pg)?;
            store::resource_for_release(&mut conn, &r.resource_id).await?
        };
        // One release per deployment (spec 031 / H10): a pipeline step that runs again after a
        // crash finds the release it cut.
        if let Some(deployment) = &r.deployment_id {
            let mut conn = self.0.pool.acquire().await.map_err(pg)?;
            let cut = sqlx::query(
                "SELECT id, resource_id, workload_hash, source->>'package' AS package, source ? 'private_app' AS private_app FROM p_resources.releases
                  WHERE resource_id = $1 AND source->>'deployment_id' = $2
                  ORDER BY created_at LIMIT 1",
            )
            .bind(&resource.id)
            .bind(deployment)
            .fetch_optional(&mut *conn)
            .await
            .map_err(pg)?;
            if let Some(row) = cut {
                if row.try_get::<bool, _>("private_app").map_err(pg)?
                    || row.try_get::<Option<String>, _>("package").map_err(pg)? != r.source.package
                {
                    return Err(OneError::conflict(
                        "the App package changed for this deployment",
                    ));
                }
                return Ok(CreatedRelease {
                    id: row.try_get("id").map_err(pg)?,
                    resource_id: row.try_get("resource_id").map_err(pg)?,
                    workload_hash: row.try_get("workload_hash").map_err(pg)?,
                });
            }
        }
        if r.expected_generation
            .is_some_and(|generation| generation != resource.generation)
        {
            return Err(OneError::conflict("the resource changed during the build"));
        }
        let id = ids::new_id(ids::RELEASE);
        let (workload, config_hash) = self.compile(&resource, &id, &r).await?;
        self.insert(
            id,
            NewRelease {
                target: ReleaseTarget::Resource(resource.id.clone()),
                workload,
                config_hash,
                source: r.source,
                reason: r.reason,
                created_by: r.created_by,
            },
        )
        .await
    }

    async fn keep_set(&self, scope: KeepScope) -> Result<Vec<String>, OneError> {
        let mut conn = self.0.pool.acquire().await.map_err(pg)?;
        keep_digests(&mut conn, &scope, KEEP).await
    }

    /// Spec 024 / H03 decision 12: what a rollout observed. The phase and one condition go
    /// into `status`; `observed_generation` only ever moves forward.
    async fn report_status(&self, report: StatusReport) -> Result<(), OneError> {
        let mut tx = self.0.pool.begin().await.map_err(pg)?;
        let row = sqlx::query(
            "SELECT workspace_id, project_id, environment_id, kind, name, status, generation,
                    observed_generation, spec
               FROM p_resources.resources WHERE id = $1 AND deleted_at IS NULL FOR UPDATE",
        )
        .bind(&report.resource_id)
        .fetch_optional(&mut *tx)
        .await
        .map_err(pg)?;
        // Deleted, or purged: the report is of something that is gone.
        let Some(row) = row else {
            return Ok(());
        };
        let before: Value = row.try_get("status").map_err(pg)?;
        let observed_before: i64 = row.try_get("observed_generation").map_err(pg)?;
        let mut status: Status =
            serde_json::from_value(before.clone()).unwrap_or_else(|_| Status::pending_target());
        status.phase = report.phase;
        if let Some(mut condition) = report.condition {
            // `since` is when the condition last changed its answer, not when it was last said.
            let unchanged = status
                .conditions
                .iter()
                .find(|c| c.kind == condition.kind && c.status == condition.status)
                .and_then(|c| c.since.clone());
            condition.since = unchanged.or_else(|| {
                OffsetDateTime::now_utc()
                    .format(&time::format_description::well_known::Rfc3339)
                    .ok()
            });
            status.conditions.retain(|c| c.kind != condition.kind);
            status.conditions.push(condition);
        }
        // The target converged to a release; the resource converged to its newest generation
        // only if that release is of the spec as it stands (a release from before the hash was
        // recorded is taken as current).
        let mut converged = report.observed_generation;
        if let (Some(_), Some(release)) = (converged, &report.release_id) {
            let cut_from: Option<Option<String>> = sqlx::query_scalar(
                "SELECT spec_hash FROM p_resources.releases WHERE id = $1 AND resource_id = $2",
            )
            .bind(release)
            .bind(&report.resource_id)
            .fetch_optional(&mut *tx)
            .await
            .map_err(pg)?;
            let spec: Value = row.try_get("spec").map_err(pg)?;
            if cut_from
                .flatten()
                .is_some_and(|hash| hash != spec_hash(&spec))
            {
                converged = None;
            }
        }
        let observed = converged.map_or(observed_before, |g| g.max(observed_before));
        let after = serde_json::to_value(&status).map_err(OneError::internal)?;
        if after == before && observed == observed_before {
            return Ok(());
        }
        sqlx::query(
            "UPDATE p_resources.resources
                SET status = $2, observed_generation = $3, updated_at = now() WHERE id = $1",
        )
        .bind(&report.resource_id)
        .bind(&after)
        .bind(observed)
        .execute(&mut *tx)
        .await
        .map_err(pg)?;
        let workspace: String = row.try_get("workspace_id").map_err(pg)?;
        let workspace: WorkspaceId = workspace
            .parse()
            .map_err(|_| OneError::internal("a resource's workspace id"))?;
        let data = json!({
            "id": report.resource_id,
            "project_id": row.try_get::<String, _>("project_id").map_err(pg)?,
            "environment_id": row.try_get::<String, _>("environment_id").map_err(pg)?,
            "kind": row.try_get::<String, _>("kind").map_err(pg)?,
            "name": row.try_get::<String, _>("name").map_err(pg)?,
            "phase": status.phase.as_str(),
            "generation": row.try_get::<i64, _>("generation").map_err(pg)?,
            "observed_generation": observed,
        });
        ops::publish(&mut tx, workspace, "resource.status_changed", data).await?;
        tx.commit().await.map_err(pg)
    }

    async fn set_current(&self, release_id: &str) -> Result<(), OneError> {
        self.activate(release_id, None).await
    }

    async fn activate_private(&self, activation: PrivateActivation<'_>) -> Result<(), OneError> {
        self.activate(activation.release, Some(activation)).await
    }
}

impl Store {
    async fn activate(
        &self,
        release_id: &str,
        private: Option<PrivateActivation<'_>>,
    ) -> Result<(), OneError> {
        let mut tx = self.0.pool.begin().await.map_err(pg)?;
        sqlx::query("LOCK TABLE p_resources.live_apps IN ROW EXCLUSIVE MODE")
            .execute(&mut *tx)
            .await
            .map_err(pg)?;
        check_activation(&mut tx, release_id, private).await?;
        let row = sqlx::query(
            "UPDATE p_resources.resources r SET current_release_id = l.id, updated_at = now()
               FROM p_resources.releases l
              WHERE l.id = $1 AND r.id = l.resource_id
                AND r.current_release_id IS DISTINCT FROM l.id
             RETURNING r.workspace_id, r.id, r.project_id, r.environment_id, r.kind, r.name,
                       r.generation, r.observed_generation",
        )
        .bind(release_id)
        .fetch_optional(&mut *tx)
        .await
        .map_err(pg)?;
        if let Some(row) = row {
            let workspace: String = row.try_get("workspace_id").map_err(pg)?;
            let workspace: WorkspaceId = workspace
                .parse()
                .map_err(|_| OneError::internal("a resource's workspace id"))?;
            let data = json!({
                "id": row.try_get::<String, _>("id").map_err(pg)?,
                "project_id": row.try_get::<String, _>("project_id").map_err(pg)?,
                "environment_id": row.try_get::<String, _>("environment_id").map_err(pg)?,
                "kind": row.try_get::<String, _>("kind").map_err(pg)?,
                "name": row.try_get::<String, _>("name").map_err(pg)?,
                "generation": row.try_get::<i64, _>("generation").map_err(pg)?,
                "observed_generation": row.try_get::<i64, _>("observed_generation").map_err(pg)?,
            });
            if data["kind"] == "app" {
                sqlx::query(
                    "INSERT INTO p_resources.live_apps AS h (resource_id, recent)
                     VALUES ($1, ARRAY[$2::text])
                     ON CONFLICT (resource_id) DO UPDATE
                        SET recent=(array_prepend($2::text, array_remove(h.recent, $2::text)))[1:10]",
                ).bind(row.try_get::<String,_>("id").map_err(pg)?).bind(release_id)
                 .execute(&mut *tx).await.map_err(pg)?;
            }
            ops::publish(&mut tx, workspace, "resource.release_changed", data).await?;
        } else {
            // An unchanged release is a safe retry. One already lost to
            // pruning must never be reported as successfully activated.
            let current: bool = sqlx::query_scalar(
                "SELECT EXISTS(SELECT 1 FROM p_resources.resources r
                   JOIN p_resources.releases l ON l.resource_id = r.id
                   WHERE l.id = $1 AND r.current_release_id = l.id)",
            )
            .bind(release_id)
            .fetch_one(&mut *tx)
            .await
            .map_err(pg)?;
            if !current {
                return Err(OneError::not_found("release"));
            }
        }
        tx.commit().await.map_err(pg)
    }
}

/// Releases past retention go (decision 17), daily.
pub(crate) async fn prune_due(deps: &Deps) -> Result<u64, OneError> {
    let mut tx = deps.pool.begin().await.map_err(pg)?;
    let pruned = prune(&mut tx, KEEP).await?;
    tx.commit().await.map_err(pg)?;
    Ok(pruned)
}

/// `resources.releases.list`.
pub(crate) async fn list_of(
    deps: &Deps,
    actor: &Actor,
    resource_id: &str,
) -> Result<Vec<Release>, OneError> {
    let resource = ops::get_resource(deps, actor, resource_id).await?;
    let mut conn = deps.pool.acquire().await.map_err(pg)?;
    list(&mut conn, actor.workspace, &resource.id, KEEP).await
}

/// `resources.releases.get`.
pub(crate) async fn get_one(deps: &Deps, actor: &Actor, id: &str) -> Result<Release, OneError> {
    if !ids::is_id(id, ids::RELEASE) {
        return Err(OneError::not_found("release"));
    }
    let mut conn = deps.pool.acquire().await.map_err(pg)?;
    get(&mut conn, actor.workspace, id)
        .await?
        .ok_or_else(|| OneError::not_found("release"))
}

#[cfg(test)]
mod tests {
    use ever_one_deploy_api::workload::{FileMount, SecretRef};

    use super::with_config_files;

    fn plain(path: &str, content: &str) -> FileMount {
        FileMount {
            mount_path: path.to_owned(),
            mode: 0o444,
            uid: None,
            gid: None,
            content: Some(content.to_owned()),
            secret_ref: None,
            certificate: None,
        }
    }

    /// A kind's own files stay in the release (binding the configuration must not replace a
    /// database's `postgresql.conf` and `pg_hba.conf` with no files at all); a file variable at
    /// the same path wins, one at another path is added, and a kind with no files of its own
    /// gets exactly the configuration's.
    #[test]
    fn a_kinds_own_files_stay_under_the_configurations() {
        let own = vec![
            plain("/etc/postgresql/postgresql.conf", "conf"),
            plain("/etc/postgresql/pg_hba.conf", "hba"),
        ];
        let secret = FileMount {
            secret_ref: Some(SecretRef::named("TLS_KEY")),
            content: None,
            ..plain("/etc/app/tls.key", "")
        };
        assert_eq!(
            with_config_files(own.clone(), Vec::new()),
            [own[1].clone(), own[0].clone()]
        );
        let merged = with_config_files(
            own.clone(),
            vec![plain("/etc/postgresql/pg_hba.conf", "mine"), secret.clone()],
        );
        assert_eq!(
            merged,
            [
                secret.clone(),
                plain("/etc/postgresql/pg_hba.conf", "mine"),
                own[0].clone()
            ]
        );
        assert_eq!(
            with_config_files(Vec::new(), vec![secret.clone()]),
            [secret]
        );
    }

    /// Nothing changes for the kinds that compile no files (apps, workers, static sites, stacks,
    /// previews): their release gets exactly the configuration's files, in the resolver's order
    /// (sorted by mount path), secret and plain, with their modes and owners.
    #[test]
    fn a_kind_without_files_gets_exactly_the_configurations() {
        let config = vec![
            FileMount {
                mode: 0o400,
                uid: Some(1000),
                gid: Some(1000),
                content: None,
                secret_ref: Some(SecretRef::named("CERT_KEY")),
                ..plain("/app/certs/key.pem", "")
            },
            plain("/app/config.yaml", "port: 8080"),
            plain("/etc/app/feature-flags.json", "{}"),
        ];
        assert_eq!(with_config_files(Vec::new(), config.clone()), config);
        assert!(with_config_files(Vec::new(), Vec::new()).is_empty());
    }
}
