//! Deploy hooks (spec 031 / H10 decision 7): a URL a CI job or another tool calls to deploy a
//! project's resources.
//!
//! **No secret ever travels in the URL.** `POST /v1/hooks/deploy/{hook}` names the hook only; the
//! caller proves itself with `Authorization: Bearer odh_…` (a 256-bit token shown once and kept as
//! its SHA-256) or with `X-Ever-Timestamp` and `X-Ever-Signature-256: sha256=<HMAC(secret,
//! timestamp + "." + body)>`, five minutes either way. A query string is never read. A hook takes
//! the JSON parameters it allows (`ref`, `commit`, `image`, `preview_ref`, `cancel_previous`); an
//! image must be of the resource's own repository. 30 calls a minute per hook; 10 failed proofs a
//! minute from one address block it for 15 minutes (`429`). A revoked or unknown hook answers
//! `404`. Rotating replaces the token and the secret at once.

use ever_one_auth::tokens::{constant_time_eq, generate};
use ever_one_core::{OneError, WorkspaceId};
use ever_one_crypto::sigv4::sha256_hex;
use ever_one_deploy_api::pipeline::{DeployOptions, DeployOrder, DeploySource, DeployTrigger};
use serde::Deserialize;
use serde_json::{Value, json};
use sqlx::Row;
use time::OffsetDateTime;

use crate::store::pg;
use crate::{Actor, Deps, audit, pipelines};

/// What a hook's token starts with.
pub(crate) const PREFIX: &str = "odh_";
/// What a hook's signing secret starts with (spec 081): the assistant's scrubbing hides it
/// by its whole shape (`ever_one_secrets_api::redact`). Secrets issued before have no prefix and
/// keep working: a signature is checked with the whole secret, whatever its form.
pub(crate) const SECRET_PREFIX: &str = "odhs_";

/// A new signing secret: [`SECRET_PREFIX`] and 32 random bytes.
fn new_secret() -> String {
    format!("{SECRET_PREFIX}{}", generate())
}
/// The parameters a hook may allow.
pub(crate) const PARAMS: [&str; 5] = ["ref", "commit", "image", "preview_ref", "cancel_previous"];
/// Calls a minute per hook.
const CALLS_PER_MINUTE: i32 = 30;
/// Failed proofs a minute from one address before it is blocked.
const FAILURES_PER_MINUTE: i32 = 10;
/// How long a blocked address waits.
const BLOCK: time::Duration = time::Duration::minutes(15);
/// How far a signed call's timestamp may be from now.
const REPLAY_WINDOW: i64 = 300;

/// The data a hook's secret is sealed under; `{id}` is the hook's id (the re-seal sweep reads it).
pub(crate) const AAD: &str = "deployments.hook:{id}";

fn aad(id: &str) -> String {
    AAD.replace("{id}", id)
}

/// A new hook (decision 7).
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct CreateHook {
    pub(crate) project: String,
    pub(crate) label: String,
    /// These resources (`res_…`) …
    #[serde(default)]
    pub(crate) resources: Option<Vec<String>>,
    /// … or every placed resource of this environment (`env_…`).
    #[serde(default)]
    pub(crate) environment: Option<String>,
    /// The parameters a call may pass (`ref`, `commit`, `image` by default).
    #[serde(default)]
    pub(crate) allowed_params: Option<Vec<String>>,
}

fn sealer(deps: &Deps) -> Result<&ever_one_crypto::Sealer, OneError> {
    deps.sealer
        .as_deref()
        .ok_or_else(|| OneError::NotConfigured("no sealer: deploy hooks need one".into()))
}

