//! Read-only workspace policy check. Only the public release download and
//! tagged public key use GitHub. Never load a publisher from the checkout.
use super::Source;
use anyhow::{Context as _, Result, ensure};
use ever_one_app_release::{INLINE_LIMIT, checked_identity};
use ever_one_core::WorkspaceId;
use serde_json::{Value, json};

pub(super) async fn check(ws: &str, repository: &str, digest: Option<&str>) -> Result<Value> {
    let source = Source::parse(repository)?;
    let (_, verified) = download(ws, &source, digest, false).await?;
    Ok(verified)
}

/// The caller must separately enforce local runtime support and permissions.
/// Never save the key selected by this workspace decision.
pub(super) async fn download(
    ws: &str,
    source: &Source,
    digest: Option<&str>,
    require_asset_digest: bool,
) -> Result<(super::Download, Value)> {
    let workspace = ws
        .parse::<WorkspaceId>()
        .ok()
        .context("expected a 26-character One workspace ID")?
        .to_string();
    crate::app_link::platform()?;
    ensure!(
        std::env::var("ONE_API_KEY").is_ok_and(|s| !s.trim().is_empty()),
        "provide ONE_API_KEY"
    );
    let (tag, bytes) = source.download(require_asset_digest).await?;
    ensure!(
        bytes.len() <= INLINE_LIMIT,
        "the inline workspace check accepts up to 1 MiB. Verify larger files offline with --publisher-key"
    );
    // This key is an untrusted hint until One independently approves it.
    let pem = source.public_key(&tag).await?;
    let identity = checked_identity(source, &tag, &bytes, &pem)
        .map_err(|_| anyhow::anyhow!("the signed release and its tagged publisher key disagree"))?;
    ensure!(
        digest.is_none_or(|d| identity["package"] == d),
        "release differs from the requested digest"
    );
    let request = json!({
        "workspace_id":workspace,"repository":source.repository(),"tag":tag,
        "package":identity["package"],"publisher":identity["publisher"],
        "attachment":identity["attachment"],"release":std::str::from_utf8(&bytes)?,
    });
    let (ok, result) = crate::resources_cli::invoke("app-document.packages.verify", &request)
        .await
        .map_err(|_| anyhow::anyhow!("could not check workspace publisher approval"))?;
    ensure!(
        ok,
        "workspace verification refused. Check the workspace, access and publisher approval in One"
    );
    let verified = report(&workspace, identity, &result)?;
    Ok((
        super::Download {
            signature: None,
            tag: Some(tag),
            bytes,
            pem,
            prompted: false,
        },
        verified,
    ))
}

fn report(workspace: &str, mut identity: Value, response: &Value) -> Result<Value> {
    ensure!(
        response["status"] == "verified"
            && response["workspace"] == workspace
            && response["identity"] == identity,
        "workspace verification returned a different release or workspace"
    );
    let fingerprint = identity["publisher"]
        .as_str()
        .and_then(|s| s.strip_prefix("sha256:"))
        .context("missing publisher fingerprint")?
        .to_owned();
    identity
        .as_object_mut()
        .context("missing package identity")?
        .remove("publisher");
    identity["publisherFingerprint"] = json!(fingerprint);
    identity["workspace"] = json!(workspace);
    identity["status"] = json!("verified");
    Ok(identity)
}

#[test]
fn the_server_must_confirm_exactly_the_checked_release() {
    let id = json!({"publisher":format!("sha256:{}","e".repeat(64)), "package":"digest","attachment":"attachment"});
    let mut answer = json!({"identity":id,"workspace":"ours","status":"verified"});
    assert!(report("ours", id.clone(), &answer).is_ok());
    assert!(report("other", id.clone(), &answer).is_err());
    answer["identity"]["attachment"] = json!("different");
    assert!(report("ours", id, &answer).is_err());
}
