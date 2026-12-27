//! Signing and verification (decisions 31 and 33), behind the build contract's
//! [`ImageSigners`](ever_one_build_api::ImageSigners) and
//! [`ImageVerifiers`](ever_one_build_api::ImageVerifiers) slots.
//!
//! - **Keys:** each workspace has one current ECDSA P-256 key in `p_registry.signing_keys`, made
//!   the first time something is signed; its private half (PKCS#8) is sealed under
//!   `registry:signing-key:<workspace>:<kid>`. A retired key still verifies what it signed.
//! - **Signing:** the cosign-compatible simple-signing payload names the image's digest; the
//!   signature artifact is pushed as a referrer of the image where the registry has the referrers
//!   API, else under the tag `sha256-<hex>.sig` (with the signatures already there kept). The
//!   signature is then read back and verified before the signer answers (spec 020's rule), and
//!   the digest is recorded as One's in `p_registry.images` with its signature.
//! - **Verification:** an image is signed when a signature found beside it (referrers, then the
//!   tag) names its digest and verifies with one of the workspace's keys.

use std::time::Duration;

use async_trait::async_trait;
use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use ever_one_build_api::{ImageSigner, ImageVerifier, Signed, Verification, VerifyPolicy};
use ever_one_core::{OneError, WorkspaceId};
use ever_one_crypto::ecdsa;
use ever_one_image_registry_api::artifact::signature;
use ever_one_image_registry_api::{
    Artifact, Digest, ImageRegistry, Reference, RegistryError, RegistryGrant,
};
use serde_json::{Value, json};
use sqlx::Row as _;

use crate::Deps;
use crate::push::by_host;
use crate::store::pg;

/// How long the grants signing and verification use live.
const GRANT_TTL: Duration = Duration::from_mins(5);
/// The most signature artifacts read for one image.
const ARTIFACTS_MAX: usize = 16;

/// The signer the plugin installs.
pub(crate) struct Signer(pub(crate) Deps);

/// The verifier the plugin installs.
pub(crate) struct Verifier(pub(crate) Deps);

/// The AAD a signing key's private half is sealed under (declared for `ever-one reseal`).
pub(crate) fn aad(workspace: &str, kid: &str) -> String {
    format!("registry:signing-key:{workspace}:{kid}")
}

/// A workspace's key that can sign.
struct Current {
    kid: String,
    pkcs8: Vec<u8>,
}

/// The workspace's current key, made (and sealed) when it has none.
async fn current(deps: &Deps, workspace: WorkspaceId) -> Result<Current, OneError> {
    let ws = workspace.to_string();
    let select = || {
        sqlx::query(
            "SELECT kid, private_key_sealed FROM p_registry.signing_keys
              WHERE workspace_id = $1 AND retired_at IS NULL",
        )
        .bind(&ws)
        .fetch_optional(&deps.pool)
    };
    let row = if let Some(row) = select().await.map_err(pg)? {
        row
    } else {
        let (pkcs8, public) = ecdsa::generate_p256().map_err(|e| internal(&e))?;
        let kid = ecdsa::kid_of(&public)
            .ok_or_else(|| OneError::Internal("signing: a key without an id".into()))?;
        let sealed = deps
            .sealer
            .seal(&pkcs8, &aad(&ws, &kid))
            .map_err(|e| internal(&e))?;
        // Two first builds at once: the partial unique index keeps one current key.
        sqlx::query(
            "INSERT INTO p_registry.signing_keys
               (workspace_id, kid, public_key_pem, private_key_sealed)
             VALUES ($1, $2, $3, $4)
             ON CONFLICT (workspace_id) WHERE retired_at IS NULL DO NOTHING",
        )
        .bind(&ws)
        .bind(&kid)
        .bind(&public)
        .bind(&sealed)
        .execute(&deps.pool)
        .await
        .map_err(pg)?;
        select()
            .await
            .map_err(pg)?
            .ok_or_else(|| OneError::Internal("signing: the new key is not stored".into()))?
    };
    let kid: String = row.try_get("kid").map_err(pg)?;
    let sealed: String = row.try_get("private_key_sealed").map_err(pg)?;
    let pkcs8 = deps.sealer.open(&sealed, &aad(&ws, &kid)).map_err(|_| {
        OneError::Internal(format!(
            "signing: key {kid} cannot be opened with this installation's keys"
        ))
    })?;
    Ok(Current { kid, pkcs8 })
}