/// Creates a hook; its token and secret are in the answer, once.
pub(crate) async fn create(
    deps: &Deps,
    actor: &Actor,
    input: CreateHook,
) -> Result<Value, OneError> {
    let project = deps
        .projects
        .resolve(actor.workspace, &input.project)
        .await?;
    let label = input.label.trim().to_owned();
    if label.is_empty() || label.chars().count() > 100 {
        return Err(OneError::invalid("a hook's label is 1 to 100 characters"));
    }
    let selector = match (&input.resources, &input.environment) {
        (Some(ids), None) if !ids.is_empty() && ids.len() <= 50 => {
            for id in ids {
                let r = deps
                    .specs
                    .get(id)
                    .await?
                    .filter(|r| r.workspace == actor.workspace && !r.deleted)
                    .ok_or_else(|| OneError::not_found(format!("resource {id}")))?;
                if r.project_id != project.id {
                    return Err(OneError::invalid(format!(
                        "the resource {id} is not in this project"
                    )));
                }
            }
            json!({ "resource_ids": ids })
        }
        (None, Some(env)) => {
            let e = deps
                .catalog
                .environment(actor.workspace, env)
                .await?
                .ok_or_else(|| OneError::not_found("environment"))?;
            if e.project_id != project.id {
                return Err(OneError::invalid("the environment is not in this project"));
            }
            json!({ "environment_id": e.id })
        }
        _ => {
            return Err(OneError::invalid(
                "name the hook's `resources` (1 to 50) or its `environment`, not both",
            ));
        }
    };
    let allowed = input
        .allowed_params
        .unwrap_or_else(|| vec!["ref".into(), "commit".into(), "image".into()]);
    if let Some(bad) = allowed.iter().find(|p| !PARAMS.contains(&p.as_str())) {
        return Err(OneError::invalid(format!(
            "`{bad}` is not a hook parameter ({})",
            PARAMS.join(", ")
        )));
    }
    let id = ever_one_resources_api::ids::new_id("dhk");
    let token = format!("{PREFIX}{}", generate());
    let secret = new_secret();
    let sealed = sealer(deps)?
        .seal_str(&secret, &aad(&id))
        .map_err(OneError::internal)?;
    let mut tx = deps.pool.begin().await.map_err(pg)?;
    sqlx::query(
        "INSERT INTO p_deployments.hooks
            (id, workspace_id, project_id, label, token_hash, secret_sealed, selector,
             allowed_params, created_by)
         VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9)",
    )
    .bind(&id)
    .bind(actor.workspace.to_string())
    .bind(&project.id)
    .bind(&label)
    .bind(sha256_hex(token.as_bytes()))
    .bind(&sealed)
    .bind(&selector)
    .bind(&allowed)
    .bind(
        actor
            .principal
            .account()
            .map(|a| a.to_string())
            .unwrap_or_default(),
    )
    .execute(&mut *tx)
    .await
    .map_err(pg)?;
    audit(
        &mut tx,
        &actor.principal,
        actor.workspace,
        "deployment.hook_created",
        &format!("hook:{id}"),
        json!({ "project": project.id, "selector": selector, "allowed_params": allowed }),
    )
    .await?;
    tx.commit().await.map_err(pg)?;
    Ok(json!({
        "id": id, "label": label, "project_id": project.id, "selector": selector,
        "allowed_params": allowed, "url": deps.public_url.join(&format!("/v1/hooks/deploy/{id}")),
        // Shown once: kept as its hash and sealed from here on.
        "token": token, "secret": secret,
    }))
}

