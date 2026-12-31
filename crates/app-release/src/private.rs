//! Private App releases on a workspace node or an attached cluster.
//!
//! The operator chooses the placement. Only the authenticated document can
//! supply the process, its readiness path and the requested gateway rights.
//! This path never hands a private route to the ordinary public deploy flow.

mod target;
#[cfg(any(test, feature = "testing"))]
pub mod testing;
#[cfg(test)]
mod tests;

use super::Authenticated;
use anyhow::{Context as _, Result, ensure};
use ever_app_package::PackageForm;
use ever_app_spec::{AppPlace, rights_of};
use ever_one_app_gateway_api::{
    Access, AppRef, AppRoute, AppSignIn, AppUpstream, DefaultAccess, Form, GatewayMode,
    GatewayWish, Place, apps::ReleaseReview,
};
use ever_one_deploy_api::workload::{
    Workload, canonical_json, sha256, valid_digest, valid_host_name,
};
use ever_one_deploy_api::workload_target::{Subject, TargetHealth, TargetKind, TargetRow};
use serde_json::{Value, json};

pub use target::{
    Approval, Authority, Deployment, ObservedTarget, Pending, PublisherProof, Reviewed, Target,
};

/// Server-resolved placement of one resource under the release program's leases.
/// These values must not come from a package, browser or process environment.
pub struct Destination<'a> {
    /// Installed, independently verified gateway.
    pub wish: &'a GatewayWish,
    /// Registered target of the workspace.
    pub target: &'a TargetRow,
    /// Resource and environment IDs under the deployment lease.
    pub subject: &'a Subject,
    /// Assigned App ID and logical environment.
    pub app: &'a AppRef,
    /// Expected package name in the operator's reservation.
    pub name: &'a str,
    /// The reserved, verified application host.
    pub host: &'a str,
    /// The durable deployment program.
    pub program: &'a str,
}

/// A single authenticated candidate. Only the signed release reader constructs this.
pub struct Candidate<'a> {
    destination: Destination<'a>,
    release: &'a Authenticated,
    workload: Workload,
    access: Access,
    rights: Vec<ever_app_spec::Right>,
    health: String,
}

fn allowed(value: &Value, fields: &[&str]) -> Result<()> {
    ensure!(
        value.as_object().is_some_and(|o| o
            .keys()
            .all(|k| k.starts_with("x-") || fields.contains(&k.as_str()))),
        "private release requires unsupported settings"
    );
    Ok(())
}

fn access(spec: &Value) -> Result<Access> {
    let Some(value) = spec.get("access") else {
        return Ok(Access::default());
    };
    allowed(
        value,
        &[
            "default",
            "roles",
            "signIn",
            "adminsMayOpen",
            "publicRoutes",
        ],
    )?;
    if let Some(sign_in) = value.get("signIn") {
        allowed(sign_in, &["mode"])?;
        ensure!(
            sign_in["mode"] == "identity",
            "private App requires signed identity"
        );
    }
    let mut options = value.clone();
    let obj = options.as_object_mut().context("missing access settings")?;
    obj.remove("signIn");
    obj.retain(|name, _| !name.starts_with("x-"));
    if let Some(roles) = obj.get_mut("roles") {
        for role in roles.as_array_mut().context("invalid roles")? {
            allowed(role, &["name", "description"])?;
            *role = role["name"].clone();
        }
    }
    let access: Access = serde_json::from_value(options)?;
    ensure!(
        access.default != DefaultAccess::Public && access.public_routes.is_empty(),
        "expected a private App with no public paths"
    );
    Ok(access)
}