/// Every key of the workspace (`kid`, PEM), retired ones included, newest first.
async fn keys(deps: &Deps, workspace: WorkspaceId) -> Result<Vec<(String, String)>, OneError> {
    let rows = sqlx::query(
        "SELECT kid, public_key_pem FROM p_registry.signing_keys
          WHERE workspace_id = $1 ORDER BY created_at DESC, kid",
    )
    .bind(workspace.to_string())
    .fetch_all(&deps.pool)
    .await
    .map_err(pg)?;
    rows.iter()
        .map(|r| {
            Ok((
                r.try_get("kid").map_err(pg)?,
                r.try_get("public_key_pem").map_err(pg)?,
            ))
        })
        .collect()
}

/// The workspace's published keys (`GET /v1/registry/keys/{workspace}`).
pub(crate) async fn published(deps: &Deps, workspace: WorkspaceId) -> Result<Value, OneError> {
    let rows = sqlx::query(
        "SELECT kid, public_key_pem, created_at, retired_at FROM p_registry.signing_keys
          WHERE workspace_id = $1 ORDER BY created_at DESC, kid",
    )
    .bind(workspace.to_string())
    .fetch_all(&deps.pool)
    .await
    .map_err(pg)?;
    let rfc3339 = |t: Option<time::OffsetDateTime>| {
        t.and_then(|t| {
            t.format(&time::format_description::well_known::Rfc3339)
                .ok()
        })
    };
    let keys = rows
        .iter()
        .map(|r| {
            Ok(json!({
                "kid": r.try_get::<String, _>("kid").map_err(pg)?,
                "algorithm": "ecdsa-p256-sha256",
                "public_key_pem": r.try_get::<String, _>("public_key_pem").map_err(pg)?,
                "created_at": rfc3339(r.try_get("created_at").map_err(pg)?),
                "retired_at": rfc3339(r.try_get("retired_at").map_err(pg)?),
            }))
        })
        .collect::<Result<Vec<_>, OneError>>()?;
    Ok(json!({ "workspace": workspace.to_string(), "keys": keys }))
}

fn internal(e: &ever_one_crypto::CryptoError) -> OneError {
    OneError::Internal(format!("signing: {e}"))
}

/// The signature artifacts beside `digest`: its referrers of the signature type where the
/// registry lists referrers, then the artifact under the fallback tag. At most
/// [`ARTIFACTS_MAX`].
async fn found(
    registry: &dyn ImageRegistry,
    grant: &RegistryGrant,
    repository: &str,
    digest: &Digest,
) -> Result<Vec<(Digest, Artifact)>, RegistryError> {
    let mut digests = Vec::new();
    if registry.capabilities().referrers {
        match registry.referrers(grant, repository, digest).await {
            Ok(referrers) => digests.extend(
                referrers
                    .into_iter()
                    .filter(|r| r.artifact_type == signature::ARTIFACT_TYPE)
                    .map(|r| r.digest),
            ),
            Err(RegistryError::NotFound(_) | RegistryError::Unsupported(_)) => {}
            Err(e) => return Err(e),
        }
    }
    let tag = Reference::by_tag(registry.endpoint(), repository, &signature::tag(digest))
        .map_err(|e| RegistryError::Invalid(e.to_string()))?;
    match registry.resolve(grant, &tag).await {
        Ok(resolved) if !digests.contains(&resolved.digest) => digests.push(resolved.digest),
        Ok(_) | Err(RegistryError::NotFound(_)) => {}
        Err(e) => return Err(e),
    }
    let mut out = Vec::new();
    for d in digests.into_iter().take(ARTIFACTS_MAX) {
        match registry.fetch_artifact(grant, repository, &d).await {
            Ok(artifact) => out.push((d, artifact)),
            Err(RegistryError::NotFound(_)) => {}
            Err(e) => return Err(e),
        }
    }
    Ok(out)
}