/// A project's hooks, never their token or secret.
pub(crate) async fn list(deps: &Deps, actor: &Actor, project: &str) -> Result<Value, OneError> {
    let project = deps.projects.resolve(actor.workspace, project).await?;
    let rows = sqlx::query(
        "SELECT id, label, selector, allowed_params, created_by, created_at, last_used_at,
                revoked_at
           FROM p_deployments.hooks WHERE workspace_id = $1 AND project_id = $2
          ORDER BY created_at, id",
    )
    .bind(actor.workspace.to_string())
    .bind(&project.id)
    .fetch_all(&deps.pool)
    .await
    .map_err(pg)?;
    let ts = |r: &sqlx::postgres::PgRow, c: &str| -> Result<Value, OneError> {
        let t: Option<OffsetDateTime> = r.try_get(c).map_err(pg)?;
        Ok(json!(t.and_then(|t| {
            t.format(&time::format_description::well_known::Rfc3339)
                .ok()
        })))
    };
    let mut out = Vec::new();
    for r in &rows {
        let id: String = r.try_get("id").map_err(pg)?;
        out.push(json!({
            "id": id,
            "label": r.try_get::<String, _>("label").map_err(pg)?,
            "selector": r.try_get::<Value, _>("selector").map_err(pg)?,
            "allowed_params": r.try_get::<Vec<String>, _>("allowed_params").map_err(pg)?,
            "url": deps.public_url.join(&format!("/v1/hooks/deploy/{id}")),
            "created_at": ts(r, "created_at")?,
            "last_used_at": ts(r, "last_used_at")?,
            "revoked_at": ts(r, "revoked_at")?,
        }));
    }
    Ok(json!(out))
}

/// Revokes a hook: it answers `404` at once.
pub(crate) async fn revoke(deps: &Deps, actor: &Actor, id: &str) -> Result<Value, OneError> {
    let mut tx = deps.pool.begin().await.map_err(pg)?;
    let n = sqlx::query(
        "UPDATE p_deployments.hooks SET revoked_at = now()
          WHERE id = $1 AND workspace_id = $2 AND revoked_at IS NULL",
    )
    .bind(id)
    .bind(actor.workspace.to_string())
    .execute(&mut *tx)
    .await
    .map_err(pg)?
    .rows_affected();
    if n == 0 {
        return Err(OneError::not_found("hook"));
    }
    audit(
        &mut tx,
        &actor.principal,
        actor.workspace,
        "deployment.hook_revoked",
        &format!("hook:{id}"),
        json!({}),
    )
    .await?;
    tx.commit().await.map_err(pg)?;
    Ok(json!({ "id": id, "revoked": true }))
}

/// Rotates a hook: a new token and secret, the old ones refused at once.
pub(crate) async fn rotate(deps: &Deps, actor: &Actor, id: &str) -> Result<Value, OneError> {
    let token = format!("{PREFIX}{}", generate());
    let secret = new_secret();
    let sealed = sealer(deps)?
        .seal_str(&secret, &aad(id))
        .map_err(OneError::internal)?;
    let mut tx = deps.pool.begin().await.map_err(pg)?;
    let n = sqlx::query(
        "UPDATE p_deployments.hooks SET token_hash = $3, secret_sealed = $4
          WHERE id = $1 AND workspace_id = $2 AND revoked_at IS NULL",
    )
    .bind(id)
    .bind(actor.workspace.to_string())
    .bind(sha256_hex(token.as_bytes()))
    .bind(&sealed)
    .execute(&mut *tx)
    .await
    .map_err(pg)?
    .rows_affected();
    if n == 0 {
        return Err(OneError::not_found("hook"));
    }
    audit(
        &mut tx,
        &actor.principal,
        actor.workspace,
        "deployment.hook_rotated",
        &format!("hook:{id}"),
        json!({}),
    )
    .await?;
    tx.commit().await.map_err(pg)?;
    Ok(json!({ "id": id, "token": token, "secret": secret }))
}

/// How a call proves itself.
#[derive(Debug, Default)]
pub(crate) struct Proof {
    pub(crate) bearer: Option<String>,
    pub(crate) timestamp: Option<String>,
    pub(crate) signature: Option<String>,
}

/// What a call answers.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Called {
    /// `202`: the deployments it started.
    Started(Value),
    /// `400`: the body or a parameter.
    Invalid(String),
    /// `401`: the proof did not hold.
    Unauthorized,
    /// `404`: no such hook, or revoked.
    Gone,
    /// `429`: too many calls, or the address is blocked.
    TooMany,
}

