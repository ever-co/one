//! Use the same durable deployment pipeline as an explicit resource deploy.
use std::io::{Read as _, Write as _};
use std::time::Duration;

use anyhow::{Context as _, Result, ensure};
use ever_one_resources_api::ids;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use super::{Binding, Delivery, field, get, invoke, receipt};

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Receipt {
    generation: i64,
    content: String,
    deployment: String,
}

fn valid_deployment(id: &str) -> bool {
    id.strip_prefix("dpl_")
        .is_some_and(|s| ids::valid_ulid(&s.to_ascii_uppercase()))
}

pub(super) fn previous(
    delivery: &Delivery<'_>,
    binding: &Binding,
    resource: &Value,
    digest: &str,
) -> Option<String> {
    let upload = resource["spec"]["source"]["upload_id"].as_str()?;
    let path = receipt(&delivery.receipts, binding, upload);
    if !path.symlink_metadata().ok()?.is_file() {
        return None;
    }
    let mut bytes = Vec::new();
    std::fs::File::open(path)
        .ok()?
        .take(1025)
        .read_to_end(&mut bytes)
        .ok()?;
    let stored: Receipt = serde_json::from_slice(&bytes).ok()?;
    (bytes.len() <= 1024
        && stored.content == digest
        && stored.generation == resource["generation"].as_i64()?
        && valid_deployment(&stored.deployment))
    .then_some(stored.deployment)
}

pub(super) async fn start(
    delivery: &Delivery<'_>,
    binding: &Binding,
    updated: &Value,
    upload: &str,
    digest: String,
    mut result: Value,
) -> Result<i32> {
    let generation = updated["generation"]
        .as_i64()
        .context("missing updated generation")?;
    result["generation"] = json!(generation);
    result["upload"] = json!(upload);
    result["next"] = json!(format!("ever one resources get {}", binding.resource));
    let response = invoke(
        "deployments.deploy",
        &json!({
            "resource":binding.resource, "upload_id":upload, "expected_generation":generation
        }),
    )
    .await;
    let Ok((true, deployment)) = response else {
        result["state"] = json!("source_updated");
        result["reason"] =
            json!("Rollout was not confirmed. Inspect this resource before trying again.");
        delivery.show(&result)?;
        return Ok(1);
    };
    let id = field(&deployment["deployment"])?;
    ensure!(valid_deployment(&id), "invalid deployment response");
    let stored = Receipt {
        generation,
        content: digest,
        deployment: id.clone(),
    };
    if let Ok(mut file) = std::fs::OpenOptions::new()
        .create_new(true)
        .write(true)
        .open(receipt(&delivery.receipts, binding, upload))
    {
        file.write_all(&serde_json::to_vec(&stored)?)?;
        file.sync_all()?;
    }
    follow(delivery, binding, &id, result, false).await
}

pub(super) async fn follow(
    delivery: &Delivery<'_>,
    binding: &Binding,
    id: &str,
    mut result: Value,
    repeat: bool,
) -> Result<i32> {
    result["deployment"] = json!(id);
    result["next"] = json!(format!("ever one deployments get {id}"));
    let deadline = tokio::time::Instant::now() + Duration::from_secs(300);
    let mut previous = String::new();
    loop {
        let response = tokio::time::timeout_at(
            deadline,
            invoke("deployments.get", &json!({"deployment":id})),
        )
        .await;
        let Ok(Ok((true, row))) = response else {
            result["state"] = json!("unconfirmed");
            delivery.show(&result)?;
            return Ok(2);
        };
        ensure!(
            row["id"] == id
                && row["resourceId"] == binding.resource
                && row["target"] == binding.target,
            "unexpected deployment identity"
        );
        let phase = field(&row["status"])?;
        result["state"] = json!(phase);
        result["build"] = json!(field(&row["buildId"]).ok());
        result["release"] = json!(field(&row["releaseId"]).ok());
        if phase != previous && !delivery.json {
            let _ = writeln!(std::io::stderr(), "{id}  {phase}");
            previous.clone_from(&phase);
        }
        let code = match phase.as_str() {
            "ready" => {
                let current = get(&binding.resource).await?;
                let ready = result["release"].is_string()
                    && current["current_release_id"] == result["release"]
                    && current["generation"] == result["generation"]
                    && current["observed_generation"] == current["generation"]
                    && current["status"]["phase"] == "running"
                    && &super::bind_from_name(&binding.app, &current, binding.platform.clone())
                        .await?
                        == binding;
                result["ready"] = json!(ready);
                result["next"] = delivery.next(binding);
                if ready {
                    if repeat {
                        result["state"] = json!("unchanged");
                    }
                    0
                } else {
                    result["state"] = json!("unconfirmed");
                    1
                }
            }
            "waiting_approval" => 6,
            "queued" | "building" | "releasing" | "deploying" | "verifying"
                if !delivery.plan && tokio::time::Instant::now() < deadline =>
            {
                tokio::time::sleep(Duration::from_secs(1)).await;
                continue;
            }
            _ => 1,
        };
        delivery.show(&result)?;
        return Ok(code);
    }
}
