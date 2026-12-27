//! Retention (decision 30): the daily job `registry.gc` deletes the images One pushed that
//! nothing keeps any more.
//!
//! Kept, per workspace: every digest a release keeps (H01's keep set: the last 50 releases per
//! resource and every one a resource points at), the 10 newest digests of each repository (the
//! last builds of its resource), and anything pushed in the last 7 days. The rest is deleted from
//! the built-in registry, and from a workspace's own registry only where `allow_delete` is on —
//! always only in repositories One created (`p_registry.repositories`). A deleted digest is marked
//! (`deleted_at`), with its signature deleted beside it, so builds stop reusing it.
//!
//! Without H01's release store nothing is deleted: what releases keep cannot be known.

use std::collections::BTreeSet;
use std::time::Duration;

use async_trait::async_trait;
use ever_one_core::{OneError, WorkspaceId};
use ever_one_image_registry_api::{Digest, RegistryError, RepoScope, ScopeAction};
use ever_one_plugin_api::{JobHandler, JobOutcome};
use ever_one_resources_api::slots::KeepScope;
use serde_json::{Value, json};
use sqlx::Row as _;

use crate::Deps;
use crate::store::{self, pg};

/// The job kind.
pub(crate) const JOB: &str = "registry.gc";
/// How often it runs.
pub(crate) const EVERY: Duration = Duration::from_hours(24);
/// Digests younger than this are kept.
const KEEP_DAYS: i32 = 7;
/// The newest digests of each repository that are kept.
const KEEP_NEWEST: i64 = 10;
/// How long the grants the job deletes with live.
const GRANT_TTL: Duration = Duration::from_mins(5);

/// The job handler.
pub(crate) struct Gc(pub(crate) Deps);

#[async_trait]
impl JobHandler for Gc {
    fn kind(&self) -> &'static str {
        JOB
    }

    async fn run(&self, payload: Value) -> JobOutcome {
        let only = payload
            .get("workspace")
            .and_then(Value::as_str)
            .and_then(|w| w.parse::<WorkspaceId>().ok());
        match collect(&self.0, only).await {
            Ok(report) => {
                tracing::info!(report = %report, "registry: retention ran");
                JobOutcome::Done
            }
            Err(e) => JobOutcome::from(e),
        }
    }
}

/// Runs retention for one workspace, or every workspace with repositories One created; what it
/// deleted and kept, by workspace.
///
/// # Errors
/// Storage failures and the release store's; a registry's failure skips that digest.
pub(crate) async fn collect(deps: &Deps, only: Option<WorkspaceId>) -> Result<Value, OneError> {
    if !deps.releases.is_installed() {
        return Ok(json!({ "skipped": "no release store: nothing can be known to be unused" }));
    }
    let workspaces: Vec<String> = match only {
        Some(ws) => vec![ws.to_string()],
        None => sqlx::query_scalar(
            "SELECT DISTINCT workspace_id FROM p_registry.repositories ORDER BY workspace_id",
        )
        .fetch_all(&deps.pool)
        .await
        .map_err(pg)?,
    };
    let mut report = serde_json::Map::new();
    for ws in workspaces {
        let Ok(workspace) = ws.parse::<WorkspaceId>() else {
            continue;
        };
        report.insert(ws, workspace_gc(deps, workspace).await?);
    }
    Ok(Value::Object(report))
}

/// One candidate: an image One pushed that no age or count rule keeps.
struct Candidate {
    registry_id: String,
    endpoint: String,
    repository: String,
    digest: String,
    signature_ref: Option<String>,
}