fn process(spec: &Value, image: &str, host: &str) -> Result<(Workload, String)> {
    let (registry, rest) = image.split_once('/').context("missing image registry")?;
    let (repository, digest) = rest.split_once('@').context("missing image digest")?;
    let (name, port, replicas, health) = match spec.get("components") {
        None => ("web", 8080, 1, "/"),
        Some(value) => {
            let [component] = value
                .as_array()
                .context("expected web component")?
                .as_slice()
            else {
                anyhow::bail!("private App requires a single web component")
            };
            allowed(component, &["name", "role", "port", "replicas", "probes"])?;
            ensure!(component["role"] == "web", "expected web component");
            let health = if let Some(probes) = component.get("probes") {
                allowed(probes, &["readiness"])?;
                allowed(&probes["readiness"], &["http"])?;
                probes["readiness"]["http"]
                    .as_str()
                    .context("expected HTTP readiness")?
            } else {
                "/"
            };
            (
                component["name"]
                    .as_str()
                    .context("missing component name")?,
                component["port"].as_u64().context("missing web port")?,
                component["replicas"].as_u64().unwrap_or(1),
                health,
            )
        }
    };
    ensure!(
        replicas > 0
            && health.starts_with('/')
            && !health.contains("//")
            && !health.split('/').any(|p| matches!(p, "." | ".."))
            && health
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"/-_~.".contains(&b)),
        "expected a running process and a plain HTTP readiness path"
    );
    let workload: Workload = serde_json::from_value(json!({
        "processes":[{"name":name,"image":{"registry":registry,"repository":repository,"digest":digest},
            "ports":[{"name":"http","port":port}],"replicas":replicas,
            "probes":{"readiness":{"kind":"http","port":"http","path":health}}}],
        "routes":[{"name":"web","hosts":[host],"process":name,"port":"http","auth":"app"}]
    }))?;
    ensure!(workload.problems().is_empty(), "invalid private workload");
    Ok((workload, health.into()))
}

fn check_destination(d: &Destination<'_>) -> Result<()> {
    let w = d.wish;
    ensure!(
        w.mode == GatewayMode::On
            && w.form == Form::Server
            && w.place == Place::Yours
            && w.target == d.target.id
            && w.workspace == d.subject.workspace
            && w.workspace == d.app.workspace
            && d.target.workspace == Some(w.workspace)
            && d.target.health == TargetHealth::Healthy
            && matches!(d.target.kind, TargetKind::Node | TargetKind::Kubernetes)
            && valid_digest(&w.digest)
            && w.gateway.starts_with("gtw_")
            && d.app.app.starts_with("app_")
            && !d.app.environment.trim().is_empty()
            && d.subject.resource.starts_with("res_")
            && d.subject.environment.starts_with("env_")
            && d.subject
                .project
                .parse::<ever_one_core::ProjectId>()
                .is_ok()
            && !d.program.trim().is_empty()
            && d.host != w.home_host
            && valid_host_name(d.host)
            && d.host.contains('.'),
        "expected an active private gateway and a healthy, matching workspace placement"
    );
    Ok(())
}

impl Authenticated {
    /// Lower an authenticated, digest-pinned container into a private deployment.
    ///
    /// # Errors
    /// Unsupported rights, forms, runtime options, components, targets or gateway settings.
    pub fn private_container<'a>(&'a self, d: Destination<'a>) -> Result<Candidate<'a>> {
        check_destination(&d)?;
        let details = self.details();
        ensure!(
            details.config.form == PackageForm::Container && details.config.name == d.name,
            "expected the reserved, signed container App"
        );
        let spec = &details.spec;
        allowed(
            spec,
            &[
                "kind",
                "appSpecVersion",
                "source",
                "blueprint",
                "license",
                "display",
                "build",
                "catalog",
                "runtime",
                "components",
                "access",
            ],
        )?;
        if let Some(runtime) = spec.get("runtime") {
            allowed(runtime, &["form"])?;
            ensure!(
                runtime["form"] == "container",
                "expected a single container form"
            );
        }
        let access = access(spec)?;
        let (workload, health) = process(
            spec,
            details.image.as_deref().context("missing signed image")?,
            d.host,
        )?;
        let doc = ever_one_app_document::read_bytes(&details.document)
            .value
            .context("missing signed document")?;
        let rights = rights_of(
            &doc,
            AppPlace {
                target: Some(d.target.kind.as_str()),
                environment: Some(&d.app.environment),
            },
        );
        Ok(Candidate {
            destination: d,
            release: self,
            workload,
            access,
            rights,
            health,
        })
    }
}

