//! Image watches (spec 029 / H08 decisions 23-24).
//!
//! A resource whose `source` is an image tracked by a tag (`track { mode: tag }` follows one tag's
//! digest), a semver range (the highest tag that satisfies it) or a pattern (the greatest tag
//! that matches it) is watched: the bindings mirror keeps one row per such resource, and the job
//! `sources.image_poll` resolves due rows through the workspace's registry (H11's
//! `RegistryReaders`): tag lists and manifest resolution only, an index followed by its index
//! digest. A new digest appends `source.image_updated { resource_id, tag, digest,
//! previous_digest }` once; the first resolution only records the digest (the release of the spec
//! that named the image pins it). Pinned digests and fixed tags are not watched. Webhooks shorten
//! the wait: `vcs.package_published` makes the watches of that image due, and a registry that can
//! only call a plain URL calls `/v1/hooks/registry/<token>`.

use std::time::Duration;

use async_trait::async_trait;
use axum::extract::{Path, State};
use axum::http::StatusCode;
use ever_one_core::{Event, OneError, WorkspaceId};
use ever_one_image_registry_api::{ImageRegistry, Reference, TagQuery};
use ever_one_plugin_api::{EventConsumer, JobHandler, JobOutcome, Schedule};
use ever_one_resources_api::slots::ResourceSnapshot;
use serde_json::{Value, json};
use sha2::Digest as _;
use sqlx::Row as _;

use crate::Deps;
use crate::ops::{Actor, publish, rfc3339_now};
use crate::store::pg;

/// The job's kind.
pub(crate) const POLL_JOB: &str = "sources.image_poll";
/// How often the job looks for due watches (decision 24).
const EVERY: Duration = Duration::from_secs(60);
/// How many watches one run resolves.
const BATCH: i64 = 50;
/// How many pages of tags a range or a pattern reads, at most.
const TAG_PAGES: usize = 20;
/// A pull grant lives this long; one poll needs seconds.
const GRANT_TTL: Duration = Duration::from_secs(300);
/// A pattern's compiled size limit: patterns are evaluated in linear time (decision 23).
const REGEX_SIZE: usize = 64 * 1024;

/// What a watched image source asks for.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Watched {
    pub(crate) registry: String,
    pub(crate) repository: String,
    pub(crate) mode: String,
    pub(crate) value: String,
    pub(crate) interval: i32,
}

/// The watch a spec asks for: an image source with a registry and `track`; `None` otherwise
/// (a pinned digest, a fixed tag, a public image without a registry, another kind).
pub(crate) fn watched(spec: &Value) -> Option<Watched> {
    let source = spec.get("source")?;
    if source.get("kind").and_then(Value::as_str) != Some("image") {
        return None;
    }
    let track = source.get("track")?;
    Some(Watched {
        registry: source.get("registry")?.as_str()?.to_owned(),
        repository: source.get("repository")?.as_str()?.to_owned(),
        mode: track.get("mode")?.as_str()?.to_owned(),
        value: track.get("value")?.as_str()?.to_owned(),
        interval: source
            .get("interval_minutes")
            .and_then(Value::as_i64)
            .and_then(|m| i32::try_from(m).ok())
            .unwrap_or(5)
            .clamp(1, 60),
    })
}