/// The first artifact holding a signature of `digest` that verifies with one of `keys`: its
/// digest and the key's id.
fn verified(
    artifacts: &[(Digest, Artifact)],
    digest: &Digest,
    keys: &[(String, String)],
) -> Option<(Digest, String)> {
    let want = digest.to_string();
    artifacts.iter().find_map(|(at, artifact)| {
        signature::signatures(artifact)
            .into_iter()
            .filter(|(payload, _)| signature::signed_digest(payload).as_deref() == Some(&want))
            .find_map(|(payload, sig)| {
                let sig = STANDARD.decode(sig).ok()?;
                keys.iter()
                    .find(|(_, pem)| ecdsa::verify_p256(pem, payload, &sig))
                    .map(|(kid, _)| (at.clone(), kid.clone()))
            })
    })
}

fn pinned(image: &Reference) -> Result<&Digest, OneError> {
    image.digest().ok_or_else(|| {
        OneError::invalid(format!(
            "{}: an image is signed and verified by digest",
            image.name()
        ))
    })
}

#[async_trait]
impl ImageSigner for Signer {
    async fn sign(
        &self,
        workspace: WorkspaceId,
        image: &Reference,
        build: &str,
    ) -> Result<Signed, OneError> {
        let deps = &self.0;
        let digest = pinned(image)?;
        let host = image.registry();
        let repository = image.repository();
        let (registry_id, registry) = by_host(deps, workspace, host).await?.ok_or_else(|| {
            OneError::NotConfigured(format!(
                "signing: this workspace has no registry at {host} to sign {} in",
                image.name()
            ))
        })?;
        let grant = registry
            .push_grant(repository, GRANT_TTL)
            .await
            .map_err(OneError::from)?;
        let key = current(deps, workspace).await?;
        let mine = keys(deps, workspace)
            .await?
            .into_iter()
            .filter(|(kid, _)| *kid == key.kid)
            .collect::<Vec<_>>();
        let before = found(&*registry, &grant, repository, digest)
            .await
            .map_err(OneError::from)?;
        if verified(&before, digest, &mine).is_none() {
            let payload = signature::payload(&format!("{host}/{repository}"), digest);
            let sig =
                STANDARD.encode(ecdsa::sign_p256(&key.pkcs8, &payload).map_err(|e| internal(&e))?);
            let layer = signature::layer(payload, &sig);
            let pushed = if registry.capabilities().referrers {
                registry
                    .push_artifact(
                        &grant,
                        repository,
                        &signature::artifact(digest, vec![layer]),
                        None,
                    )
                    .await
            } else {
                // The fallback tag holds every signature of the digest: keep the ones there.
                let tag = signature::tag(digest);
                let mut layers: Vec<_> = before
                    .iter()
                    .flat_map(|(_, a)| a.layers.iter().cloned())
                    .collect();
                layers.push(layer);
                registry
                    .push_artifact(
                        &grant,
                        repository,
                        &signature::artifact(digest, layers),
                        Some(&tag),
                    )
                    .await
            };
            pushed.map_err(|e| match e {
                RegistryError::Unsupported(what) => OneError::NotConfigured(format!(
                    "signing: the registry at {host} cannot store signatures ({what})"
                )),
                other => OneError::from(other),
            })?;
        }
        // Read back and verified before the build is recorded (spec 020's rule).
        let after = found(&*registry, &grant, repository, digest)
            .await
            .map_err(OneError::from)?;
        let (at, kid) = verified(&after, digest, &mine).ok_or_else(|| {
            OneError::Internal(format!(
                "signing: the signature of {} did not read back from {host}",
                image.name()
            ))
        })?;
        let reference = format!("{host}/{repository}@{at}");
        sqlx::query(
            "INSERT INTO p_registry.images (registry_id, repository, digest, build_id, signature_ref)
             VALUES ($1, $2, $3, $4, $5)
             ON CONFLICT (registry_id, repository, digest)
             DO UPDATE SET signature_ref = EXCLUDED.signature_ref,
                           build_id = COALESCE(p_registry.images.build_id, EXCLUDED.build_id)",
        )
        .bind(&registry_id)
        .bind(repository)
        .bind(digest.to_string())
        .bind(build)
        .bind(&reference)
        .execute(&deps.pool)
        .await
        .map_err(pg)?;
        Ok(Signed {
            kid,
            signature: reference,
        })
    }
}

