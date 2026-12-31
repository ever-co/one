//! Explicit private placement through the deployment controller. Keep
//! signature discovery local and send only immutable references and digests.
//! One repeats verification using its own registry and publisher approvals.
use super::{Install, Source, download, output};
use anyhow::{Context as _, Result, ensure};
use ever_app_package::PackageForm;
use ever_one_core::WorkspaceId;
use ever_one_deploy_api::workload::valid_digest;
use ever_one_resources_api::ids;
use serde_json::{Value, json};

fn report(request: &Value, image: &str, approved: Option<&str>, result: &Value) -> Result<Value> {
    let plan = result["plan"]
        .as_str()
        .filter(|s| valid_digest(s))
        .context("missing private plan")?;
    let mut report = json!({
        "workspace":request["workspace_id"],"target":request["target"],"resource":request["resource"],
        "generation":request["generation"],"repository":request["source"],"package":request["package"],
        "signature":request["signature"],"publisherFingerprint":request["publisher"],"image":image,
        "attachment":request["attachment"],"document":request["document"],"plan":plan
    });
    if let Some(expected) = approved {
        let deployment = result["deployment"]
            .as_str()
            .filter(|id| {
                id.strip_prefix("dpl_")
                    .is_some_and(|s| ids::valid_ulid(&s.to_ascii_uppercase()))
            })
            .context("missing deployment receipt")?;
        ensure!(
            plan == expected && result["status"] == "requested" && result["replayed"].is_boolean(),
            "private deployment receipt does not match the confirmed plan"
        );
        report["status"] = json!("requested");
        report["deployment"] = json!(deployment);
        report["replayed"] = result["replayed"].clone();
        report["next"] = json!(
            "Check deployment status in One. Confirm the placement in a browser and review any gateway rights request."
        );
    } else {
        ensure!(
            result["status"] == "planned"
                && result["requires_browser"] == true
                && result["selection"] == *request
                && result["image"] == image,
            "One returned a different private deployment plan"
        );
        report["status"] = json!("planned");
        report["next"] = json!(
            "Check the release and placement. To request deployment, repeat without --dry-run and add --approve-plan with this digest."
        );
    }
    Ok(report)
}

pub(super) async fn install(args: &Install, source: &Source, workspace: &str) -> Result<i32> {
    crate::app_link::platform()?;
    let ws = workspace
        .parse::<WorkspaceId>()
        .ok()
        .context("expected a 26-character One workspace ID")?;
    let resource = args.resource.as_deref().context("expected --resource")?;
    let registry = args
        .oci
        .registry
        .as_deref()
        .context("expected --registry")?;
    let approved = args.approve_plan.as_deref();
    ensure!(
        approved.is_none_or(valid_digest),
        "expected --approve-plan sha256:…"
    );
    let file = download(args, source)
        .await?
        .context("expected a trusted publisher key")?;
    let signature = file
        .signature
        .context("expected an authenticated registry signature")?;
    let release = ever_one_app_release::verify(source, source.tag(), &file.bytes, &file.pem)?;
    let details = release.details();
    ensure!(
        details.config.form == PackageForm::Container,
        "expected a signed container App"
    );
    let image = details
        .image
        .as_deref()
        .context("private placement currently requires a signed container")?;
    let current = crate::app_link::get(resource).await?;
    ensure!(
        current["name"] == details.config.name
            && current["kind"] == "app"
            && current["environment"] == "development",
        "expected the signed App's development resource"
    );
    let target = current["placement"]["target"]
        .as_str()
        .filter(|s| {
            s.starts_with("tgt_")
                && s.len() <= 160
                && s.bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
        })
        .context("expected an assigned target")?;
    let generation = current["generation"]
        .as_i64()
        .filter(|n| *n > 0)
        .context("expected a resource generation")?;
    let mut request = json!({
        "workspace_id":ws,"resource":resource,"generation":generation,"target":target,
        "source":format!("{}/releases/tag/{}",source.repository(),details.tag),
        "package":format!("{registry}@{}",details.digest),"signature":format!("{registry}@{signature}"),
        "document":release.document_digest(),"publisher":release.publisher_digest(),"attachment":release.envelope_digest()
    });
    if let Some(plan) = approved {
        request["approve_plan"] = json!(plan);
    }
    let (ok, result) = crate::resources_cli::invoke("deployments.bundle", &request)
        .await
        .map_err(|_| anyhow::anyhow!("could not reach the private deployment controller"))?;
    ensure!(
        ok,
        "One refused the private App request. Check the workspace, registry, publisher, current placement and plan."
    );
    let mut receipt = report(&request, image, approved, &result)?;
    receipt["name"] = json!(details.config.name);
    output(args.json, &receipt)?;
    Ok(0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use ever_one_deploy_api::workload::sha256;

    #[test]
    fn only_a_matching_server_plan_or_request_receipt_can_be_shown() {
        let input = json!({"resource":"res_1","target":"tgt_1","generation":2});
        let hash = sha256("selected");
        let plan = json!({"status":"planned","selection":input,"requires_browser":true,
            "image":"signed","plan":hash});
        assert!(report(&input, "signed", None, &plan).is_ok());
        assert!(report(&input, "other", None, &plan).is_err());
        assert!(report(&input, "signed", Some(&hash), &plan).is_err());
        let mut changed = plan.clone();
        changed["selection"]["generation"] = json!(3);
        assert!(report(&input, "signed", None, &changed).is_err());
        changed = plan;
        changed["requires_browser"] = json!(false);
        assert!(report(&input, "signed", None, &changed).is_err());
        let mut receipt = json!({"deployment":"dpl_01arz3ndektsv4rrffq69g5fav",
            "status":"requested","replayed":false,"plan":hash});
        assert!(report(&input, "signed", Some(&hash), &receipt).is_ok());
        assert!(report(&input, "signed", Some(&sha256("other")), &receipt).is_err());
        receipt["status"] = json!("ready");
        assert!(report(&input, "signed", Some(&hash), &receipt).is_err());
    }
}