/// Whether `proof` holds for the hook's token hash and secret, over `body`.
pub(crate) fn verified(
    proof: &Proof,
    token_hash: &str,
    secret: Option<&str>,
    body: &[u8],
    now: i64,
) -> bool {
    if let Some(token) = &proof.bearer {
        return token.starts_with(PREFIX)
            && constant_time_eq(&sha256_hex(token.as_bytes()), token_hash);
    }
    let (Some(ts), Some(sig), Some(secret)) = (&proof.timestamp, &proof.signature, secret) else {
        return false;
    };
    let Ok(at) = ts.parse::<i64>() else {
        return false;
    };
    if (now - at).abs() > REPLAY_WINDOW {
        return false;
    }
    let mut signed = ts.as_bytes().to_vec();
    signed.push(b'.');
    signed.extend_from_slice(body);
    ever_one_crypto::hmac_sha256_verify(secret.as_bytes(), &signed, sig)
}

/// Counts a failed proof from `addr` (its hash): the tenth in a minute blocks it for 15 minutes.
async fn failed_from(deps: &Deps, addr: &str) -> Result<(), OneError> {
    sqlx::query(
        "INSERT INTO p_deployments.hook_failures (addr_hash, count, since) VALUES ($1, 1, now())
         ON CONFLICT (addr_hash) DO UPDATE SET
           count = CASE WHEN p_deployments.hook_failures.since < now() - interval '1 minute'
                        THEN 1 ELSE p_deployments.hook_failures.count + 1 END,
           since = CASE WHEN p_deployments.hook_failures.since < now() - interval '1 minute'
                        THEN now() ELSE p_deployments.hook_failures.since END,
           blocked_until = CASE
             WHEN p_deployments.hook_failures.since >= now() - interval '1 minute'
              AND p_deployments.hook_failures.count + 1 >= $2
             THEN now() + make_interval(mins => $3) ELSE p_deployments.hook_failures.blocked_until END",
    )
    .bind(sha256_hex(addr.as_bytes()))
    .bind(FAILURES_PER_MINUTE)
    .bind(i32::try_from(BLOCK.whole_minutes()).unwrap_or(15))
    .execute(&deps.pool)
    .await
    .map_err(pg)?;
    Ok(())
}

/// One call to a hook (decision 7).
pub(crate) async fn called(
    deps: &Deps,
    hook_id: &str,
    addr: &str,
    proof: &Proof,
    body: &[u8],
) -> Result<Called, OneError> {
    let blocked: bool = sqlx::query_scalar(
        "SELECT EXISTS (SELECT 1 FROM p_deployments.hook_failures
                         WHERE addr_hash = $1 AND blocked_until > now())",
    )
    .bind(sha256_hex(addr.as_bytes()))
    .fetch_one(&deps.pool)
    .await
    .map_err(pg)?;
    if blocked {
        return Ok(Called::TooMany);
    }
    let row = sqlx::query(
        "SELECT workspace_id, project_id, token_hash, secret_sealed, selector, allowed_params
           FROM p_deployments.hooks WHERE id = $1 AND revoked_at IS NULL",
    )
    .bind(hook_id)
    .fetch_optional(&deps.pool)
    .await
    .map_err(pg)?;
    let Some(row) = row else {
        failed_from(deps, addr).await?;
        return Ok(Called::Gone);
    };
    let token_hash: String = row.try_get("token_hash").map_err(pg)?;
    let sealed: String = row.try_get("secret_sealed").map_err(pg)?;
    let secret = deps
        .sealer
        .as_deref()
        .and_then(|s| s.open_str(&sealed, &aad(hook_id)).ok());
    let now = OffsetDateTime::now_utc().unix_timestamp();
    if !verified(proof, &token_hash, secret.as_deref(), body, now) {
        failed_from(deps, addr).await?;
        return Ok(Called::Unauthorized);
    }
    // 30 calls a minute per hook.
    let within: bool = sqlx::query_scalar(
        "UPDATE p_deployments.hooks SET
            calls = CASE WHEN calls_since IS NULL OR calls_since < now() - interval '1 minute'
                         THEN 1 ELSE calls + 1 END,
            calls_since = CASE WHEN calls_since IS NULL OR calls_since < now() - interval '1 minute'
                               THEN now() ELSE calls_since END,
            last_used_at = now()
          WHERE id = $1 RETURNING calls <= $2",
    )
    .bind(hook_id)
    .bind(CALLS_PER_MINUTE)
    .fetch_one(&deps.pool)
    .await
    .map_err(pg)?;
    if !within {
        return Ok(Called::TooMany);
    }
    let params: Value = if body.is_empty() {
        json!({})
    } else {
        match serde_json::from_slice(body) {
            Ok(v @ Value::Object(_)) => v,
            _ => return Ok(Called::Invalid("the body is a JSON object".into())),
        }
    };
    let allowed: Vec<String> = row.try_get("allowed_params").map_err(pg)?;
    if let Some(bad) = params
        .as_object()
        .into_iter()
        .flatten()
        .map(|(k, _)| k)
        .find(|k| !allowed.contains(k))
    {
        return Ok(Called::Invalid(format!("this hook does not take `{bad}`")));
    }
    let workspace: WorkspaceId = row
        .try_get::<String, _>("workspace_id")
        .map_err(pg)?
        .parse()
        .map_err(|_| OneError::internal("bad workspace id"))?;
    let selector: Value = row.try_get("selector").map_err(pg)?;
    deploy(deps, workspace, hook_id, &selector, &params).await
}