/// Why an image is refused, naming the three ways to pass (decision 33).
fn refusal(image: &Reference) -> String {
    format!(
        "unsigned: {} is not signed by this workspace's key, by a trusted signer, or pinned in a \
         verified catalogue bundle; build it with One (it is signed), add its signer to the \
         trusted signers, or install it from the catalogue",
        image.name()
    )
}

#[async_trait]
impl ImageVerifier for Verifier {
    async fn verify(
        &self,
        workspace: WorkspaceId,
        image: &Reference,
        policy: &VerifyPolicy,
    ) -> Result<Verification, OneError> {
        let deps = &self.0;
        let digest = pinned(image)?;
        let keys = keys(deps, workspace).await?;
        let unsigned = || {
            if policy.require_signed {
                Verification::Refused {
                    reason: refusal(image),
                }
            } else {
                Verification::Unsigned
            }
        };
        if keys.is_empty() {
            return Ok(unsigned());
        }
        let Some((_, registry)) = by_host(deps, workspace, image.registry()).await? else {
            return Ok(unsigned());
        };
        let grant = registry
            .pull_grant(image.repository(), GRANT_TTL)
            .await
            .map_err(OneError::from)?;
        let artifacts = found(&*registry, &grant, image.repository(), digest)
            .await
            .map_err(OneError::from)?;
        Ok(match verified(&artifacts, digest, &keys) {
            Some((_, kid)) => Verification::Verified { kid },
            None => unsigned(),
        })
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use super::*;

    #[test]
    fn a_signature_verifies_only_for_its_digest_and_key() {
        let (pkcs8, public) = ecdsa::generate_p256().unwrap();
        let (_, other) = ecdsa::generate_p256().unwrap();
        let digest = Digest::sha256_of(b"image");
        let swapped = Digest::sha256_of(b"swapped");
        let payload = signature::payload("registry.test/ws/web", &digest);
        let sig = STANDARD.encode(ecdsa::sign_p256(&pkcs8, &payload).unwrap());
        let at = Digest::sha256_of(b"sig");
        let good = vec![(
            at.clone(),
            signature::artifact(&digest, vec![signature::layer(payload.clone(), &sig)]),
        )];
        let keys = vec![("k1".to_owned(), public)];
        assert_eq!(
            verified(&good, &digest, &keys),
            Some((at.clone(), "k1".into()))
        );
        // Copied beside another image: the payload names the first digest.
        assert_eq!(verified(&good, &swapped, &keys), None);
        // Another key.
        assert_eq!(verified(&good, &digest, &[("k2".into(), other)]), None);
        // The payload rewritten to name the swapped image, the signature kept.
        let rewritten = vec![(
            at,
            Artifact {
                layers: vec![signature::layer(
                    signature::payload("registry.test/ws/web", &swapped),
                    &sig,
                )],
                subject: Some(swapped.clone()),
                artifact_type: signature::ARTIFACT_TYPE.into(),
                annotations: BTreeMap::new(),
            },
        )];
        assert_eq!(verified(&rewritten, &swapped, &keys), None);
        assert!(refusal(&"registry.test/ws/web@sha256:0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef".parse().unwrap()).contains("trusted signers"));
    }
}