async fn workspace_gc(deps: &Deps, workspace: WorkspaceId) -> Result<Value, OneError> {
    let kept: BTreeSet<String> = deps
        .releases
        .keep_set(KeepScope::Workspace(workspace))
        .await?
        .into_iter()
        .collect();
    // Images One pushed into repositories it created, older than the age rule and past the
    // newest of their repository, in registries retention may delete from.
    let rows = sqlx::query(
        "WITH ranked AS (
           SELECT i.registry_id, i.repository, i.digest, i.signature_ref, i.pushed_at,
                  row_number() OVER (PARTITION BY i.registry_id, i.repository
                                     ORDER BY i.pushed_at DESC, i.digest) AS newest
             FROM p_registry.images i
             JOIN p_registry.repositories p
               ON p.registry_id = i.registry_id AND p.name = i.repository
            WHERE p.workspace_id = $1 AND i.deleted_at IS NULL
         )
         SELECT k.registry_id, r.endpoint, k.repository, k.digest, k.signature_ref
           FROM ranked k
           JOIN p_registry.registries r ON r.id = k.registry_id
          WHERE k.newest > $2
            AND k.pushed_at < now() - make_interval(days => $3)
            AND r.deleted_at IS NULL
            AND (r.workspace_id IS NULL OR r.allow_delete)
          ORDER BY k.registry_id, k.repository, k.pushed_at",
    )
    .bind(workspace.to_string())
    .bind(KEEP_NEWEST)
    .bind(KEEP_DAYS)
    .fetch_all(&deps.pool)
    .await
    .map_err(pg)?;
    let mut candidates = Vec::with_capacity(rows.len());
    for r in &rows {
        candidates.push(Candidate {
            registry_id: r.try_get("registry_id").map_err(pg)?,
            endpoint: r.try_get("endpoint").map_err(pg)?,
            repository: r.try_get("repository").map_err(pg)?,
            digest: r.try_get("digest").map_err(pg)?,
            signature_ref: r.try_get("signature_ref").map_err(pg)?,
        });
    }
    let mut deleted = Vec::new();
    let mut kept_by_release = 0_u64;
    let mut skipped = Vec::new();
    for c in candidates {
        if kept.contains(&format!("{}/{}@{}", c.endpoint, c.repository, c.digest)) {
            kept_by_release += 1;
            continue;
        }
        match delete(deps, workspace, &c).await {
            Ok(()) => {
                sqlx::query(
                    "UPDATE p_registry.images SET deleted_at = now()
                      WHERE registry_id = $1 AND repository = $2 AND digest = $3",
                )
                .bind(&c.registry_id)
                .bind(&c.repository)
                .bind(&c.digest)
                .execute(&deps.pool)
                .await
                .map_err(pg)?;
                deleted.push(format!("{}/{}@{}", c.endpoint, c.repository, c.digest));
            }
            Err(why) => {
                tracing::warn!(
                    image = %format!("{}/{}@{}", c.endpoint, c.repository, c.digest),
                    error = %why,
                    "registry: retention kept an image it could not delete"
                );
                skipped.push(why.to_string());
            }
        }
    }
    Ok(json!({ "deleted": deleted, "kept_by_release": kept_by_release, "skipped": skipped.len() }))
}

/// Deletes one image (and its signature, when it is beside it); an image already gone counts as
/// deleted.
async fn delete(deps: &Deps, workspace: WorkspaceId, c: &Candidate) -> Result<(), OneError> {
    let config = store::config(&deps.pool, &deps.sealer, workspace, &c.registry_id).await?;
    let registry = deps.registries.open(&config).map_err(OneError::from)?;
    if !registry.capabilities().delete {
        return Err(OneError::NotConfigured(format!(
            "the registry at {} cannot delete",
            c.endpoint
        )));
    }
    let digest: Digest = c
        .digest
        .parse()
        .map_err(|e| OneError::invalid(format!("{e}")))?;
    let grant = registry
        .grant(
            &[RepoScope::new(
                c.repository.clone(),
                &[ScopeAction::Pull, ScopeAction::Delete],
            )],
            GRANT_TTL,
        )
        .await
        .map_err(OneError::from)?;
    // The signature first: an artifact left without its image is useless.
    let signature = c
        .signature_ref
        .as_deref()
        .and_then(|s| s.strip_prefix(&format!("{}/{}@", c.endpoint, c.repository)))
        .and_then(|d| d.parse::<Digest>().ok());
    for d in signature.iter().chain(std::iter::once(&digest)) {
        match registry.delete(&grant, &c.repository, d).await {
            Ok(()) | Err(RegistryError::NotFound(_)) => {}
            Err(e) => return Err(OneError::from(e)),
        }
    }
    Ok(())
}