/// The deployments one verified call starts: one per resource of the hook.
async fn deploy(
    deps: &Deps,
    workspace: WorkspaceId,
    hook_id: &str,
    selector: &Value,
    params: &Value,
) -> Result<Called, OneError> {
    let targets = targets_of(deps, workspace, selector).await?;
    let text = |k: &str| params.get(k).and_then(Value::as_str).map(str::to_owned);
    let mut started = Vec::new();
    for resource in targets {
        let source = match (text("commit"), text("image")) {
            (Some(sha), None) => DeploySource::Commit { sha },
            (None, Some(reference)) => {
                if !own_repository(deps, &resource, &reference).await? {
                    return Ok(Called::Invalid(
                        "the image is not of the resource's own repository".into(),
                    ));
                }
                DeploySource::Image { reference }
            }
            (None, None) => DeploySource::Head,
            (Some(_), Some(_)) => {
                return Ok(Called::Invalid("name `commit` or `image`, not both".into()));
            }
        };
        let order = DeployOrder {
            workspace,
            resource: resource.clone(),
            trigger: DeployTrigger::Hook,
            trigger_detail: json!({ "hook": hook_id, "ref": text("ref"),
                                    "cancel_previous": text("cancel_previous") }),
            source,
            actor: None,
            options: DeployOptions {
                preview_ref: text("preview_ref"),
                ..DeployOptions::default()
            },
            key: None,
        };
        match pipelines::start(deps, order, "hook").await {
            Ok(r) => started.push(json!({ "resource": resource, "deployment": r.deployment })),
            Err(OneError::NotFound(_) | OneError::Conflict(_)) => {}
            Err(e) => return Err(e),
        }
    }
    Ok(Called::Started(json!({ "deployments": started })))
}

/// The resources a hook deploys: the ones it names, or its environment's placed ones.
async fn targets_of(
    deps: &Deps,
    workspace: WorkspaceId,
    selector: &Value,
) -> Result<Vec<String>, OneError> {
    if let Some(ids) = selector.get("resource_ids").and_then(Value::as_array) {
        return Ok(ids
            .iter()
            .filter_map(Value::as_str)
            .map(str::to_owned)
            .collect());
    }
    let Some(env) = selector.get("environment_id").and_then(Value::as_str) else {
        return Ok(Vec::new());
    };
    let mut out = Vec::new();
    for r in deps
        .catalog
        .resources(
            workspace,
            ever_one_resources_api::slots::CatalogScope::Environment(env.to_owned()),
        )
        .await?
    {
        if deps
            .specs
            .get(&r.id)
            .await?
            .is_some_and(|s| s.placement.is_some() && !s.deleted)
        {
            out.push(r.id);
        }
    }
    Ok(out)
}

