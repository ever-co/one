//! Explicit placement for an unlisted, public static release. No ambient default target.
//! An existing project owns the development environment. The platform owns creation, the
//! build, any route and the rollout. Creating a project, paying for capacity or granting
//! access is outside this flow.
mod report;
pub(super) use report::report;

use std::io::IsTerminal as _;

use anyhow::{Context as _, Result, ensure};
use ever_one_resources_api::model::valid_resource_name;
use serde_json::{Value, json};
use sha2::{Digest as _, Sha256};

use super::{Confirmation, Delivery, Snapshot, bind, field, get, invoke, platform, send};

pub(super) async fn request(action: &str, body: Value) -> Result<Value> {
    let (ok, data) = invoke(action, &body).await.map_err(|_| {
        anyhow::anyhow!("could not confirm {action}; inspect the project before retrying")
    })?;
    ensure!(
        ok,
        "platform refused {action}; check project, target and permissions"
    );
    Ok(data)
}

pub(super) fn hash(value: &Value) -> Result<String> {
    Ok(hex::encode(Sha256::digest(serde_json::to_vec(value)?)))
}

/// Public destination details shown before authorizing a deployment. Configuration and
/// connection identifiers only contribute to the digest, never to terminal output.
#[derive(Debug, serde::Serialize, serde::Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub(super) struct Target {
    kind: String,
    pub(super) hash: String,
    gitops: Option<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    group: Option<String>,
}

impl Target {
    pub(super) async fn read(id: &str, group: Option<&str>) -> Result<Self> {
        Self::inspect(id, group)
            .await
            .map(|(placement, _)| placement)
    }

    async fn inspect(id: &str, group: Option<&str>) -> Result<(Self, Value)> {
        ensure!(
            id.starts_with("tgt_") && field(&json!(id)).is_ok(),
            "expected a One target id"
        );
        let dest = request("compute.targets.get", json!({"target":id})).await?;
        let kind = field(&dest["kind"])?;
        ensure!(
            dest["id"] == id
                && dest["scope"] == "workspace"
                && dest["config"].is_object()
                && !dest["created_at"].is_null()
                && ((matches!(kind.as_str(), "node" | "kubernetes" | "gitops")
                    && dest["health"] == "healthy")
                    || (kind == "fake"
                        && matches!(
                            url::Url::parse(&platform()?)?.host_str(),
                            Some("localhost" | "127.0.0.1" | "[::1]")
                        ))),
            "select a healthy workspace node, Kubernetes cluster or GitOps target"
        );
        let details = if kind == "gitops" {
            request("kubernetes.gitops_target", json!({"target":id})).await?
        } else {
            Value::Null
        };
        let gitops = (kind == "gitops")
            .then(|| gitops_plan(&dest, &details))
            .transpose()?;
        let mut digest = hash(&json!([
            id,
            kind,
            dest["config"],
            dest["created_at"],
            details
        ]))?;
        if let Some(name) = group {
            let pin = super::fleet::pin(name, &dest).await?;
            digest = hash(&json!([digest, pin]))?;
        }
        Ok((
            Self {
                kind,
                hash: digest,
                gitops,
                group: group.map(str::to_owned),
            },
            dest,
        ))
    }

    fn cluster(&self) -> bool {
        matches!(self.kind.as_str(), "kubernetes" | "gitops")
    }

    /// The empty host list in a Kubernetes Ingress is a catch-all.
    /// Only publish through existing, explicitly named routes.
    pub(super) fn exposure(&self, spec: &Value) -> Result<Option<String>> {
        if !self.cluster() {
            return Ok(None);
        }
        let Some(routes) = spec.get("routes") else {
            return Ok(Some("cluster internal".into()));
        };
        let mut hosts = std::collections::BTreeSet::new();
        for route in routes.as_array().context("missing cluster routes")? {
            let names = route["hosts"]
                .as_array()
                .filter(|v| !v.is_empty())
                .context("select a cluster route with explicit hosts")?;
            for host in names {
                let name = host
                    .as_str()
                    .filter(|s| {
                        s.contains('.')
                            && !s.contains('*')
                            && ever_one_deploy_api::workload::valid_host_name(s)
                    })
                    .context("select a cluster route with explicit hosts")?;
                hosts.insert(name);
            }
        }
        Ok(Some(if hosts.is_empty() {
            "cluster internal".into()
        } else {
            format!(
                "configured cluster routes for {}",
                hosts.into_iter().collect::<Vec<_>>().join(", ")
            )
        }))
    }

    pub(super) fn describe(&self, out: &mut Value) {
        out["targetKind"] = json!(self.kind);
        out["placementHash"] = json!(self.hash);
        if let Some(group) = &self.group {
            out["serverGroup"] = json!(group);
        }
        if let Some(view) = &self.gitops {
            out["gitops"] = view.clone();
        }
    }
}

