//! Private apps on an apply-mode cluster. The route and the app always have different
//! backends. Only a signed policy can point the gateway at the candidate Service.
//! Namespace names and selectors are derived here, outside the app's workload.

mod install;

use crate::objects::Object;
use crate::routes::{self, RouteApi};
use crate::standard::{self, Context, Owner, Refusals, Security};
use crate::tls::Tls;
use ever_one_deploy_api::workload::{
    Exposure, ImageRef, ProbeKind, Protocol, RouteAuth, Workload, canonical_json, sha256,
    valid_digest, valid_host_name, valid_name,
};
use serde_json::{Value, json};

pub use install::{Gateway, Installation};

pub(crate) const FRONT: &str = "ever-app-gateway";
pub(crate) const FRONT_PORT: u16 = 8080;
const SERVICES: &str = "ever-app-services";
const SERVICES_PORT: u16 = 8081;
const PEER: &str = "one.ever.co/app-gateway";
const PROBE: &str = "one.ever.co/isolation-probe";
const NS: &str = "kubernetes.io/metadata.name";
const NETWORK: &str = "ever-app-isolation";

fn refuse(reason: &str) -> Refusals {
    vec![reason.to_owned()]
}

fn exact_host(host: &str) -> bool {
    host.contains('.')
        && valid_host_name(host)
        && host
            .split('.')
            .all(|label| !label.starts_with('-') && !label.ends_with('-'))
        && host
            .rsplit('.')
            .next()
            .is_some_and(|label| label.bytes().any(|c| c.is_ascii_alphabetic()))
}

fn pinned(image: &ImageRef) -> bool {
    valid_digest(&image.digest)
        && !image.registry.is_empty()
        && !image.repository.is_empty()
        && image.registry.bytes().all(|c| {
            c.is_ascii_lowercase() || c.is_ascii_digit() || matches!(c, b'-' | b'.' | b':')
        })
        && image.repository.split('/').all(|part| {
            !matches!(part, "" | "." | "..")
                && part.bytes().all(|c| {
                    c.is_ascii_lowercase() || c.is_ascii_digit() || matches!(c, b'-' | b'.' | b'_')
                })
        })
}

fn suffix(value: &Value) -> String {
    sha256(&canonical_json(value))[7..39].to_owned()
}

fn object(value: Value) -> Result<Object, Refusals> {
    Object::from_body(value).ok_or_else(|| refuse("invalid private Kubernetes object"))
}

/// Bind only the normal workloads role, to One's installed account, in a managed
/// private namespace. The adapter verifies its own identity before creating this.
///
/// # Errors
/// The object is outside a gateway or private app namespace.
pub fn role_binding(ns: &str, role: &str, account: &str, system: &str) -> Result<Object, Refusals> {
    if !(ns.starts_with("eo-private-") || ns.starts_with("eo-gateway-"))
        || ![ns, role, account, system]
            .into_iter()
            .all(|s| valid_host_name(s) && !s.contains('.'))
    {
        return Err(refuse("invalid private workload role binding"));
    }
    object(json!({
        "apiVersion":"rbac.authorization.k8s.io/v1","kind":"RoleBinding",
        "metadata":{"name":role,"namespace":ns},
        "roleRef":{"apiGroup":"rbac.authorization.k8s.io","kind":"ClusterRole","name":role},
        "subjects":[{"kind":"ServiceAccount","name":account,"namespace":system}]
    }))
}

/// A release has its own immutable Service, Deployment and selectors. A later release
/// can coexist with the serving one, and its route can never select an app pod.
#[derive(Debug, Clone)]
pub struct Candidate {
    /// The home route that signs visitors in.
    pub home_route: Object,
    /// The restricted namespace, separate from ordinary ingress-enabled workloads.
    pub namespace: Object,
    /// The only ingress policy in this namespace.
    pub isolation: Object,
    /// The app's process and internal Service.
    pub resources: Vec<Object>,
    /// A named grant of the gateway front Service for `HTTPRoute` only.
    pub grant: Option<Object>,
    /// The public TLS route. Its only backend is the gateway.
    pub route: Object,
    /// The candidate's policy address.
    pub upstream: String,
    /// A path explicitly selected in the readiness probe.
    pub health: String,
    /// The single host in the app policy.
    pub host: String,
    /// The exact release digest to probe.
    pub release: String,
    port: u16,
    service: String,
}