/// Whether `reference` is an image of the resource's own repository (its spec's image, or its
/// image source's repository).
async fn own_repository(deps: &Deps, resource: &str, reference: &str) -> Result<bool, OneError> {
    let Some(r) = deps.specs.get(resource).await? else {
        return Ok(false);
    };
    let repository = |image: &str| {
        let name = image.split('@').next().unwrap_or(image);
        // `registry/repo:tag` → `registry/repo` (a port's colon comes before the last slash).
        match name.rsplit_once(':') {
            Some((repo, tag)) if !tag.contains('/') => repo.to_owned(),
            _ => name.to_owned(),
        }
    };
    let own = r
        .spec
        .get("image")
        .and_then(Value::as_str)
        .map(repository)
        .or_else(|| {
            r.spec
                .get("source")
                .and_then(|s| s.get("repository"))
                .and_then(Value::as_str)
                .map(str::to_owned)
        });
    Ok(own.is_some_and(|own| own == repository(reference)))
}

#[cfg(test)]
mod tests {
    use super::{PREFIX, Proof, verified};
    use ever_one_crypto::sigv4::sha256_hex;

    fn sign(secret: &str, ts: &str, body: &[u8]) -> String {
        let mut signed = ts.as_bytes().to_vec();
        signed.push(b'.');
        signed.extend_from_slice(body);
        format!(
            "sha256={}",
            ever_one_crypto::hmac_sha256_hex(secret.as_bytes(), &signed)
        )
    }

    /// A new signing secret carries its prefix, and the assistant's scrubbing hides it by its whole
    /// shape. Control: a secret issued before (no prefix) still proves a call.
    #[test]
    fn a_new_signing_secret_is_scrubbed_by_its_shape_and_an_old_one_still_signs() {
        use ever_one_secrets_api::redact::{KEY_LABEL, scrub_key_shapes};

        let secret = super::new_secret();
        assert!(secret.starts_with("odhs_"), "{secret}");
        assert_eq!(
            scrub_key_shapes(&format!("my secret: {secret}.")),
            format!("my secret: {KEY_LABEL}.")
        );
        let old = ever_one_auth::tokens::generate();
        let body = br#"{"commit":"abc"}"#;
        let proof = Proof {
            timestamp: Some("100".into()),
            signature: Some(sign(&old, "100", body)),
            ..Proof::default()
        };
        assert!(verified(&proof, "no-token", Some(&old), body, 100));
    }

    #[test]
    fn a_token_or_a_fresh_signature_proves_a_call() {
        let token = format!("{PREFIX}abc");
        let hash = sha256_hex(token.as_bytes());
        let body = br#"{"commit":"abc"}"#;
        let bearer = Proof {
            bearer: Some(token.clone()),
            ..Proof::default()
        };
        assert!(verified(&bearer, &hash, None, body, 0));
        let wrong = Proof {
            bearer: Some(format!("{PREFIX}abd")),
            ..Proof::default()
        };
        assert!(!verified(&wrong, &hash, None, body, 0));
        let now = 1_800_000_000_i64;
        let signed = |ts: i64, b: &[u8]| Proof {
            timestamp: Some(ts.to_string()),
            signature: Some(sign("s3cret", &ts.to_string(), b)),
            ..Proof::default()
        };
        assert!(verified(
            &signed(now, body),
            &hash,
            Some("s3cret"),
            body,
            now
        ));
        assert!(
            !verified(&signed(now - 301, body), &hash, Some("s3cret"), body, now),
            "outside the replay window"
        );
        assert!(
            !verified(
                &signed(now, body),
                &hash,
                Some("s3cret"),
                br#"{"commit":"abd"}"#,
                now
            ),
            "a changed body"
        );
    }
}
