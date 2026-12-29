//! `deploy-fake` — a deploy target for end-to-end tests and offline development.
//!
//! Registers only with `{"enabled": true}` (or `ONE_DEPLOY_FAKE=1`); never in production. A deploy
//! reports `building`, then (after `delay_ms`, default 30) `ready` with a fresh render id and the
//! URL `https://<project>[-<env>].<zone>` (zone `fake.ever.test`). Re-pointing always works. A
//! project whose slug starts with `fail-` errors instead, to exercise the error path.
//!
//! The same switch registers [`workload::WorkloadFake`], the in-memory workload target of spec 024
//! (H03), for `fake` targets: see [`workload`].

#![cfg_attr(
    test,
    allow(
        clippy::unwrap_used,
        clippy::expect_used,
        reason = "assertions in tests are the point"
    )
)]

pub mod build;
pub mod snapshot;
pub mod workload;

use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use ever_one_core::OneError;
use ever_one_deploy_api::{
    Accepted, DeployRequest, DeployStatus, DeployTarget, DeployTargets, DeployUpdate,
    DeploymentReports, ENVIRONMENTS, HostRequest, SiteAlias, site_host,
};
use ever_one_logs_api::{Level, LogEntry, LogSinks, Provenance, Source};
use ever_one_plugin_api::{
    Plugin, PluginContext, PluginError, PluginId, PluginManifest, PluginResult, Registrar,
    Registration,
};
use ever_one_project_registry_api::ProjectRef;
use serde_json::Value;

/// The manifest.
pub static MANIFEST: PluginManifest = PluginManifest {
    id: PluginId::new("deploy-fake"),
    name: "Fake deploy target",
    version: "0.1.0",
    description: "A deploy target for tests and offline development (opt-in).",
    capabilities: &[],
    permissions: &[],
    outbound_hosts: &[],
    env: &["ONE_DEPLOY_FAKE"],
    storage: &[],
};

/// Every call the fake target has taken in this process, by workspace: what the
/// route-enumeration check of spec 023 (A-H02-10) counts to prove no request handler acts on a
/// target itself (by workspace, so tests running side by side do not see each other's).
static CALLS: std::sync::Mutex<std::collections::BTreeMap<String, u64>> =
    std::sync::Mutex::new(std::collections::BTreeMap::new());

/// How many times the fake targets were asked to act for `workspace`: a deploy or a repoint of
/// the deploy target, an apply or a destroy of the workload target.
#[must_use]
pub fn calls_in(workspace: &str) -> u64 {
    CALLS
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .get(workspace)
        .copied()
        .unwrap_or(0)
}

fn called(workspace: &str) {
    *CALLS
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .entry(workspace.to_owned())
        .or_default() += 1;
}

/// The target.
#[derive(Clone)]
pub struct Fake {
    reports: DeploymentReports,
    logs: LogSinks,
    zone: String,
    delay: Duration,
}

/// A build log line, as a real build would write one.
fn build_log(deployment: &str, environment: &str, level: Level, message: &str) -> LogEntry {
    LogEntry {
        hosting: ever_one_logs_api::Hosting::default(),
        id: None,
        request_id: String::new(),
        route: String::new(),
        tier: String::new(),
        cache_hit: false,
        provenance: Provenance::default(),
        timestamp: time::OffsetDateTime::now_utc(),
        level,
        source: Source::Build,
        deployment_id: Some(deployment.to_owned()),
        env: Some(environment.to_owned()),
        message: Some(message.to_owned()),
        attributes: None,
        replay: None,
        degradation: None,
    }
}

impl Fake {
    /// The host a site would get (spec 001 D17): the readable form, as a first reservation would.
    fn host(&self, project: &ProjectRef, alias: &SiteAlias) -> String {
        site_host(&HostRequest {
            slug: &project.slug,
            project_id: &project.id,
            alias,
            zone: &self.zone,
            prefix: "",
            env_names: &ENVIRONMENTS,
            attempt: 0,
        })
    }
}