fn private_process(workload: &Workload) -> Result<(&str, u16), Refusals> {
    let ([process], [route]) = (workload.processes.as_slice(), workload.routes.as_slice()) else {
        return Err(refuse(
            "a private release requires one process and one app route",
        ));
    };
    if !workload.problems().is_empty()
        || !workload.cluster_objects.is_empty()
        || !workload.l4_routes.is_empty()
        || workload.internal_host.is_some()
        || workload.render.is_some()
        || !workload.depends_on.is_empty()
        || process.autoscale.is_some()
        || process.runtime.is_some()
        || process.singleton
        || process.metrics.is_some()
        || !(1..=32).contains(&process.replicas)
        || !pinned(&process.image)
        || !valid_name(&route.name)
        || route.auth != RouteAuth::App
        || route.path != "/"
        || !matches!(route.hosts.as_slice(),[host] if exact_host(host))
    {
        return Err(refuse(
            "private apps require one pinned, replicated HTTP process and one exact host with auth: app",
        ));
    }
    let ([port], Some(probe)) = (process.ports.as_slice(), process.probes.readiness.as_ref())
    else {
        return Err(refuse("one port and an HTTP readiness probe are required"));
    };
    let path = probe.path.as_deref().unwrap_or("/");
    if port.expose == Exposure::None
        || port.protocol != Protocol::Tcp
        || port.port == 0
        || probe.kind != ProbeKind::Http
        || probe.port.as_ref().is_some_and(|p| p != &port.name)
        || !path.starts_with('/')
        || path.contains("//")
        || path.split('/').any(|p| matches!(p, "." | ".."))
        || !path
            .bytes()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, b'/' | b'-' | b'_' | b'.' | b'~'))
    {
        return Err(refuse(
            "private apps need one HTTP port and a plain readiness path",
        ));
    }
    Ok((path, port.port))
}

impl Installation {
    fn home_route(&self, cx: &Context, workload: &Workload) -> Result<Object, Refusals> {
        let mut home = Context::new(
            &self.namespace.name,
            Owner {
                workspace: self.workspace.clone(),
                project: self.namespace.name.clone(),
                environment: "gateway".into(),
                resource: "ever-app-gateway".into(),
                instance: None,
            },
        );
        home.route_api.clone_from(&cx.route_api);
        home.tls.clone_from(&cx.tls);
        let home_path = serde_json::from_value(json!({
            "name":"home","hosts":[self.home],"process":"gateway","port":"front","auth":"app"
        }))
        .map_err(|_| refuse("invalid gateway home route"))?;
        object(routes::gated(
            workload,
            &home_path,
            &home,
            &self.namespace.name,
            &self.listener,
        )?)
    }

