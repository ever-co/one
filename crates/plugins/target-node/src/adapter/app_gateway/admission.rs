//! Bind the policy, images, verified domains and two TLS scopes before sending
//! any task to the agent. A home route has no application upstream.

use base64::{Engine as _, engine::general_purpose::URL_SAFE_NO_PAD};
use ever_one_deploy_api::workload::{
    Exposure, ProbeKind, Protocol, Route, valid_digest, valid_host_name, valid_name,
};
use ever_one_edge_api::{Auth, EdgeNames, EdgeState, HttpRoute, Tls, Upstream};
use ever_one_node_proto::gateway::GatewayScope;
use serde_json::{Value, json};

use super::{
    PrivateRelease, Subject, TargetError, TargetKind, TargetRow, Workload, invalid, waiting,
};
use crate::{compile, edge};

fn exact_host(host: &str) -> bool {
    valid_host_name(host)
        && host.contains('.')
        && host
            .split('.')
            .all(|label| !label.starts_with('-') && !label.ends_with('-'))
        && host
            .rsplit('.')
            .next()
            .is_some_and(|label| label.bytes().any(|b| b.is_ascii_alphabetic()))
}

fn public_key(key: &Value) -> bool {
    key.as_object().is_some_and(|map| map.len() == 4)
        && key["kty"] == "EC"
        && key["crv"] == "P-256"
        && ["x", "y"].iter().all(|coordinate| {
            key[coordinate].as_str().is_some_and(|text| {
                URL_SAFE_NO_PAD
                    .decode(text)
                    .is_ok_and(|bytes| bytes.len() == 32)
            })
        })
}

fn identifier(value: &str) -> bool {
    (1..=128).contains(&value.len())
        && value
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-'))
}

fn image(reference: &str) -> bool {
    let Some((name, digest)) = reference.split_once('@') else {
        return false;
    };
    let Some((registry, repository)) = name.split_once('/') else {
        return false;
    };
    valid_digest(digest)
        && !registry.is_empty()
        && registry.bytes().all(|c| {
            c.is_ascii_lowercase() || c.is_ascii_digit() || matches!(c, b'-' | b'.' | b':')
        })
        && repository.split('/').all(|part| {
            !matches!(part, "" | "." | "..")
                && part.bytes().all(|c| {
                    c.is_ascii_lowercase() || c.is_ascii_digit() || matches!(c, b'-' | b'.' | b'_')
                })
        })
}

pub(super) fn placement(
    target: &TargetRow,
    release: &PrivateRelease<'_>,
) -> Result<(), TargetError> {
    use ever_one_app_gateway_api::{Form, GatewayMode, Place};
    let wish = release.wish;
    let config = &release.gateway.config;
    let invalid_subject = |s: &Subject| {
        s.workspace != wish.workspace
            || ![&s.project, &s.environment, &s.resource]
                .iter()
                .all(|id| identifier(id))
            || s.instance.as_ref().is_some_and(|i| !identifier(i))
    };
    if target.kind != TargetKind::Node
        || target.workspace != Some(wish.workspace)
        || target.id != wish.target
        || !identifier(&target.id)
        || wish.mode != GatewayMode::On
        || wish.form != Form::Server
        || wish.place != Place::Yours
        || release.gateway.refusal().is_some()
        || !image(&release.gateway.digest)
        || release.gateway.image_digest() != Some(wish.digest.as_str())
        || config.gateway != wish.gateway
        || config.workspace != format!("wks_{}", wish.workspace)
        || config.home != wish.home_host
        || !exact_host(&wish.home_host)
        || wish.policy_key.as_object() != Some(&config.pin.key)
        || !public_key(&wish.policy_key)
        || invalid_subject(release.subject)
        || invalid_subject(release.home)
        || compile::scope(release.subject) == compile::scope(release.home)
        || release.app.workspace != wish.workspace
        || !identifier(&release.app.app)
        || !release.app.app.starts_with("app_")
        || release.app.environment.trim().is_empty()
        || !valid_digest(release.version)
    {
        return Err(invalid(
            "the private release, gateway and workspace node do not agree",
        ));
    }
    Ok(())
}

pub(super) struct Scope {
    pub subject: Subject,
    pub workload: Workload,
    template: HttpRoute,
}

fn private_route(name: &str, host: &str, process: &str, port: &str) -> Result<Route, TargetError> {
    serde_json::from_value(
        json!({"name":name,"hosts":[host],"process":process,"port":port,"auth":"app"}),
    )
    .map_err(|_| invalid("invalid private HTTP route"))
}