#[async_trait]
impl DeployTarget for Fake {
    fn id(&self) -> &'static str {
        "fake"
    }

    fn can_repoint(&self) -> bool {
        true
    }

    async fn deploy(&self, request: &DeployRequest) -> Result<Accepted, OneError> {
        called(&request.project.workspace.to_string());
        let me = self.clone();
        let id = request.deployment_id.clone();
        let fail = request.project.slug.starts_with("fail-");
        let project = request.project.clone();
        let environment = request.environment.clone();
        let alias = SiteAlias {
            environment: request.environment.clone(),
            preview: request.preview.clone(),
        };
        let url = format!("https://{}", self.host(&request.project, &alias));
        tokio::spawn(async move {
            let _ = me
                .reports
                .report(
                    &id,
                    DeployUpdate {
                        status: Some(DeployStatus::Building),
                        commit: Some("0000000000000000000000000000000000000000".into()),
                        ..DeployUpdate::default()
                    },
                )
                .await;
            let _ = me
                .logs
                .write(
                    project.workspace,
                    &project,
                    vec![build_log(
                        &id,
                        &environment,
                        Level::Info,
                        "building the render",
                    )],
                )
                .await;
            tokio::time::sleep(me.delay).await;
            let update = if fail {
                DeployUpdate {
                    status: Some(DeployStatus::Error),
                    pending_reason: Some("publish-failed".into()),
                    ..DeployUpdate::default()
                }
            } else {
                DeployUpdate {
                    status: Some(DeployStatus::Ready),
                    render_id: Some(format!(
                        "rnd_{}",
                        ulid::Ulid::new().to_string().to_lowercase()
                    )),
                    url: Some(url),
                    ..DeployUpdate::default()
                }
            };
            let done = if fail {
                build_log(&id, &environment, Level::Error, "the build failed")
            } else {
                build_log(&id, &environment, Level::Info, "render ready")
            };
            let _ = me.logs.write(project.workspace, &project, vec![done]).await;
            let _ = me.reports.report(&id, update).await;
        });
        Ok(Accepted {
            job: Some(request.deployment_id.clone()),
        })
    }

    async fn repoint(
        &self,
        project: &ProjectRef,
        alias: &SiteAlias,
        _render_id: &str,
    ) -> Result<Option<String>, OneError> {
        called(&project.workspace.to_string());
        Ok(Some(format!("https://{}", self.host(project, alias))))
    }
}

/// The plugin.
#[derive(Default)]
pub struct FakeDeployPlugin;

impl FakeDeployPlugin {
    /// A fresh plugin.
    #[must_use]
    pub fn new() -> Self {
        Self
    }
}