    /// Render a private candidate on the target's placement, route API and TLS settings.
    /// No user-supplied namespace, selector, Service or pod spec is accepted.
    ///
    /// # Errors
    /// Invalid release binding, unsupported workload, or an insecure route.
    pub fn candidate(
        &self,
        cx: &Context,
        workload: &Workload,
        release: &str,
    ) -> Result<Candidate, Refusals> {
        let (health, port) = private_process(workload)?;
        let route = &workload.routes[0];
        let host = &route.hosts[0];
        if !valid_digest(release)
            || cx.owner.workspace != self.workspace
            || host == &self.home
            || !cx.secret_env.is_empty()
            || cx.security != Security::Restricted
        {
            return Err(refuse(
                "release digest, workspace, host or pod security mismatch",
            ));
        }
        let namespace = app_namespace(&cx.owner, &self.namespace.name)?;
        let mut routed = cx.clone();
        routed.namespace.clone_from(&namespace.name);
        // Keep route identity stable over releases and distinct in the gateway's namespace.
        routed.owner.resource = format!("app-{}", suffix(&json!([namespace.name, host])));
        if let RouteApi::Gateway { namespace, name } = &cx.route_api {
            if !valid_name(namespace) || !valid_name(name) || !valid_name(&self.listener) {
                return Err(refuse("a private route needs a named HTTPS listener"));
            }
        } else if !matches!(&cx.tls,Tls::ClusterIssuer(issuer) if valid_host_name(issuer)) {
            return Err(refuse("a private Ingress needs a ClusterIssuer"));
        }
        let home_route = self.home_route(cx, workload)?;
        let mut route = routes::gated(
            workload,
            route,
            &routed,
            &self.namespace.name,
            &self.listener,
        )?;
        let grant = if matches!(cx.route_api, RouteApi::Gateway { .. }) {
            Some(object(json!({
                "apiVersion":"gateway.networking.k8s.io/v1","kind":"ReferenceGrant",
                "metadata":{"namespace":self.namespace.name,"name":routed.resource_name()},
                "spec":{
                    "from":[{"group":"gateway.networking.k8s.io","kind":"HTTPRoute","namespace":namespace.name}],
                    "to":[{"group":"","kind":"Service","name":FRONT}]
                }
            }))?)
        } else {
            None
        };
        // The entire workload, including its health and environment, participates in the
        // immutable name. No update to a staged release can redirect the active Service.
        let mut serving = routed;
        serving.owner.resource = format!("app-{}", suffix(&json!([release, workload])));
        serving.release = Some(release.into());
        let mut internal = workload.clone();
        internal.routes.clear();
        let process = &mut internal.processes[0];
        process.ports[0].expose = Exposure::Internal;
        let service = standard::process_object_name(&serving, &process.name);
        let upstream = format!("http://{service}.{}:{port}", namespace.name);
        let resources = standard::render(&internal, &serving)?.objects().to_vec();
        let mut egress =
            crate::policy::network_policy(&namespace.name, &[], &[])["spec"]["egress"].clone();
        if let Some(allow) = egress.as_array_mut() {
            allow.push(
                json!({"to":[{"namespaceSelector":{"matchLabels":{NS:self.namespace.name}},
                "podSelector":{"matchLabels":{PEER:"server"}}}],
                "ports":[{"protocol":"TCP","port":SERVICES_PORT}]}),
            );
        }
        let isolation = object(json!({
            "apiVersion":"networking.k8s.io/v1","kind":"NetworkPolicy",
            "metadata":{"name":NETWORK,"namespace":namespace.name},
            "spec":{"podSelector":{},"policyTypes":["Ingress","Egress"],"egress":egress,"ingress":[{"from":[
                {"namespaceSelector":{"matchLabels":{NS:self.namespace.name}},
                 "podSelector":{"matchLabels":{PEER:"server"}}}
            ]}]}
        }))?;
        route["metadata"]["labels"][PEER] = json!(self.namespace.name);
        Ok(Candidate {
            namespace,
            home_route,
            isolation,
            resources,
            grant,
            route: object(route)?,
            upstream,
            health: health.into(),
            host: host.clone(),
            release: release.into(),
            service,
            port,
        })
    }
}

fn app_namespace(owner: &Owner, gateway: &str) -> Result<Object, Refusals> {
    let name = format!(
        "eo-private-{}",
        suffix(&json!([
            gateway,
            owner.workspace,
            owner.project,
            owner.environment,
            owner.resource,
            owner.instance
        ]))
    );
    let mut body = standard::namespace(&name, owner, Security::Restricted);
    body["metadata"]["labels"][PEER] = json!(gateway);
    object(body)
}
