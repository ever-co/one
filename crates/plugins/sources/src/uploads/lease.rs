//! A builder gets a short-lived read of one normalised archive, never platform credentials.
//! Object storage signs the GET itself. Local storage uses an authenticated, expiring grant.
//! The fragment becomes a sensitive request header in build-step, outside HTTP request URIs.
use std::time::Duration;

use ever_one_core::{OneError, WorkspaceId};
use ever_one_crypto::Sealer;
use ever_one_vcs_api::UploadSource;
use serde::{Deserialize, Serialize};
use time::OffsetDateTime;

use super::{Deps, Upload, key, require, resource_of, store_of, upload_of};

const TTL: Duration = Duration::from_mins(15);
const PURPOSE: &str = "sources:checkout:normalised-upload:v1";

#[derive(Serialize, Deserialize)]
struct Grant {
    workspace: WorkspaceId,
    source: UploadSource,
    expires: i64,
}

fn seal(
    sealer: &Sealer,
    workspace: WorkspaceId,
    source: &UploadSource,
    now: i64,
) -> Result<String, OneError> {
    let grant = Grant {
        workspace,
        source: source.clone(),
        expires: now + TTL.as_secs().cast_signed(),
    };
    let bytes = serde_json::to_vec(&grant).map_err(OneError::internal)?;
    // The operator's key identifier can contain arbitrary non-URL characters.
    sealer
        .seal(&bytes, PURPOSE)
        .map(hex::encode)
        .map_err(OneError::internal)
}

fn open(sealer: &Sealer, token: &str, now: i64) -> Option<Grant> {
    if token.len() > 4096 {
        return None;
    }
    let encoded = hex::decode(token).ok()?;
    let bytes = sealer
        .open(std::str::from_utf8(&encoded).ok()?, PURPOSE)
        .ok()?;
    let grant: Grant = serde_json::from_slice(&bytes).ok()?;
    (now < grant.expires && grant.expires <= now + TTL.as_secs().cast_signed()).then_some(grant)
}

fn matches(workspace: WorkspaceId, source: &UploadSource, upload: &Upload) -> bool {
    upload.status == "ready"
        && upload.workspace_id == workspace.to_string()
        && upload.resource_id == source.resource_id
        && upload.id == source.upload_id
        && source.sha256.len() == 64
        && source
            .sha256
            .bytes()
            .all(|c| c.is_ascii_hexdigit() && !c.is_ascii_uppercase())
        && upload.sha256.as_deref() == Some(&source.sha256)
        && upload.size_bytes.and_then(|n| u64::try_from(n).ok()) == Some(source.size_bytes)
        && upload.entries.and_then(|n| u64::try_from(n).ok()) == Some(source.entries)
}

/// Re-check the current resource binding on issue, and again on redemption for a local URL.
async fn approved(
    deps: &Deps,
    workspace: WorkspaceId,
    source: &UploadSource,
) -> Result<String, OneError> {
    let resource = resource_of(deps, workspace, &source.resource_id).await?;
    let upload = require(deps, workspace, &source.upload_id).await?;
    let normalised = key(&workspace.to_string(), &source.upload_id, "tar.zst");
    if upload_of(&resource.spec) != Some(&source.upload_id)
        || !matches(workspace, source, &upload)
        || upload.storage_key.as_deref() != Some(&normalised)
    {
        return Err(OneError::Conflict(
            "the upload or resource binding has changed".into(),
        ));
    }
    Ok(normalised)
}

pub(crate) async fn issue(
    deps: &Deps,
    workspace: WorkspaceId,
    source: &UploadSource,
) -> Result<String, OneError> {
    let key = approved(deps, workspace, source).await?;
    let store = store_of(deps)?;
    if let Some(url) = store.presign_get(&key, TTL).await? {
        return Ok(url);
    }
    if store.size(&key).await? != Some(source.size_bytes) {
        return Err(OneError::Conflict(
            "the normalised archive is unavailable".into(),
        ));
    }
    let url = deps.public_url.join("/v1/sources/checkout");
    let parsed = url::Url::parse(&url).map_err(|_| OneError::invalid("invalid public URL"))?;
    if !(deps.loopback || parsed.scheme() == "https")
        || !parsed.username().is_empty()
        || parsed.password().is_some()
        || parsed.query().is_some()
        || parsed.fragment().is_some()
    {
        return Err(OneError::invalid(
            "upload downloads need HTTPS or local loopback",
        ));
    }
    let token = seal(
        &deps.sealer,
        workspace,
        source,
        OffsetDateTime::now_utc().unix_timestamp(),
    )?;
    Ok(format!("{url}#one-upload={token}"))
}

/// Do not distinguish a missing object, a changed binding or an invalid grant to the requester.
pub(crate) async fn fetch(deps: &Deps, token: &str) -> Option<(tokio::fs::File, u64)> {
    let grant = open(
        &deps.sealer,
        token,
        OffsetDateTime::now_utc().unix_timestamp(),
    )?;
    let key = approved(deps, grant.workspace, &grant.source).await.ok()?;
    let file = store_of(deps).ok()?.open_file(&key).await.ok()??;
    let metadata = file.metadata().await.ok()?;
    (metadata.is_file() && metadata.len() == grant.source.size_bytes)
        .then_some((file, metadata.len()))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn source() -> UploadSource {
        UploadSource {
            resource_id: "res_test".into(),
            upload_id: "upl_test".into(),
            sha256: "a".repeat(64),
            size_bytes: 420,
            entries: 4,
        }
    }

    #[test]
    fn local_lease_is_bound_to_the_installation_and_expires_after_fifteen_minutes() {
        let sealer = Sealer::ephemeral().unwrap();
        let workspace = WorkspaceId::new();
        let token = seal(&sealer, workspace, &source(), 100).unwrap();
        let grant = open(&sealer, &token, 999).unwrap();
        assert_eq!(grant.workspace, workspace);
        assert_eq!(grant.source, source());
        assert!(open(&sealer, &token, 1000).is_none());
        assert!(open(&Sealer::ephemeral().unwrap(), &token, 100).is_none());
        assert!(open(&sealer, &token[..token.len() - 2], 100).is_none());
        assert!(open(&sealer, "invalid", 100).is_none());
    }
}