#[async_trait]
impl Plugin for FakeDeployPlugin {
    fn manifest(&self) -> &'static PluginManifest {
        &MANIFEST
    }

    async fn init(&self, cx: &PluginContext) -> PluginResult<()> {
        let config = cx.config();
        let enabled = config
            .get("enabled")
            .and_then(Value::as_bool)
            .unwrap_or(false)
            || ever_one_plugin_api::env::var(&crate::MANIFEST, "ONE_DEPLOY_FAKE")
                .is_ok_and(|v| v == "1");
        if !enabled {
            return Ok(());
        }
        // Loopback installations only.
        ever_one_http_api::PublicUrl::loopback_only(
            cx.resources(),
            MANIFEST.id,
            "ONE_DEPLOY_FAKE",
        )?;
        let r = cx.resources();
        let fake = Fake {
            reports: r.require::<DeploymentReports>(MANIFEST.id)?,
            logs: r.get::<LogSinks>().unwrap_or_default(),
            zone: config
                .get("zone")
                .and_then(Value::as_str)
                .unwrap_or("fake.ever.test")
                .to_owned(),
            delay: Duration::from_millis(
                config.get("delay_ms").and_then(Value::as_u64).unwrap_or(30),
            ),
        };
        r.require::<DeployTargets>(MANIFEST.id)?
            .register(Arc::new(fake));
        // The workload target (spec 024): the process's shared fake, so tests reach its state.
        if let Some(targets) = r.get::<ever_one_deploy_api::workload_target::WorkloadTargets>() {
            targets.register(Arc::new(workload::shared()));
        }
        // Its volumes (spec 034 / H13), over the same state.
        if let Some(volumes) = r.get::<ever_one_deploy_api::volume_target::VolumeTargets>() {
            volumes.register(Arc::new(workload::shared()));
        }
        // The builder (spec 031 / H10 tests): a commit's build answers a digest after two looks.
        // A loopback integration test can keep the real build controller and fake only its executor.
        if config.get("fake_builder").and_then(Value::as_bool) != Some(false)
            && let Some(builds) = r.get::<ever_one_deploy_api::pipeline::Builds>()
        {
            builds
                .install(Arc::new(build::shared_builder()))
                .map_err(|e| PluginError::init(MANIFEST.id, e))?;
        }
        // Pre-deploy snapshots (spec 031) until H15 provides them.
        if let Some(snapshots) = r.get::<ever_one_deploy_api::pipeline::Snapshots>() {
            snapshots
                .install(Arc::new(snapshot::shared()))
                .map_err(|e| PluginError::init(MANIFEST.id, e))?;
        }
        Ok(())
    }

    fn register(&self, _registrar: &mut Registrar<'_>) -> PluginResult<Vec<Registration>> {
        Ok(Vec::new())
    }
}

#[cfg(test)]
mod tests {
    use ever_one_deploy_api::pipeline::Builds;
    use ever_one_deploy_api::{DeployTargets, DeploymentReports};
    use ever_one_http_api::PublicUrl;
    use ever_one_plugin_api::{Plugin as _, PluginContext, Resources};

    use super::{FakeDeployPlugin, MANIFEST};

    /// Switched on, the fake takes the deploy targets' `fake` and the
    /// `Builds` slot, and a builder in that slot turns off previews' up-front refusal of an
    /// untrusted registry. So on an installation whose public URL is not this machine its `init`
    /// is refused, naming its switch, and it takes neither. On a loopback installation (the
    /// forms `ever-one loadtest` takes) it starts and takes both.
    #[tokio::test]
    async fn the_fake_takes_the_builds_slot_on_loopback_installations_only() {
        let on = serde_json::json!({ "enabled": true });
        for (public_url, starts) in [
            ("https://one.example.com", false),
            ("http://127.0.0.1@one.example.com", false),
            ("http://localhost:8970", true),
            ("http://127.0.0.1:8970", true),
            ("http://[::1]:8970", true),
            ("http://one.localhost:8970", true),
        ] {
            let targets = DeployTargets::new();
            let builds = Builds::new();
            let resources = Resources::new()
                .with(PublicUrl(public_url.into()))
                .with(DeploymentReports::new())
                .with(targets.clone())
                .with(builds.clone());
            let cx = PluginContext::with_resources(MANIFEST.id, on.clone(), resources);
            let started = FakeDeployPlugin::new().init(&cx).await;
            if starts {
                assert!(started.is_ok(), "{public_url}: {started:?}");
            } else {
                let refused = started.unwrap_err().to_string();
                for part in [
                    "deploy-fake",
                    "loopback installations only",
                    "ONE_DEPLOY_FAKE",
                ] {
                    assert!(refused.contains(part), "{public_url}: {part}: {refused}");
                }
            }
            assert_eq!(
                builds.builder().is_ok(),
                starts,
                "{public_url}: the builds slot"
            );
            assert_eq!(
                targets.get("fake").is_some(),
                starts,
                "{public_url}: the target"
            );
        }
    }
}
