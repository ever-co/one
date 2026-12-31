//! Reopen the two immutable OCI objects retained by a workspace release.
//! This is an internal read for an already authorized controller. The
//! workspace and references must come from the release owner.
use super::{Source, pull};
use crate::{Authenticated, publisher_digest, verify};
use ever_one_core::{OneError, WorkspaceId};
use ever_one_deploy_api::{pipeline::AppSigners, workload::valid_digest};
use ever_one_image_registry_api::{Reference, RegistryReaders, RepoScope};
use std::{collections::BTreeSet, time::Duration};
use time::OffsetDateTime;

/// The exact package and independently selected signer, recorded before
/// the first effect. A retry never follows a mutable tag or referrers list.
#[derive(Clone, Copy)]
pub struct WorkspaceRelease<'a> {
    /// Owner of the release and the registry connection.
    pub workspace: WorkspaceId,
    /// Repository and explicit release tag.
    pub source: &'a Source,
    /// Fully qualified S6 artifact digest.
    pub package: &'a str,
    /// Fully qualified signature artifact digest in the same repository.
    pub signature: &'a str,
    /// SHA-256 of the publisher's public key.
    pub publisher: &'a str,
    /// SHA-256 of the original signed attachment.
    pub attachment: &'a str,
    /// SHA-256 of the signed document.
    pub document: &'a str,
}

fn refused() -> OneError {
    OneError::forbidden("the retained App package could not be authenticated")
}

fn reference(raw: &str) -> Result<Reference, OneError> {
    let parsed: Reference = raw.parse().map_err(|_| refused())?;
    if raw.len() > 512
        || parsed.tag().is_some()
        || parsed.to_string() != raw
        || !parsed
            .digest()
            .is_some_and(|d| valid_digest(&d.to_string()))
    {
        return Err(refused());
    }
    Ok(parsed)
}

impl WorkspaceRelease<'_> {
    /// Verify through current workspace slots, without reading a local file,
    /// consulting a catalog or accepting a caller-provided credential or key.
    /// Callers must still prove ownership, operator consent and the live lease.
    ///
    /// # Errors
    /// Missing workspace registry, invalid pins or a stale publisher approval.
    pub async fn restore(
        &self,
        registries: &RegistryReaders,
        signers: &AppSigners,
    ) -> Result<Authenticated, OneError> {
        let package = reference(self.package)?;
        let signature = reference(self.signature)?;
        if self.source.tag().is_none()
            || package.name() != signature.name()
            || self.package == self.signature
            || ![self.publisher, self.attachment, self.document]
                .into_iter()
                .all(valid_digest)
        {
            return Err(refused());
        }
        let pem = signers.approved(self.workspace, self.publisher).await?;
        if publisher_digest(&pem).map_err(|_| refused())? != self.publisher {
            return Err(refused());
        }
        let registry = registries
            .open_by_host(self.workspace, package.registry())
            .await
            .map_err(|_| refused())?
            .filter(|r| r.endpoint() == package.registry())
            .ok_or_else(refused)?;
        let repo = package.repository();
        let limit = Duration::from_secs(300);
        let grant = registry
            .pull_grant(repo, limit)
            .await
            .map_err(|_| refused())?;
        let now = OffsetDateTime::now_utc();
        if grant.registry != package.registry()
            || grant.scopes != [RepoScope::pull(repo)]
            || grant.expired(now)
            || grant.expires_at > now + limit
        {
            return Err(refused());
        }
        let fetched = {
            let mut reader = registry.pinned_reader(&grant).map_err(|_| refused())?;
            let id = signature.digest().ok_or_else(refused)?.to_string();
            pull(
                reader.as_mut(),
                &package,
                self.source,
                &pem,
                &BTreeSet::from([id]),
            )
            .await
            .map_err(|_| refused())?
        };
        let authenticated =
            verify(self.source, self.source.tag(), &fetched.bytes, &pem).map_err(|_| refused())?;
        if authenticated.publisher_digest() != self.publisher
            || authenticated.document_digest() != self.document
            || authenticated.envelope_digest() != self.attachment
            || grant.expired(OffsetDateTime::now_utc())
        {
            return Err(refused());
        }
        let current = signers.approved(self.workspace, self.publisher).await?;
        if publisher_digest(&current).map_err(|_| refused())? != self.publisher {
            return Err(refused());
        }
        Ok(authenticated)
    }
}
