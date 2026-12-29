//! Report only visible App resources and safe facts from their latest deployment.
//! A newer failed deployment and an older running release can coexist.
use super::{Result, Value, ensure, field, ids, invoke, json, output, platform};
use anyhow::Context as _;
use futures_util::{StreamExt as _, TryStreamExt as _, stream};
use std::collections::BTreeSet;
use std::io::Write as _;

pub(super) async fn describe(resource: &Value, result: &mut Value) -> Result<()> {
    let id = field(&resource["id"])?;
    ensure!(ids::is_id(&id, ids::RESOURCE), "invalid App resource");
    let phase = field(&resource["status"]["phase"]).unwrap_or_else(|_| "unknown".into());
    let release = resource["current_release_id"]
        .as_str()
        .filter(|s| ids::is_id(s, ids::RELEASE));
    let ready = phase == "running"
        && release.is_some()
        && resource["generation"].as_i64().is_some_and(|n| n > 0)
        && resource["generation"] == resource["observed_generation"];
    let mut hosts = BTreeSet::new();
    for route in resource["spec"]["routes"].as_array().into_iter().flatten() {
        for value in route["hosts"].as_array().into_iter().flatten() {
            if let Some(host) = value.as_str().filter(|h| {
                h.contains('.')
                    && !h.contains('*')
                    && ever_one_deploy_api::workload::valid_host_name(h)
            }) {
                hosts.insert(host);
            }
        }
    }
    result["configuredHosts"] = json!(hosts);
    result["release"] = json!(release);
    result["ready"] = json!(ready);
    result["generation"] = json!(resource["generation"].as_i64());
    result["observedGeneration"] = json!(resource["observed_generation"].as_i64());
    result["state"] = json!(phase);
    result["next"] = json!(format!("ever one resources get {id}"));
    // A resource reader may not be a deployment reader. Never echo an API error,
    // a trigger payload, environment, provider settings, source or arbitrary URL.
    let response = invoke("deployments.list", &json!({"resource":id,"limit":1})).await;
    result["history"] = json!("unavailable");
    if let Ok((true, page)) = response
        && let Some(items) = page["items"].as_array()
    {
        if let Some(d) = items.first() {
            ensure!(
                d["resourceId"] == id
                    && d["projectId"] == resource["project_id"]
                    && d["env"] == resource["environment"],
                "deployment scope differs from the App"
            );
            let deployment = field(&d["id"])?;
            let state = field(&d["status"])?;
            ensure!(deployment.starts_with("dpl_"), "invalid deployment");
            result["history"] = json!("latest");
            result["lastDeployment"] = json!(deployment);
            result["lastState"] = json!(state);
            result["lastRelease"] = json!(
                d["releaseId"]
                    .as_str()
                    .filter(|s| ids::is_id(s, ids::RELEASE))
            );
            result["lastBuild"] = json!(field(&d["buildId"]).ok());
            if !ready || state != "ready" {
                result["next"] = json!(format!("ever one deployments get {deployment}"));
            }
        } else if page["nextCursor"].is_null() {
            result["history"] = json!("empty");
        }
    }
    result["needsAttention"] = json!(
        !ready
            || (result["history"] == "latest"
                && (result["lastState"] != "ready" || result["lastRelease"] != result["release"]))
    );
    Ok(())
}

async fn rows(action: &str, input: &Value) -> Result<Vec<Value>> {
    let (ok, value) = invoke(action, input)
        .await
        .map_err(|_| anyhow::anyhow!("could not reach the platform"))?;
    ensure!(
        ok,
        "could not list visible Apps. Check projects:read and resources:read"
    );
    let Value::Array(rows) = value else {
        anyhow::bail!("missing App list")
    };
    Ok(rows)
}

async fn summary(resource: &Value, slug: &str) -> Result<Value> {
    let mut item = json!({
        "name": field(&resource["name"])?,
        "resource": field(&resource["id"])?,
        "projectSlug": slug,
        "project": field(&resource["project_id"])?,
        "environment": field(&resource["environment"])?,
        "target": field(&resource["placement"]["target"]).ok()
    });
    describe(resource, &mut item).await?;
    Ok(item)
}

pub(super) async fn all(as_json: bool) -> Result<i32> {
    platform()?;
    let projects = rows("projects.list", &json!({})).await?;
    let mut results = Vec::new();
    let mut ids = BTreeSet::new();
    let mut limited = false;
    for project in &projects {
        if project["kind"] != "app" {
            continue;
        }
        let slug = field(&project["slug"])?;
        let resources = rows(
            "resources.list",
            &json!({"project":slug,"kind":"app","limit":500}),
        )
        .await?;
        limited |= resources.len() >= 500;
        for r in &resources {
            ensure!(
                r["kind"] == "app" && r["deleted_at"].is_null() && ids.insert(field(&r["id"])?),
                "unexpected App list"
            );
        }
        let items: Vec<_> = stream::iter(&resources)
            .map(|r| summary(r, &slug))
            .buffered(4)
            .try_collect()
            .await?;
        results.extend(items);
    }
    results.sort_by_cached_key(|row| {
        ["projectSlug", "environment", "name", "resource"]
            .map(|k| row[k].as_str().unwrap_or_default().to_owned())
    });
    let attention = results
        .iter()
        .filter(|item| item["needsAttention"] == true)
        .count();
    let next = if limited {
        "Inspect large projects individually. At most 500 Apps per project are returned.".to_owned()
    } else if let Some(item) = results.iter().find(|row| row["needsAttention"] == true) {
        item["next"]
            .as_str()
            .context("missing next step")?
            .to_owned()
    } else if results.is_empty() {
        "ever one app new notes".to_owned()
    } else {
        "ever one app targets".to_owned()
    };
    let code = i32::from(limited || attention > 0);
    if as_json {
        output(
            true,
            &json!({"apps":results,"count":results.len(),"attention":attention,"limited":limited,"next":next,"code":code}),
        )?;
    } else {
        for mut item in results {
            item["next"] = Value::Null;
            output(false, &item)?;
            writeln!(std::io::stdout().lock())?;
        }
        writeln!(std::io::stdout().lock(), "Next: {next}")?;
    }
    Ok(code)
}