/// Brings one resource's image watch in line with its spec: a changed source is due at once and
/// keeps the digest it last saw (so a re-saved spec does not announce the same image again).
pub(crate) async fn mirror(
    deps: &Deps,
    workspace: WorkspaceId,
    id: &str,
    snapshot: Option<&ResourceSnapshot>,
) -> Result<(), OneError> {
    let wanted = snapshot
        .filter(|s| s.workspace == workspace && !s.deleted)
        .and_then(|s| watched(&s.spec));
    let Some(w) = wanted else {
        sqlx::query("DELETE FROM p_sources.image_watches WHERE resource_id = $1")
            .bind(id)
            .execute(&deps.pool)
            .await
            .map_err(pg)?;
        return Ok(());
    };
    sqlx::query(
        "INSERT INTO p_sources.image_watches
            (resource_id, workspace_id, registry_id, repository, mode, value, interval_minutes)
         VALUES ($1, $2, $3, $4, $5, $6, $7)
         ON CONFLICT (resource_id) DO UPDATE
            SET registry_id = EXCLUDED.registry_id, repository = EXCLUDED.repository,
                mode = EXCLUDED.mode, value = EXCLUDED.value,
                interval_minutes = EXCLUDED.interval_minutes, workspace_id = EXCLUDED.workspace_id,
                next_poll_at = CASE
                    WHEN (p_sources.image_watches.registry_id, p_sources.image_watches.repository,
                          p_sources.image_watches.mode, p_sources.image_watches.value)
                         IS DISTINCT FROM
                         (EXCLUDED.registry_id, EXCLUDED.repository, EXCLUDED.mode, EXCLUDED.value)
                    THEN now() ELSE p_sources.image_watches.next_poll_at END,
                updated_at = now()",
    )
    .bind(id)
    .bind(workspace.to_string())
    .bind(&w.registry)
    .bind(&w.repository)
    .bind(&w.mode)
    .bind(&w.value)
    .bind(w.interval)
    .execute(&deps.pool)
    .await
    .map_err(pg)?;
    Ok(())
}

/// The repository within the registry: a repository named with the registry's host is read
/// without it.
fn within(registry: &dyn ImageRegistry, repository: &str) -> String {
    let host = registry.endpoint().trim_end_matches('/');
    repository
        .strip_prefix(host)
        .and_then(|r| r.strip_prefix('/'))
        .unwrap_or(repository)
        .to_owned()
}

/// Every tag of a repository, page after page (at most [`TAG_PAGES`]).
async fn all_tags(
    registry: &dyn ImageRegistry,
    grant: &ever_one_image_registry_api::RegistryGrant,
    repository: &str,
) -> Result<Vec<String>, OneError> {
    let mut tags = Vec::new();
    let mut query = TagQuery {
        after: None,
        limit: 100,
    };
    for _ in 0..TAG_PAGES {
        let page = registry.tags(grant, repository, &query).await?;
        tags.extend(page.tags);
        match page.next {
            Some(next) => query.after = Some(next),
            None => break,
        }
    }
    Ok(tags)
}

/// The tag a watch follows now, from the repository's tags (`tag` mode reads none).
pub(crate) fn pick(mode: &str, value: &str, tags: &[String]) -> Result<Option<String>, String> {
    match mode {
        "tag" => Ok(Some(value.to_owned())),
        "semver" => {
            let range = semver::VersionReq::parse(value.trim())
                .map_err(|e| format!("`{value}` is not a version range: {e}"))?;
            Ok(tags
                .iter()
                .filter_map(|t| {
                    let version = semver::Version::parse(t.strip_prefix('v').unwrap_or(t)).ok()?;
                    range.matches(&version).then_some((version, t))
                })
                .max_by(|a, b| a.0.cmp(&b.0))
                .map(|(_, t)| t.clone()))
        }
        "regex" => {
            let pattern = regex::RegexBuilder::new(value)
                .size_limit(REGEX_SIZE)
                .build()
                .map_err(|e| format!("`{value}` is not a pattern: {e}"))?;
            Ok(tags.iter().filter(|t| pattern.is_match(t)).max().cloned())
        }
        other => Err(format!("unknown tracking mode `{other}`")),
    }
}

/// One watch, resolved now: the tag it follows and its digest.
async fn resolve(
    deps: &Deps,
    workspace: WorkspaceId,
    registry_id: &str,
    repository: &str,
    mode: &str,
    value: &str,
) -> Result<Option<(String, String)>, OneError> {
    let registry = deps.readers.open(workspace, registry_id).await?;
    let repository = within(registry.as_ref(), repository);
    let grant = registry.pull_grant(&repository, GRANT_TTL).await?;
    let tags = if mode == "tag" {
        Vec::new()
    } else {
        all_tags(registry.as_ref(), &grant, &repository).await?
    };
    let Some(tag) = pick(mode, value, &tags).map_err(OneError::invalid)? else {
        return Ok(None);
    };
    let reference = Reference::by_tag(registry.endpoint(), &repository, &tag)
        .map_err(|e| OneError::invalid(e.0))?;
    let resolved = registry.resolve(&grant, &reference).await?;
    Ok(Some((tag, resolved.digest.to_string())))
}