fn process(workload: &Workload) -> Result<(&str, u16), TargetError> {
    let ([process], [route]) = (workload.processes.as_slice(), workload.routes.as_slice()) else {
        return Err(invalid(
            "a private release needs one process and one app route",
        ));
    };
    let ([host], [port], Some(probe)) = (
        route.hosts.as_slice(),
        process.ports.as_slice(),
        process.probes.readiness.as_ref(),
    ) else {
        return Err(invalid(
            "one host, one TCP port and HTTP readiness are required",
        ));
    };
    if !workload.cluster_objects.is_empty()
        || !workload.l4_routes.is_empty()
        || !workload.jobs.is_empty()
        || !workload.volumes.is_empty()
        || !workload.depends_on.is_empty()
        || workload.internal_host.is_some()
        || !process.files.is_empty()
        || !process.mounts.is_empty()
        || process.runtime.is_some()
        || process.metrics.is_some()
        || process.singleton
        || process.probes.startup.is_some()
        || process.resources.gpu.is_some()
        || !(1..=32).contains(&process.replicas)
        || !image(&process.image.reference())
        || !valid_name(&route.name)
        || !exact_host(host)
        || route != &private_route(&route.name, host, &process.name, &port.name)?
    {
        return Err(invalid(
            "private nodes require a pinned, dedicated HTTP process and one exact app route",
        ));
    }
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
        return Err(invalid("invalid app port or readiness path"));
    }
    Ok((path, port.port))
}

pub(super) fn routes(
    release: &PrivateRelease<'_>,
) -> Result<([Scope; 2], String, u16), TargetError> {
    let (path, port) = process(release.workload)?;
    let spec = &release.workload.routes[0];
    let home = &release.wish.home_host;
    if spec.hosts[0] == *home {
        return Err(invalid("the app cannot own its gateway's home host"));
    }
    let mut front = HttpRoute::new(edge::route_id(release.home, "home"), &[home], vec![]);
    front.auth = Auth::App {
        app: release.wish.gateway.clone(),
    };
    let mut app = HttpRoute::new(
        edge::route_id(release.subject, &spec.name),
        &[&spec.hosts[0]],
        vec![Upstream {
            process: edge::process_key(release.subject, &spec.process),
            port,
            address: None,
        }],
    );
    app.auth = Auth::App {
        app: release.app.app.clone(),
    };
    let home_workload = Workload {
        routes: vec![private_route("home", home, "gateway", "front")?],
        ..Workload::default()
    };
    Ok((
        [
            Scope {
                subject: release.home.clone(),
                workload: home_workload,
                template: front,
            },
            Scope {
                subject: release.subject.clone(),
                workload: release.workload.clone(),
                template: app,
            },
        ],
        path.to_owned(),
        port,
    ))
}

impl Scope {
    pub(super) fn host(&self) -> &str {
        &self.template.hosts[0]
    }

    pub(super) async fn state(
        &self,
        names: &EdgeNames,
    ) -> Result<(GatewayScope, EdgeState), TargetError> {
        let name = &self.workload.routes[0].name;
        let owner = edge::owner(&self.subject, name);
        let hosts = &self.template.hosts;
        let unavailable = |_| waiting("cannot verify the private domain or its TLS settings");
        let known = names.hosts(&owner, hosts).await.map_err(unavailable)?;
        if !known.refused.is_empty()
            || !known.served().contains(&hosts[0])
            || names
                .maintenance(&owner)
                .await
                .map_err(unavailable)?
                .is_some()
        {
            return Err(invalid(
                "the exact private host must be verified, bound and enabled",
            ));
        }
        let (routes, certificates) =
            edge::node_routes(names, self.subject.workspace, &self.template, hosts, false)
                .await
                .map_err(unavailable)?;
        let rules = names.host_rules(&owner, hosts).await.map_err(unavailable)?;
        let routes = edge::with_host_rules(routes, &rules);
        if !matches!(routes.as_slice(),[r] if r.host_redirect.is_none() && r.hosts==*hosts
            && matches!(r.tls,Tls::Acme|Tls::Certificate{..}))
            || certificates.iter().any(|c| !c.deliver_to.is_empty())
        {
            return Err(invalid(
                "a private host requires a single direct TLS route without redirects",
            ));
        }
        let check = GatewayScope {
            scope: compile::scope(&self.subject),
            route: json!(routes[0]),
        };
        let state = EdgeState {
            generation: super::super::generation(0),
            http_routes: routes,
            l4_routes: vec![],
            certificates,
            settings: names.settings().map_err(unavailable)?,
        };
        Ok((check, state))
    }
}
