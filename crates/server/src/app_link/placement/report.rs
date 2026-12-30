//! Derive a conservative S1 report from the same authorized target rows as
//! placement. `GitOps` describes delivery. Only the observer describes compute.
use super::{Target, field};
use anyhow::{Context as _, Result, ensure};
use ever_one_app_document::CapabilityReport;
use ever_one_deploy_api::workload_target::Capabilities;
use serde_json::{Value, json};
use time::{OffsetDateTime, format_description::well_known::Rfc3339};

fn observation(row: &Value, now: OffsetDateTime) -> Result<OffsetDateTime> {
    let checked = row["health_at"]
        .as_str()
        .and_then(|s| OffsetDateTime::parse(s, &Rfc3339).ok())
        .context("target has no recorded health check")?;
    ensure!(
        checked <= now && now - checked <= time::Duration::hours(24),
        "refresh the target health check"
    );
    Ok(checked)
}

pub(in crate::app_link) async fn report(id: &str, group: Option<&str>) -> Result<CapabilityReport> {
    let (placement, delivery) = Target::inspect(id, group).await?;
    let observer = if let Some(view) = &placement.gitops {
        let cluster = field(&view["observer"])
            .context("select a GitOps target with a Kubernetes observer")?;
        ensure!(cluster != id, "a GitOps target cannot observe itself");
        let (target, row) = Target::inspect(&cluster, None).await?;
        ensure!(
            target.kind == "kubernetes",
            "the observer must be a healthy workspace Kubernetes cluster"
        );
        Some(row)
    } else {
        None
    };
    let now = OffsetDateTime::now_utc();
    let row = observer.as_ref().unwrap_or(&delivery);
    let at = observation(&delivery, now)?.min(observation(row, now)?);
    let kind = field(&row["kind"])?;
    ensure!(
        matches!(kind.as_str(), "node" | "kubernetes"),
        "unsupported App target"
    );
    let caps = Capabilities::parse_stored(&row["capabilities"]);
    let arch = ["x86_64", "arm64"]
        .into_iter()
        .filter(|a| caps.runs_arch(a))
        .collect::<Vec<_>>();
    ensure!(
        !arch.is_empty() && caps.protocols.tcp,
        "no compatible App architecture or TCP port reported"
    );
    // A public static package is built into an image. Runtime availability does
    // not imply an available builder, registry access or a public route. An
    // attached volume or a private IP alone grants no managed data services.
    Ok(serde_json::from_value(json!({
        "kind":kind,"target":id,"forms":["container","static"],"helpers":[],"needs":{},
        "plan":{"name":"public-development","schedules":0},
        "services":{"mail":false,"mailIn":false,"eventRetries":false},
        "gradualStart":false,"privateNetwork":false,"checkedAt":at.format(&Rfc3339)?,
        "x-ever-one":{"delivery":placement.kind,"architectures":arch,"static":"image",
            "access":"public","newResource":if kind=="node" {"http"} else {"cluster-internal"}}
    }))?)
}