impl<'a> Candidate<'a> {
    /// Original immutable placement from the operator.
    #[must_use]
    pub const fn destination(&self) -> &Destination<'a> {
        &self.destination
    }

    /// The entire workload including its exact private route.
    #[must_use]
    pub const fn workload(&self) -> &Workload {
        &self.workload
    }

    /// Digest that the target and signed health orders must agree on.
    #[must_use]
    pub fn version(&self) -> &str {
        self.release.envelope_digest()
    }

    /// Resolve and bind a private adapter using the trusted installation
    /// that was matched to this candidate. This operation is read-only.
    ///
    /// # Errors
    /// A missing host, changed installation or invalid private rendering.
    pub async fn plan(
        self,
        hosts: &ever_one_app_target_api::PrivateAppHosts,
        installation: &ever_one_app_target_api::Installation,
    ) -> Result<
        Deployment<ever_one_app_target_api::Bound>,
        ever_one_deploy_api::workload_target::TargetError,
    > {
        use ever_one_deploy_api::workload_target::TargetError;
        let d = self.destination();
        if &installation.wish != d.wish {
            return Err(TargetError::Invalid("gateway installation changed".into()));
        }
        let target = hosts
            .plan(ever_one_app_target_api::Request {
                installation,
                target: d.target,
                subject: d.subject,
                app: d.app,
                workload: self.workload(),
                version: self.version(),
            })
            .await?;
        self.bind(target).map_err(|_| {
            TargetError::Invalid("private adapter did not bind to the signed release".into())
        })
    }

    /// Bind an adapter's validated plan and its version-specific endpoint.
    /// The adapter owns the rendered configuration and supplies its fingerprint.
    ///
    /// # Errors
    /// An endpoint incompatible with this kind of target or a missing settings digest.
    pub fn bind<T: Target>(self, target: T) -> Result<Deployment<T>> {
        let d = self.destination;
        let upstream = target.upstream();
        let fingerprint = target.fingerprint();
        ensure!(
            valid_digest(&fingerprint)
                && match (&upstream, d.target.kind) {
                    (AppUpstream::Port(port), TargetKind::Node) =>
                        *port == self.workload.processes[0].ports[0].port,
                    (AppUpstream::Service(service), TargetKind::Kubernetes) => !service.is_empty(),
                    _ => false,
                },
            "private endpoint does not match the placement"
        );
        let route = AppRoute {
            app: d.app.clone(),
            target: d.target.id.clone(),
            resource: Some(d.subject.resource.clone()),
            host: d.host.into(),
            upstream,
            access: self.access,
            rights: self.rights,
            sign_in: AppSignIn::default(),
            closed_paths: vec![],
            check_paths: vec![self.health],
        };
        let details = self.release.details();
        let review = ReleaseReview {
            environment_id: d.subject.environment.clone(),
            program: d.program.into(),
            package: details.digest.clone(),
            envelope: self.release.envelope_digest().into(),
        };
        let approval = Approval {
            repository: self.release.repository().into(),
            publisher: self.release.publisher_digest().into(),
            document: self.release.document_digest().into(),
            package: details.digest.clone(),
            envelope: review.envelope.clone(),
            tag: details.tag.clone(),
            name: d.name.into(),
            program: d.program.into(),
            gateway: d.wish.clone(),
            route,
            subject: d.subject.clone(),
            image: details.image.clone().context("missing image")?,
            target_kind: d.target.kind,
            placement: placement_digest(d.target),
            rendered: fingerprint,
            workload: sha256(&self.workload.canonical_json()),
        };
        Ok(Deployment::new(
            approval,
            review,
            target,
            self.release.signature.clone(),
        ))
    }
}

/// Pin the target fields used for private placement. Recompute from the live
/// directory entry before every action and check health independently.
#[must_use]
pub fn placement_digest(target: &TargetRow) -> String {
    digest(&json!([
        target.id,
        target.kind,
        target.workspace,
        target.config,
        target.labels,
        target.addresses
    ]))
}

/// Digest of canonical target settings without exposing any raw settings.
#[must_use]
pub fn digest(value: &Value) -> String {
    sha256(&canonical_json(value))
}