/// Resolves every due watch once; how many were asked of their registry.
pub(crate) async fn poll_due(deps: &Deps) -> Result<usize, OneError> {
    let rows = sqlx::query(
        "UPDATE p_sources.image_watches w
            SET next_poll_at = now() + make_interval(mins => w.interval_minutes)
          WHERE resource_id IN (
                SELECT resource_id FROM p_sources.image_watches
                 WHERE next_poll_at <= now() ORDER BY next_poll_at LIMIT $1
                 FOR UPDATE SKIP LOCKED)
         RETURNING resource_id, workspace_id, registry_id, repository, mode, value, last_digest",
    )
    .bind(BATCH)
    .fetch_all(&deps.pool)
    .await
    .map_err(pg)?;
    for row in &rows {
        let resource: String = row.try_get("resource_id").map_err(pg)?;
        let Ok(workspace) = row
            .try_get::<String, _>("workspace_id")
            .map_err(pg)?
            .parse::<WorkspaceId>()
        else {
            continue;
        };
        let resolved = resolve(
            deps,
            workspace,
            &row.try_get::<String, _>("registry_id").map_err(pg)?,
            &row.try_get::<String, _>("repository").map_err(pg)?,
            &row.try_get::<String, _>("mode").map_err(pg)?,
            &row.try_get::<String, _>("value").map_err(pg)?,
        )
        .await;
        let previous: Option<String> = row.try_get("last_digest").map_err(pg)?;
        record(deps, workspace, &resource, previous, resolved).await?;
    }
    Ok(rows.len())
}

/// Records what a poll found; a new digest after a known one is announced once.
async fn record(
    deps: &Deps,
    workspace: WorkspaceId,
    resource: &str,
    previous: Option<String>,
    resolved: Result<Option<(String, String)>, OneError>,
) -> Result<(), OneError> {
    let mut tx = deps.pool.begin().await.map_err(pg)?;
    match resolved {
        Ok(Some((tag, digest))) => {
            // Only this poll moves the digest: a concurrent one that saw it first wins.
            let moved = sqlx::query(
                "UPDATE p_sources.image_watches
                    SET last_tag = $2, last_digest = $3, last_error = NULL, updated_at = now()
                  WHERE resource_id = $1 AND last_digest IS NOT DISTINCT FROM $4",
            )
            .bind(resource)
            .bind(&tag)
            .bind(&digest)
            .bind(&previous)
            .execute(&mut *tx)
            .await
            .map_err(pg)?
            .rows_affected()
                > 0;
            if moved && previous.as_deref().is_some_and(|p| p != digest) {
                publish(
                    &mut tx,
                    workspace,
                    "source.image_updated",
                    json!({ "resource_id": resource, "kind": "image", "tag": tag,
                            "digest": digest, "previous_digest": previous, "at": rfc3339_now() }),
                )
                .await?;
            }
        }
        Ok(None) => {
            sqlx::query(
                "UPDATE p_sources.image_watches
                    SET last_error = 'no tag matches', updated_at = now()
                  WHERE resource_id = $1",
            )
            .bind(resource)
            .execute(&mut *tx)
            .await
            .map_err(pg)?;
        }
        Err(e) => {
            let message: String = e.to_string().chars().take(300).collect();
            sqlx::query(
                "UPDATE p_sources.image_watches SET last_error = $2, updated_at = now()
                  WHERE resource_id = $1",
            )
            .bind(resource)
            .bind(message)
            .execute(&mut *tx)
            .await
            .map_err(pg)?;
        }
    }
    tx.commit().await.map_err(pg)?;
    Ok(())
}

/// The schedule of `sources.image_poll`.
pub(crate) fn schedule() -> Schedule {
    Schedule {
        kind: POLL_JOB,
        every: EVERY,
        payload: Value::Null,
    }
}

/// The handler of `sources.image_poll`.
pub(crate) struct Poll(pub(crate) Deps);

#[async_trait]
impl JobHandler for Poll {
    fn kind(&self) -> &'static str {
        POLL_JOB
    }

    async fn run(&self, _payload: Value) -> JobOutcome {
        match poll_due(&self.0).await {
            Ok(_) => JobOutcome::Done,
            Err(e) => e.into(),
        }
    }
}