fn gitops_plan(dest: &Value, details: &Value) -> Result<Value> {
    let safe = |key: &str| {
        details[key].as_str().is_some_and(|s| {
            s.len() <= 255 && !s.chars().any(char::is_control) && (key == "path" || !s.is_empty())
        })
    };
    let config = &dest["config"];
    ensure!(
        details["id"] == dest["id"]
            && details["scope"] == "workspace"
            && details["layout"] == "flat"
            && config["layout"] == "flat"
            && details["repository"] == config["repository"]
            && details["branch"] == config["branch"]
            && ["repository", "branch", "path", "host", "connection"]
                .into_iter()
                .all(safe)
            && matches!(
                details["controller"].as_str(),
                Some("argocd" | "flux" | "none")
            )
            && details["auto_merge"].is_boolean()
            && details.get("observer").is_some_and(|o| o.is_null()
                || (o.as_str().is_some_and(|s| s.starts_with("tgt_")) && field(o).is_ok())),
        "select a matching flat workspace GitOps target and review its controller settings"
    );
    Ok(json!({
        "host":details["host"], "repository":details["repository"], "branch":details["branch"],
        "path":details["path"], "layout":details["layout"], "controller":details["controller"],
        "autoMerge":details["auto_merge"], "observer":details["observer"]
    }))
}

struct Destination {
    project: String,
    environment: String,
    target: String,
    template: Value,
    placement: Target,
    existing: Option<String>,
}

impl Destination {
    async fn read(
        project: &str,
        target: &str,
        group: Option<&str>,
        app: &Snapshot,
        release: &Value,
    ) -> Result<Self> {
        ensure!(
            valid_resource_name(&app.name),
            "the release needs a valid resource name"
        );
        ensure!(
            !project.is_empty()
                && project.len() <= 100
                && project
                    .bytes()
                    .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == b'-'),
            "expected the app project's slug"
        );
        ensure!(
            target.starts_with("tgt_") && field(&json!(target)).is_ok(),
            "expected a One target id"
        );
        let project_view = request("projects.get", json!({"slug": project})).await?;
        ensure!(
            project_view["kind"] == "app" && project_view["slug"] == project,
            "select an existing One app project"
        );
        let envs = request("resources.environments.list", json!({"project":project})).await?;
        let env = envs
            .as_array()
            .and_then(|list| {
                list.iter().find(|e| {
                    e["name"] == "development"
                        && e["kind"] == "development"
                        && e["protected"] == false
                })
            })
            .context("an unprotected development environment is required")?;
        let placement = Target::read(target, group).await?;
        let origin = if release["source"] == "folder" {
            hash(&json!(["folder", release["folderId"]]))?
        } else {
            hash(&json!([
                release["repository"],
                release["publisherFingerprint"]
            ]))?
        };
        let (expose, routes) = if placement.cluster() {
            ("internal", json!([]))
        } else {
            (
                "public",
                json!([{"name":"web","process":"web","port":"http"}]),
            )
        };
        let mut requested = json!({"target":target});
        if let Some(name) = group {
            requested["constraints"] = json!({"group":name});
        }
        let template = json!({
            "project":project, "environment":"development", "kind":"app", "name":app.name,
            "labels":{"app-origin":&origin[..40]}, "placement":requested,
            "spec":{"build":{"strategy":"static","output_dir":"public","spa":app.index},
                "source":{"kind":"none"},
                "processes":[{"name":"web","ports":[{"name":"http","port":8080,"expose":expose}],
                    "probes":{"port":"http","readiness":"/"}}],
                "routes":routes}
        });
        let rows = request(
            "resources.list",
            json!({
                "project":project,"environment":"development","limit":500
            }),
        )
        .await?;
        let resources = rows.as_array().context("missing resources")?;
        let existing = resources
            .iter()
            .find(|r| r["name"] == app.name)
            .map(|r| field(&r["id"]))
            .transpose()?;
        ensure!(
            existing.is_some() || resources.len() < 500,
            "select an existing resource explicitly"
        );
        Ok(Self {
            project: field(&env["project_id"])?,
            environment: field(&env["id"])?,
            target: target.to_owned(),
            template,
            placement,
            existing,
        })
    }

    fn describe(&self, project: &str, release: &mut Value) {
        self.placement.describe(release);
        release["projectSlug"] = json!(project);
        release["exposure"] = json!(if self.placement.cluster() {
            "cluster internal on port 8080"
        } else {
            "public HTTP on port 8080"
        });
    }

    fn check(&self, resource: &Value) -> Result<()> {
        ensure!(
            resource["project_id"] == self.project
                && resource["environment_id"] == self.environment
                && resource["environment"] == "development"
                && resource["placement"] == self.template["placement"]
                && resource["labels"]["app-origin"] == self.template["labels"]["app-origin"],
            "a different resource or placement already uses this name; inspect it before using --resource"
        );
        let mut current = resource["spec"].clone();
        ensure!(current.is_object(), "missing resource settings");
        current["source"] = json!({"kind":"none"});
        ensure!(
            current == self.template["spec"],
            "the existing resource has custom settings; inspect it before using --resource"
        );
        Ok(())
    }
}