/// Consumer `sources.packages`: a published package makes the watches of that image due.
pub(crate) struct Packages(pub(crate) Deps);

#[async_trait]
impl EventConsumer for Packages {
    fn name(&self) -> &'static str {
        "sources.packages"
    }

    fn wants(&self, event_type: &str) -> bool {
        event_type == ever_one_vcs_api::PACKAGE_EVENT
    }

    async fn handle(&self, event: &Event) -> Result<(), OneError> {
        let (Some(owner), Some(package)) = (
            event.data.get("owner").and_then(Value::as_str),
            event.data.get("package").and_then(Value::as_str),
        ) else {
            return Ok(());
        };
        // GitHub's packages live at ghcr.io/<owner>/<package>.
        let name = format!("{owner}/{package}").to_lowercase();
        sqlx::query(
            "UPDATE p_sources.image_watches SET next_poll_at = now()
              WHERE lower(repository) = $1 OR lower(repository) = 'ghcr.io/' || $1",
        )
        .bind(&name)
        .execute(&self.0.pool)
        .await
        .map_err(pg)?;
        Ok(())
    }
}

fn sha256_hex(token: &str) -> String {
    hex::encode(sha2::Sha256::digest(token.as_bytes()))
}

/// What a registry hook's URL token starts with (spec 081): the assistant's scrubbing hides
/// it by its whole shape (`ever_one_secrets_api::redact`). Tokens issued before have no prefix
/// and keep working: a hook is found by the hash of the whole token.
const HOOK_PREFIX: &str = "orgh_";

/// A new registry hook token: [`HOOK_PREFIX`] and 32 random bytes.
fn new_hook_token() -> String {
    format!("{HOOK_PREFIX}{}", ever_one_auth::tokens::generate())
}

/// `sources.image_hook_create`: the plain URL a registry calls to make the resource's image
/// watch due, with a fresh 256-bit token (shown this once; a new one replaces the old).
pub(crate) async fn hook_create(
    deps: &Deps,
    actor: &Actor,
    resource: &str,
) -> Result<Value, OneError> {
    let token = new_hook_token();
    let done = sqlx::query(
        "UPDATE p_sources.image_watches SET hook_token_sha256 = $3, updated_at = now()
          WHERE resource_id = $1 AND workspace_id = $2",
    )
    .bind(resource)
    .bind(actor.workspace.to_string())
    .bind(sha256_hex(&token))
    .execute(&deps.pool)
    .await
    .map_err(pg)?;
    if done.rows_affected() == 0 {
        return Err(OneError::not_found(
            "a tracked image source for this resource",
        ));
    }
    let mut tx = deps.pool.begin().await.map_err(pg)?;
    crate::ops::audit(
        &mut tx,
        &actor.principal,
        actor.workspace,
        "sources.image_hook_create",
        resource,
        json!({}),
    )
    .await?;
    tx.commit().await.map_err(pg)?;
    Ok(json!({
        "resource": resource,
        "url": deps.public_url.join(&format!("/v1/hooks/registry/{token}")),
    }))
}

/// `POST /v1/hooks/registry/{token}`: the watch becomes due (nothing else is trusted).
async fn called(State(deps): State<Deps>, Path(token): Path<String>) -> (StatusCode, &'static str) {
    let marked = sqlx::query(
        "UPDATE p_sources.image_watches SET next_poll_at = now()
          WHERE hook_token_sha256 = $1",
    )
    .bind(sha256_hex(&token))
    .execute(&deps.pool)
    .await;
    match marked {
        Ok(done) if done.rows_affected() > 0 => (StatusCode::ACCEPTED, "queued"),
        Ok(_) => (StatusCode::NOT_FOUND, "unknown hook"),
        Err(error) => {
            tracing::warn!(%error, "sources: a registry webhook call failed");
            (StatusCode::INTERNAL_SERVER_ERROR, "not processed")
        }
    }
}

/// The registry webhook route, at the platform's hook path.
pub(crate) fn root_router(deps: Deps) -> axum::Router {
    axum::Router::new()
        .route("/v1/hooks/registry/{token}", axum::routing::post(called))
        .with_state(deps)
}

/// The watch of a resource, as `sources.check` shows it.
pub(crate) async fn view(deps: &Deps, workspace: WorkspaceId, resource: &str) -> Option<Value> {
    let row = sqlx::query(
        "SELECT registry_id, repository, mode, value, interval_minutes, last_tag, last_digest,
                last_error, next_poll_at, hook_token_sha256 IS NOT NULL AS hook
           FROM p_sources.image_watches WHERE resource_id = $1 AND workspace_id = $2",
    )
    .bind(resource)
    .bind(workspace.to_string())
    .fetch_optional(&deps.pool)
    .await
    .ok()??;
    let at: Option<time::OffsetDateTime> = row.try_get("next_poll_at").ok();
    Some(json!({
        "registry": row.try_get::<String, _>("registry_id").ok(),
        "repository": row.try_get::<String, _>("repository").ok(),
        "track": { "mode": row.try_get::<String, _>("mode").ok(),
                   "value": row.try_get::<String, _>("value").ok() },
        "interval_minutes": row.try_get::<i32, _>("interval_minutes").ok(),
        "tag": row.try_get::<Option<String>, _>("last_tag").ok().flatten(),
        "digest": row.try_get::<Option<String>, _>("last_digest").ok().flatten(),
        "error": row.try_get::<Option<String>, _>("last_error").ok().flatten(),
        "webhook": row.try_get::<bool, _>("hook").ok(),
        "next_poll_at": at.and_then(|t| t.format(&time::format_description::well_known::Rfc3339).ok()),
    }))
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::{pick, watched};

    /// Spec 081: a new registry hook token carries its prefix, and the assistant's scrubbing
    /// hides it by its whole shape, also inside the hook's URL.
    #[test]
    fn a_new_hook_token_is_scrubbed_by_its_shape() {
        use ever_one_secrets_api::redact::{KEY_LABEL, scrub_key_shapes};

        let token = super::new_hook_token();
        assert!(token.starts_with("orgh_"), "{token}");
        assert_eq!(
            scrub_key_shapes(&format!("https://one.example/v1/hooks/registry/{token}")),
            format!("https://one.example/v1/hooks/registry/{KEY_LABEL}")
        );
    }

    /// Decision 23 and A-H08-10: semver picks the highest match (a `v` prefix read too), a
    /// pattern the greatest match, a tag itself; a range or pattern that does not parse is said.
    #[test]
    fn tracking_picks_the_tag_to_follow() {
        let tags: Vec<String> = [
            "11.2.0",
            "11.3.1",
            "v11.4.0-beta.1",
            "12.0.0",
            "latest",
            "11.3.0",
        ]
        .iter()
        .map(|t| (*t).to_owned())
        .collect();
        assert_eq!(
            pick("semver", "^11.2", &tags).unwrap().as_deref(),
            Some("11.3.1")
        );
        assert_eq!(
            pick("semver", ">=12", &tags).unwrap().as_deref(),
            Some("12.0.0")
        );
        assert_eq!(pick("semver", "^13", &tags).unwrap(), None);
        assert_eq!(
            pick("regex", r"^11\.3\.\d+$", &tags).unwrap().as_deref(),
            Some("11.3.1")
        );
        assert_eq!(
            pick("tag", "latest", &[]).unwrap().as_deref(),
            Some("latest")
        );
        assert!(pick("semver", "not a range", &tags).is_err());
        assert!(pick("regex", "(", &tags).is_err());
    }

    /// Only an image source with a registry and `track` is watched.
    #[test]
    fn only_tracked_images_with_a_registry_are_watched() {
        let spec = |source: serde_json::Value| json!({ "source": source });
        let tracked = spec(
            json!({ "kind": "image", "registry": "reg_1", "repository": "acme/web",
                                   "track": { "mode": "semver", "value": "^1" } }),
        );
        let w = watched(&tracked).unwrap();
        assert_eq!((w.mode.as_str(), w.interval), ("semver", 5));
        assert!(
            watched(&spec(
                json!({ "kind": "image", "registry": "reg_1", "repository": "a",
                                       "tag": "1.0" })
            ))
            .is_none()
        );
        assert!(
            watched(&spec(json!({ "kind": "image", "repository": "nginx",
                                       "track": { "mode": "tag", "value": "latest" } })))
            .is_none()
        );
        assert!(watched(&spec(json!({ "kind": "git" }))).is_none());
    }
}