/// A local project is never allowed to take over a signed repository's destination.
/// Only an exact, reviewed plan can create the first binding on this machine.
pub(super) async fn folder(
    project: &str,
    target: Option<&str>,
    group: Option<&str>,
    approval: Option<&str>,
    plan: bool,
    json: bool,
) -> Result<i32> {
    use std::path::Path;
    super::protected_path()?;
    let app = super::snapshot().await?;
    ensure!(
        app.public_access && app.standard_output,
        "an App with explicit public access and prebuilt public/ files is required"
    );
    let root = std::env::current_dir()?.canonicalize()?;
    let id = hex::encode(Sha256::digest(root.as_os_str().as_encoded_bytes()));
    let mut digest = Sha256::new();
    digest.update(Sha256::digest(&app.document));
    for (name, data) in &app.files {
        digest.update(Sha256::digest(name.as_bytes()));
        digest.update(Sha256::digest(data));
    }
    let report = json!({
        "source":"folder", "folderId":id, "target":target, "name":app.name,
        "files":app.files.len(), "snapshot":format!("sha256:{}", hex::encode(digest.finalize()))
    });
    let delivery = Delivery {
        provenance: Some(report),
        receipts: Path::new(".ever").to_path_buf(),
        confirmation: Confirmation::Reviewed(approval),
        plan,
        json,
    };
    super::install(
        app,
        super::Destination::Project {
            project,
            target,
            group,
        },
        delivery,
    )
    .await
}

pub(super) async fn install(
    app: Snapshot,
    project: &str,
    target: &str,
    group: Option<&str>,
    mut delivery: Delivery<'_>,
) -> Result<i32> {
    let origin = platform()?;
    let release = delivery
        .provenance
        .as_mut()
        .context("missing release details")?;
    release["target"] = json!(target);
    let dest = Destination::read(project, target, group, &app, release).await?;
    if release["source"] == "folder" && std::path::Path::new(super::LINK).try_exists()? {
        let (link, _) = super::linked(&app).await?;
        ensure!(
            dest.existing.as_deref() == Some(&link.resource) && link.target == target,
            "folder is already linked to a different resource. Review the current link first"
        );
    }
    dest.describe(project, release);
    if let Some(id) = &dest.existing {
        let resource = get(id).await?;
        dest.check(&resource)?;
        let binding = bind(&app, &resource, origin).await?;
        ensure!(
            binding.destination == dest.placement,
            "target changed during review"
        );
        return send(app, binding, resource, &delivery).await;
    }
    let key = hash(&json!([
        "one-static-create-v1",
        origin,
        dest.project,
        dest.environment,
        dest.target,
        dest.placement.hash,
        dest.template,
        release
    ]))?;
    let pin = format!("sha256:{key}");
    let confirmed = match delivery.confirmation {
        Confirmation::Reviewed(expected) => {
            ensure!(
                expected.is_none_or(|value| value == pin),
                "release or destination changed; review a fresh dry run"
            );
            expected.is_some()
        }
        Confirmation::Linked(_) | Confirmation::Created => false,
    };
    let mut report = release.clone();
    report["planHash"] = json!(pin);
    report["state"] = json!("planned");
    report["project"] = json!(dest.project);
    report["platform"] = json!(origin);
    report["environment"] = json!("development");
    report["create"] = dest.template.clone();
    report["next"] = json!("Confirm creation and deployment with --approve-plan after review.");
    if delivery.plan || !delivery.json {
        delivery.show(&report)?;
    }
    if delivery.plan {
        return Ok(0);
    }
    if !crate::discovery_cli::confirmed(
        confirmed,
        !delivery.json && std::io::stdin().is_terminal(),
        &format!(
            "Create and deploy {} in {project}/development on {target} with the shown exposure?",
            app.name
        ),
        &mut std::io::stdin().lock(),
        &mut std::io::stderr(),
    )
    .unwrap_or(false)
    {
        report["state"] = json!("approval_required");
        delivery.show(&report)?;
        return Ok(6);
    }
    ensure!(
        Target::read(target, group).await? == dest.placement,
        "target changed during review"
    );
    let mut input = dest.template.clone();
    input["request_key"] = json!(key);
    let created = request("resources.create", input).await?;
    let resource = get(&field(&created["id"])?).await?;
    dest.check(&resource)?;
    ensure!(
        resource["generation"] == 1 && resource["spec"] == dest.template["spec"],
        "new resource changed before upload; review the destination"
    );
    let binding = bind(&app, &resource, origin).await?;
    ensure!(
        binding.destination == dest.placement,
        "target changed during review"
    );
    delivery.confirmation = Confirmation::Created;
    send(app, binding, resource, &delivery).await
}
