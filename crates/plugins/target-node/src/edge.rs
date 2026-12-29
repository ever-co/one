//! A workload's routes as its scope of the node's edge (spec 027 / H06, plan §2): one
//! [`HttpRoute`] per workload route, answering the route's generated host and the verified
//! domains bound to it ([`EdgeNames`]), reaching the route's process port through the agent's
//! readiness (the upstream is the process's key, `<environment>/<resource>/<process>`; the agent
//! resolves the ready replicas).

use ever_one_deploy_api::workload::{L4ProxyProtocol, L4RouteTls, Protocol, RouteAuth, Workload};
use ever_one_deploy_api::workload_target::{Subject, TargetRow};
use std::collections::BTreeMap;

use ever_one_edge_api::{
    Auth, BasicUser, CertificateBundle, DeliverTo, EdgeNames, EdgeSettings, EdgeState, HostRule,
    HttpRoute, L4Health, L4Protocol, L4Route, L4Tls, ProxyProtocol, RouteOwner, Serving, Tls,
    Upstream,
};

use crate::compile;

/// The route's id on the node: unique across the node's workloads.
#[must_use]
pub fn route_id(subject: &Subject, route: &str) -> String {
    format!("{}/{route}", compile::scope(subject))
}

/// What follows a workload route's id in the id of a node route serving some of its hosts with a
/// certificate One holds (decision 9).
const PROVIDED: char = '~';

/// Whether the node route `id` serves the workload route whose id is `base`: its own id, or one
/// of a certificate One holds for some of its hosts.
#[must_use]
pub fn of_route(id: &str, base: &str) -> bool {
    id == base
        || id
            .strip_prefix(base)
            .is_some_and(|rest| rest.starts_with(PROVIDED))
}

/// A workload route on the node (decision 9): `template` (its upstreams, path and limits) for
/// `hosts`, one node route per certificate One holds for some of them (`Tls::Certificate`, id
/// `<route>~<certificate>`), one per set of trusted ranges for the hosts served behind a proxy
/// (`terminated`, `Tls::UpstreamTerminated`, id `<route>~upstream`, then `~upstream-2`…; H06),
/// the others served by ACME on the node under the route's own id. A route whose
/// TLS is not the node's or One's (none, upstream-terminated) is not split.
#[must_use]
pub fn split(
    template: &HttpRoute,
    hosts: &[String],
    provided: &[CertificateBundle],
    terminated: &[(String, Vec<String>)],
) -> Vec<HttpRoute> {
    let mut whole = template.clone();
    whole.hosts = hosts.to_vec();
    if !matches!(template.tls, Tls::Acme | Tls::Certificate { .. }) {
        return vec![whole];
    }
    let mut acme = Vec::new();
    let mut by_certificate: BTreeMap<&str, Vec<String>> = BTreeMap::new();
    let mut behind: BTreeMap<&[String], Vec<String>> = BTreeMap::new();
    for h in hosts {
        if let Some((_, trusted)) = terminated.iter().find(|(x, _)| x == h) {
            behind
                .entry(trusted.as_slice())
                .or_default()
                .push(h.clone());
            continue;
        }
        match provided.iter().find(|c| c.hosts.iter().any(|x| x == h)) {
            Some(c) => by_certificate
                .entry(c.id.as_str())
                .or_default()
                .push(h.clone()),
            None => acme.push(h.clone()),
        }
    }
    let mut out = Vec::new();
    if !acme.is_empty() || (by_certificate.is_empty() && behind.is_empty()) {
        whole.hosts = acme;
        whole.tls = Tls::Acme;
        out.push(whole);
    }
    for (id, hosts) in by_certificate {
        let mut r = template.clone();
        r.id = format!("{}{PROVIDED}{id}", template.id);
        r.hosts = hosts;
        r.tls = Tls::Certificate { id: id.to_owned() };
        out.push(r);
    }
    for (n, (trusted, hosts)) in behind.into_iter().enumerate() {
        let mut r = template.clone();
        r.id = if n == 0 {
            format!("{}{PROVIDED}upstream", template.id)
        } else {
            format!("{}{PROVIDED}upstream-{}", template.id, n + 1)
        };
        r.hosts = hosts;
        r.tls = Tls::UpstreamTerminated {
            trusted: trusted.to_vec(),
        };
        out.push(r);
    }
    out
}

/// The node routes with each host's rules (decision 7): a node route whose hosts
/// differ in their rules splits into one per set, the hosts without one keeping its id and the
/// others `<id>~noindex`, `~hsts`, `~noindex-hsts`, or `~to-<host>` (with `-hsts`) for a host its
/// domain's `www`/apex setting redirects, so `X-Robots-Tag`, `Strict-Transport-Security` and the
/// redirect reach only their hosts. A route that sets its own `X-Robots-Tag` keeps it (a route
/// header overrides `noindex`), HSTS goes on HTTPS routes only, and a redirected host is not
/// indexed anyway (it serves no page).
#[must_use]
pub fn with_host_rules(routes: Vec<HttpRoute>, rules: &[HostRule]) -> Vec<HttpRoute> {
    if rules.is_empty() {
        return routes;
    }
    let mut out = Vec::new();
    for r in routes {
        let own_robots = r
            .headers
            .response_set
            .keys()
            .any(|k| k.eq_ignore_ascii_case("x-robots-tag"));
        let https = !matches!(r.tls, Tls::None);
        let mut groups: BTreeMap<(Option<String>, bool, bool), Vec<String>> = BTreeMap::new();
        for h in &r.hosts {
            let rule = rules.iter().find(|x| &x.host == h);
            let redirect = rule.and_then(|x| x.redirect_to.clone());
            let noindex = rule.is_some_and(|x| x.noindex) && !own_robots && redirect.is_none();
            let hsts = rule.is_some_and(|x| x.hsts) && https;
            groups
                .entry((redirect, noindex, hsts))
                .or_default()
                .push(h.clone());
        }
        let whole = groups.len() == 1;
        for ((redirect, noindex, hsts), hosts) in groups {
            let mut n = r.clone();
            n.hosts = hosts;
            n.noindex |= noindex;
            n.hsts |= hsts;
            let mut suffix = Vec::new();
            if let Some(to) = &redirect {
                suffix.push(format!("to-{to}"));
            }
            if noindex {
                suffix.push("noindex".to_owned());
            }
            if hsts {
                suffix.push("hsts".to_owned());
            }
            n.host_redirect = redirect;
            if !whole && !suffix.is_empty() {
                n.id = format!("{}{PROVIDED}{}", r.id, suffix.join("-"));
            }
            out.push(n);
        }
    }
    out
}

/// A workload route's node routes for `hosts` as they are now, and the certificates they use:
/// behind a trusted proxy (decision 11), with a certificate One holds (decisions 8, 9, 10b),
/// or by ACME on the node. The rollout and the refresh both build them here.
///
/// # Errors
/// The names provider's.
pub async fn node_routes(
    names: &EdgeNames,
    workspace: ever_one_core::WorkspaceId,
    template: &HttpRoute,
    hosts: &[String],
    platform: bool,
) -> Result<(Vec<HttpRoute>, Vec<CertificateBundle>), ever_one_core::OneError> {
    let terminated = names.terminated(workspace, hosts).await?;
    let direct: Vec<String> = hosts
        .iter()
        .filter(|h| !terminated.iter().any(|(x, _)| x == *h))
        .cloned()
        .collect();
    let provided = names.provided(workspace, &direct, platform).await?;
    Ok((split(template, hosts, &provided, &terminated), provided))
}

/// Adds to `certificates` the ones that cover each host of `wanted` (from `provided`), with the
/// files it goes into (decision 10c); returns the hosts none covers.
fn attach(
    certificates: &mut Vec<CertificateBundle>,
    provided: &[CertificateBundle],
    wanted: BTreeMap<String, Vec<DeliverTo>>,
) -> Vec<String> {
    let mut missing = Vec::new();
    for (host, to) in wanted {
        let Some(found) = provided.iter().find(|c| c.hosts.contains(&host)) else {
            missing.push(host);
            continue;
        };
        let at = if let Some(i) = certificates.iter().position(|c| c.id == found.id) {
            i
        } else {
            certificates.push(found.clone());
            certificates.len() - 1
        };
        let c = &mut certificates[at];
        c.deliver_to.extend(to);
        c.deliver_to.sort();
        c.deliver_to.dedup();
    }
    missing
}

/// Records the hosts whose certificates `workload`'s processes take into files (decision 10c):
/// before the node is sent the workload, so it may ask for them before it starts a process, and a
/// renewal of one sends the scope again.
///
/// # Errors
/// The names provider's.
pub async fn record_delivered(
    names: &EdgeNames,
    subject: &Subject,
    workload: &Workload,
) -> Result<(), ever_one_core::OneError> {
    let mut hosts: Vec<String> = workload
        .processes
        .iter()
        .flat_map(|p| &p.files)
        .filter_map(|f| f.certificate.as_ref().map(|c| c.host.clone()))
        .collect();
    hosts.sort();
    hosts.dedup();
    names
        .delivering(
            subject.workspace,
            &subject.environment,
            &subject.resource,
            &hosts,
        )
        .await
}

/// Whether `workload` has an edge scope on its node: routes to serve, or certificate files a
/// renewal is delivered to (decision 10c).
#[must_use]
pub fn has_scope(workload: &Workload) -> bool {
    !workload.routes.is_empty()
        || !workload.l4_routes.is_empty()
        || workload
            .processes
            .iter()
            .flat_map(|p| &p.files)
            .any(|f| f.certificate.is_some())
}

/// The certificates `workload`'s processes ask for by file (decision 10c), added to
/// `certificates` with the files each goes into, and recorded so a renewal sends the scope again.
/// Returns why a host is not delivered: One holds no certificate for it.
///
/// # Errors
/// The names provider's.
pub async fn delivered(
    names: &EdgeNames,
    subject: &Subject,
    workload: &Workload,
    platform: bool,
    certificates: &mut Vec<CertificateBundle>,
) -> Result<Vec<String>, ever_one_core::OneError> {
    let mut wanted: BTreeMap<String, Vec<DeliverTo>> = BTreeMap::new();
    for p in &workload.processes {
        for f in &p.files {
            if let Some(c) = &f.certificate {
                wanted.entry(c.host.clone()).or_default().push(DeliverTo {
                    process: process_key(subject, &p.name),
                    path: f.mount_path.clone(),
                });
            }
        }
    }
    let hosts: Vec<String> = wanted.keys().cloned().collect();
    record_delivered(names, subject, workload).await?;
    if wanted.is_empty() {
        return Ok(Vec::new());
    }
    // A certificate a plugin put for this resource first, else the one One serves.
    let provided = names
        .for_files(subject.workspace, &subject.resource, &hosts, platform)
        .await?;
    Ok(attach(certificates, &provided, wanted)
        .into_iter()
        .map(|host| {
            format!(
                "no-certificate: {host}: One holds no certificate for it to write into the \
                 process (upload one, or connect its zone so One obtains one by DNS-01); \
                 the process does not start without it"
            )
        })
        .collect())
}

/// The delivered certificates of a stored scope (`stored`: kept without chain or key) as they
/// are now (a renewal is a new certificate), added to `certificates`; `true` when one of them
/// is not the one stored (decision 10c).
///
/// # Errors
/// The names provider's.
pub async fn redelivered(
    names: &EdgeNames,
    subject: &Subject,
    stored: &[CertificateBundle],
    platform: bool,
    certificates: &mut Vec<CertificateBundle>,
) -> Result<bool, ever_one_core::OneError> {
    let mut moved = false;
    for old in stored.iter().filter(|c| !c.deliver_to.is_empty()) {
        let provided = names
            .for_files(subject.workspace, &subject.resource, &old.hosts, platform)
            .await?;
        let wanted: BTreeMap<String, Vec<DeliverTo>> = old
            .hosts
            .iter()
            .map(|h| (h.clone(), old.deliver_to.clone()))
            .collect();
        let missing = attach(certificates, &provided, wanted);
        moved |= !missing.is_empty() || !provided.iter().any(|c| c.id == old.id);
    }
    Ok(moved)
}

/// A stored scope's node routes and certificates as they are now.
pub struct Refreshed {
    /// Each workload route's hosts.
    pub routes: Vec<(String, Vec<String>)>,
    /// Each workload route's node routes, by the workload route's id.
    pub fresh: Vec<(String, Vec<HttpRoute>)>,
    /// The certificates the state carries.
    pub certificates: Vec<CertificateBundle>,
    /// Whether any of it differs from what was sent.
    pub changed: bool,
}

/// `sent`'s node routes as they are now: each workload route's hosts, split by the certificates
/// One holds for them and the proxies in front (decisions 9, 11); and the certificates written
/// into process files. The stored state has no key, so every certificate is attached anew.
///
/// # Errors
/// The names provider's.
pub async fn refreshed(
    names: &EdgeNames,
    sent: &crate::scopes::Sent,
    platform: bool,
) -> Result<Refreshed, ever_one_core::OneError> {
    let mut routes = Vec::new();
    let mut changed = false;
    // Each workload route's node routes as they are now: its hosts, split by the
    // certificates One holds for them (decision 9). The stored state has no certificate
    // (no key is kept), so every one is attached anew.
    let mut fresh: Vec<(String, Vec<HttpRoute>)> = Vec::new();
    let mut certificates = Vec::new();
    for (name, declared) in &sent.declared {
        let base = route_id(&sent.subject, name);
        let old: Vec<&HttpRoute> = sent
            .state
            .http_routes
            .iter()
            .filter(|r| of_route(&r.id, &base))
            .collect();
        let Some(first) = old.first() else {
            continue;
        };
        let mut template = (*first).clone();
        template.id.clone_from(&base);
        if matches!(
            template.tls,
            Tls::Certificate { .. } | Tls::UpstreamTerminated { .. }
        ) {
            template.tls = Tls::Acme;
        }
        let route_owner = owner(&sent.subject, name);
        let mut hosts = names.hosts(&route_owner, declared).await?.served();
        if template.auth.is_app() {
            // Policy authorizes only the declared host. A generated alias or new
            // domain binding is never authority to serve the app on another host.
            hosts.retain(|host| declared.contains(host));
        }
        // The maintenance flag is runtime state (decision 7a): set or cleared, it is sent.
        template.maintenance = names.maintenance(&route_owner).await?;
        // The host rules are asked again below: none of the sent route's carries over.
        template.noindex = false;
        template.hsts = false;
        template.host_redirect = None;
        let (new, provided) =
            node_routes(names, sent.subject.workspace, &template, &hosts, platform).await?;
        let mut new = with_host_rules(new, &names.host_rules(&route_owner, &hosts).await?);
        if template.auth.is_app() {
            new.retain(|r| {
                r.host_redirect.is_none() && matches!(r.tls, Tls::Acme | Tls::Certificate { .. })
            });
            hosts.retain(|h| new.iter().any(|r| r.hosts.contains(h)));
        }
        if new.len() != old.len() || new.iter().zip(&old).any(|(a, b)| a != *b) {
            changed = true;
        }
        add_certificates(&mut certificates, provided);
        routes.push((name.clone(), hosts));
        fresh.push((base, new));
    }
    // Certificates written into process files, as they are now: a renewal is sent.
    changed |= redelivered(
        names,
        &sent.subject,
        &sent.state.certificates,
        platform,
        &mut certificates,
    )
    .await?;
    Ok(Refreshed {
        routes,
        fresh,
        certificates,
        changed,
    })
}

/// Adds `more` to `certificates`, each once.
pub fn add_certificates(certificates: &mut Vec<CertificateBundle>, more: Vec<CertificateBundle>) {
    for c in more {
        if !certificates.iter().any(|x| x.id == c.id) {
            certificates.push(c);
        }
    }
}

/// The upstream key of `process`: what the agent resolves to its ready replicas.
#[must_use]
pub fn process_key(subject: &Subject, process: &str) -> String {
    format!("{}/{process}", compile::scope(subject))
}

/// The owner of `subject`'s route `route` (empty for the workload as a whole).
#[must_use]
pub fn owner(subject: &Subject, route: &str) -> RouteOwner {
    RouteOwner {
        workspace: subject.workspace,
        project: subject.project.clone(),
        environment: subject.environment.clone(),
        resource: subject.resource.clone(),
        instance: subject.instance.clone(),
        route: route.to_owned(),
    }
}

/// What `target` serves of `workload` once `state` is applied there (decision 12a): each route's
/// hosts (a TLS layer-4 route's SNI names among them) and the node's public addresses, for the DNS
/// records of those hosts.
#[must_use]
pub fn serving(
    subject: &Subject,
    workload: &Workload,
    state: &EdgeState,
    target: &TargetRow,
    relay: Option<&str>,
) -> Serving {
    let routes = workload
        .routes
        .iter()
        .map(|r| {
            let base = route_id(subject, &r.name);
            let hosts = state
                .http_routes
                .iter()
                .filter(|h| of_route(&h.id, &base))
                .flat_map(|h| h.hosts.iter().cloned())
                .collect();
            (r.name.clone(), hosts)
        })
        .chain(workload.l4_routes.iter().filter_map(|r| {
            // A TLS layer-4 route's SNI names point at the node too.
            let id = route_id(subject, &r.name);
            let route = state.l4_routes.iter().find(|l| l.id == id)?;
            (!route.hosts.is_empty()).then(|| (r.name.clone(), route.hosts.clone()))
        }))
        .collect();
    serving_routes(subject, routes, target, relay)
}

/// What `target` serves of `subject`: `routes` (each route's name and hosts) at the node's public
/// addresses, or, for a node that serves through One's relay, at `relay`, the relay's
/// name (none: nothing to point at).
#[must_use]
pub fn serving_routes(
    subject: &Subject,
    routes: Vec<(String, Vec<String>)>,
    target: &TargetRow,
    relay: Option<&str>,
) -> Serving {
    let tunnelled = crate::relay::tunnelled(target);
    Serving {
        workload: owner(subject, ""),
        target: target.id.clone(),
        v4: if tunnelled {
            Vec::new()
        } else {
            target.addresses.v4.clone()
        },
        v6: if tunnelled {
            Vec::new()
        } else {
            target.addresses.v6.clone()
        },
        relay: relay.filter(|_| tunnelled).map(str::to_owned),
        routes,
    }
}

/// `r`'s options (spec H06 decision 4) on the node route `route`: as written, with the edge's
/// defaults for what is absent (60-s timeouts, compression on except with SSE).
pub(crate) fn with_options(route: &mut HttpRoute, r: &ever_one_deploy_api::workload::Route) {
    use ever_one_deploy_api::workload::RouteProtocol;
    route.strip_prefix = r.strip_prefix;
    route.add_prefix.clone_from(&r.add_prefix);
    route.protocol = match r.protocol {
        RouteProtocol::Http => ever_one_edge_api::Protocol::Http,
        RouteProtocol::H2c => ever_one_edge_api::Protocol::H2c,
        RouteProtocol::Grpc => ever_one_edge_api::Protocol::Grpc,
    };
    route.websocket = r.websocket;
    route.access_log = match r.access_log {
        ever_one_deploy_api::workload::RouteAccessLog::Full => ever_one_edge_api::AccessLog::Full,
        ever_one_deploy_api::workload::RouteAccessLog::Sampled => {
            ever_one_edge_api::AccessLog::Sampled
        }
        ever_one_deploy_api::workload::RouteAccessLog::Off => ever_one_edge_api::AccessLog::Off,
    };
    if let Some(t) = &r.timeouts {
        route.timeouts = ever_one_edge_api::Timeouts {
            read_s: t.read.unwrap_or(route.timeouts.read_s),
            write_s: t.write.unwrap_or(route.timeouts.write_s),
            idle_s: t.idle.unwrap_or(route.timeouts.idle_s),
        };
    }
    route.compression = r.compression.unwrap_or(true) && !r.sse;
    route.headers = ever_one_edge_api::Headers {
        request_set: r.headers.request_set.clone(),
        response_set: r.headers.response_set.clone(),
        response_remove: r.headers.response_remove.clone(),
    };
    route.redirects = r
        .redirects
        .iter()
        .map(|d| ever_one_edge_api::Redirect {
            from_path: d.from_path.clone(),
            to: d.to.clone(),
            status: d.status,
        })
        .collect();
    route.ip_allow.clone_from(&r.ip_allow);
    route.public_paths.clone_from(&r.public_paths);
    route.rate_limit = r.rate_limit.as_ref().map(|l| ever_one_edge_api::RateLimit {
        requests_per_minute: l.requests_per_minute,
        burst: l.burst,
        key: l.key.clone(),
    });
    // The release's pages, the installation's where it has none (decision 7a).
    route.error_pages = ever_one_edge_api::ERROR_PAGE_CODES
        .into_iter()
        .filter_map(|code| {
            let page = r
                .error_pages
                .get(&code)
                .cloned()
                .or_else(|| ever_one_edge_api::default_error_page(code))?;
            Some((code, page))
        })
        .collect();
}

/// The users of each route's basic gate, by route name: the secret its release
/// pinned, read just in time, as htpasswd lines with bcrypt hashes. What stops a gate is named;
/// the secret's content never is.
///
/// # Errors
/// A gate whose users are not pinned (a release from before, an untrusted preview), no secrets
/// in the installation, a value that cannot be read, or lines that are not bcrypt users.
pub async fn basic_users(
    config: Option<&ever_one_secrets_api::config::ConfigResolver>,
    workspace: ever_one_core::WorkspaceId,
    workload: &Workload,
) -> Result<BasicUsers, String> {
    let mut out = BasicUsers::new();
    for r in &workload.routes {
        let RouteAuth::Basic {
            users_secret_ref: Some(reference),
        } = &r.auth
        else {
            continue;
        };
        let name = &r.name;
        if reference.pinned.is_empty() {
            return Err(format!(
                "route `{name}`: the basic gate's users `{}` are not pinned in the release (cut a \
                 new release; an untrusted preview gets no secrets, so no users)",
                reference.name
            ));
        }
        let config = config.ok_or_else(|| {
            format!(
                "route `{name}`: the basic gate's users are a secret, and secrets are not installed"
            )
        })?;
        let value = config
            .materialize(workspace, &reference.pinned)
            .await
            .map_err(|e| format!("route `{name}`: the basic gate's users: {e}"))?;
        out.insert(name.clone(), htpasswd(name, value.expose())?);
    }
    Ok(out)
}

/// Each route's basic users, by route name ([`basic_users`]).
pub type BasicUsers = BTreeMap<String, Vec<BasicUser>>;

/// The users in `text`: a `name:hash` line each (blank lines and `#` comments skipped), every hash
/// bcrypt (`htpasswd -nbB <name> <password>` writes one). An error names the line, never its text.
pub(crate) fn htpasswd(route: &str, text: &str) -> Result<Vec<BasicUser>, String> {
    let mut users: Vec<BasicUser> = Vec::new();
    for (i, line) in text.lines().enumerate() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let at = i + 1;
        let Some((user, hash)) = line.split_once(':') else {
            return Err(format!(
                "route `{route}`: line {at} of the basic gate's users is not `name:hash`"
            ));
        };
        let bcrypt =
            ["$2a$", "$2b$", "$2y$"].iter().any(|p| hash.starts_with(p)) && hash.len() == 60;
        if user.is_empty() || user.contains(char::is_whitespace) || !bcrypt {
            return Err(format!(
                "route `{route}`: line {at} of the basic gate's users is not a name and a bcrypt \
                 hash (`htpasswd -nbB <name> <password>` writes one)"
            ));
        }
        if users.iter().any(|u| u.name == user) {
            return Err(format!(
                "route `{route}`: line {at} of the basic gate's users names a user twice"
            ));
        }
        users.push(BasicUser {
            name: user.to_owned(),
            bcrypt: hash.to_owned(),
        });
    }
    if users.is_empty() {
        return Err(format!(
            "route `{route}`: the basic gate's users secret names no user"
        ));
    }
    Ok(users)
}

/// The generic workload path cannot verify an app policy or reserve its host.
fn no_gateway(route: &str) -> String {
    format!("route `{route}`: `auth: app` requires a verified private gateway plan on this server")
}

/// What a node's edge cannot serve of `workload`'s routes yet, in words.
#[must_use]
pub fn problems(workload: &Workload) -> Vec<String> {
    let mut out = Vec::new();
    for r in &workload.routes {
        let name = &r.name;
        // The node's proxy image has no rate-limit module yet: refused by name, never dropped.
        if r.rate_limit.is_some() {
            out.push(format!(
                "route `{name}`: rate limits on a server need the edge's rate-limit module, which \
                 its image does not have yet"
            ));
        }
        if r.auth == RouteAuth::App {
            out.push(no_gateway(name));
        }
        let Some(process) = workload.processes.iter().find(|p| p.name == r.process) else {
            out.push(format!("route `{name}`: no process `{}`", r.process));
            continue;
        };
        if !process.ports.iter().any(|p| p.name == r.port) {
            out.push(format!(
                "route `{name}`: process `{}` has no port `{}`",
                r.process, r.port
            ));
        }
    }
    out
}

/// What a node's edge cannot serve of `workload`'s layer-4 routes: any, where the
/// node's agent does not report the edge's `layer4` module (`edge_modules`, the target's
/// capability). Refused by name, never dropped.
#[must_use]
pub fn l4_problems(workload: &Workload, edge_modules: &[String]) -> Vec<String> {
    if edge_modules.iter().any(|m| m == "layer4") {
        return Vec::new();
    }
    workload
        .l4_routes
        .iter()
        .map(|r| {
            format!(
                "layer-4 route `{}`: this server's edge has no layer-4 module (its agent does not \
                 report one)",
                r.name
            )
        })
        .collect()
}

/// Whether `workload`'s scope needs the names (the `domains` plugin): HTTP routes, or TLS
/// layer-4 routes (their SNI names are a route's hosts).
#[must_use]
pub fn needs_names(workload: &Workload) -> bool {
    !workload.routes.is_empty() || workload.l4_routes.iter().any(|r| !r.tls.is_none())
}

/// `workload`'s layer-4 routes on the node (decision 16): each on the node port
/// allocated to it (`ports`, by route name), reaching its process port through readiness. A TLS
/// route answers hosts as an HTTP route does (its generated host and the verified domains bound
/// to it); `terminate` uses a certificate the node obtains for them. The hosts not served are
/// returned in words.
///
/// # Errors
/// The names' (no `domains` plugin, the store); a route without an allocated port.
pub async fn l4_routes(
    names: &EdgeNames,
    subject: &Subject,
    workload: &Workload,
    ports: &BTreeMap<String, u16>,
) -> Result<(Vec<L4Route>, Vec<String>), String> {
    let mut routes = Vec::new();
    let mut refused = Vec::new();
    for r in &workload.l4_routes {
        let Some(&node_port) = ports.get(&r.name) else {
            return Err(format!(
                "layer-4 route `{}`: no node port allocated",
                r.name
            ));
        };
        let Some(port) = workload
            .processes
            .iter()
            .find(|p| p.name == r.process)
            .and_then(|p| p.ports.iter().find(|port| port.name == r.port))
        else {
            return Err(format!(
                "layer-4 route `{}`: process `{}` has no port `{}`",
                r.name, r.process, r.port
            ));
        };
        let tls = match r.tls {
            L4RouteTls::None => L4Tls::None,
            L4RouteTls::Terminate => L4Tls::Terminate { certificate: None },
            L4RouteTls::Passthrough => L4Tls::Passthrough,
        };
        let hosts = if r.tls.is_none() {
            Vec::new()
        } else {
            let hosts = names
                .hosts(&owner(subject, &r.name), &r.hosts)
                .await
                .map_err(|e| e.to_string())?;
            refused.extend(
                hosts
                    .refused
                    .iter()
                    .map(|h| format!("{}: {}", h.host, h.reason)),
            );
            hosts.served()
        };
        routes.push(L4Route {
            id: route_id(subject, &r.name),
            node_port,
            protocol: match port.protocol {
                Protocol::Tcp => L4Protocol::Tcp,
                Protocol::Udp => L4Protocol::Udp,
            },
            tls,
            hosts,
            ip_allow: r.ip_allow.clone(),
            proxy_protocol: match r.proxy_protocol {
                L4ProxyProtocol::None => ProxyProtocol::None,
                L4ProxyProtocol::V1 => ProxyProtocol::V1,
                L4ProxyProtocol::V2 => ProxyProtocol::V2,
            },
            upstreams: vec![Upstream {
                process: process_key(subject, &r.process),
                port: port.port,
                address: None,
            }],
            health: r.health.as_ref().map(|h| L4Health {
                http_path: h.http_path.clone(),
                interval_s: h.interval_s,
                timeout_s: h.timeout_s,
                healthy: h.healthy,
                unhealthy: h.unhealthy,
            }),
        });
    }
    Ok((routes, refused))
}

/// `workload`'s scope of the node's edge at `generation`: its routes with their hosts, its
/// layer-4 routes on their node ports (`ports`, by route name), and the installation's edge
/// settings. A platform node (`platform`: a target without a workspace) is
/// also sent the installation's wildcards for the generated hosts it serves (decision 10b).
///
/// # Errors
/// What [`problems`] finds; the names' (no `domains` plugin, the store).
pub async fn scope_state(
    names: &EdgeNames,
    subject: &Subject,
    workload: &Workload,
    users: &BasicUsers,
    ports: &BTreeMap<String, u16>,
    platform: bool,
    generation: u64,
) -> Result<(EdgeState, Vec<String>), String> {
    let found = problems(workload);
    if !found.is_empty() {
        return Err(found.join("; "));
    }
    let mut routes = Vec::new();
    let mut certificates = Vec::new();
    let (l4_routes, mut refused) = l4_routes(names, subject, workload, ports).await?;
    let settings: EdgeSettings = if needs_names(workload) {
        names.settings().map_err(|e| e.to_string())?
    } else {
        EdgeSettings::default()
    };
    for r in &workload.routes {
        let owner = owner(subject, &r.name);
        let hosts = names
            .hosts(&owner, &r.hosts)
            .await
            .map_err(|e| e.to_string())?;
        refused.extend(
            hosts
                .refused
                .iter()
                .map(|h| format!("{}: {}", h.host, h.reason)),
        );
        let port = workload
            .processes
            .iter()
            .find(|p| p.name == r.process)
            .and_then(|p| p.ports.iter().find(|port| port.name == r.port))
            .map_or(0, |p| p.port);
        let served = hosts.served();
        let hosts_ref: Vec<&str> = served.iter().map(String::as_str).collect();
        let mut route = HttpRoute::new(
            route_id(subject, &r.name),
            &hosts_ref,
            vec![Upstream {
                process: process_key(subject, &r.process),
                port,
                address: None,
            }],
        );
        route.path.clone_from(&r.path);
        route.sse = r.sse;
        route.maintenance = names.maintenance(&owner).await.map_err(|e| e.to_string())?;
        if let Some(limit) = r.body_limit {
            route.body_limit = limit;
        }
        with_options(&mut route, r);
        match &r.auth {
            RouteAuth::Basic { .. } => {
                route.auth = Auth::Basic {
                    users: users.get(&r.name).cloned().unwrap_or_default(),
                };
            }
            // The node's agent asks One whether each request passes (decision 4a).
            RouteAuth::Platform { roles } => {
                route.auth = Auth::Platform {
                    roles: roles.clone(),
                };
            }
            // At the team's own issuer: nothing secret goes to the node.
            RouteAuth::Oidc(gate) => {
                route.auth = Auth::Oidc {
                    issuer: gate.issuer.clone(),
                    client_id: gate.client_id.clone(),
                    client_secret: gate.client_secret.clone(),
                    allowed_emails: gate.allowed_emails.clone(),
                    allowed_groups: gate.allowed_groups.clone(),
                };
            }
            // Refused before ([`problems`]); never served as a route that everybody may open.
            RouteAuth::App => return Err(no_gateway(&r.name)),
            RouteAuth::None => {}
        }
        route.tls = Tls::Acme;
        let (node, provided) = node_routes(names, subject.workspace, &route, &served, platform)
            .await
            .map_err(|e| e.to_string())?;
        let rules = names
            .host_rules(&owner, &served)
            .await
            .map_err(|e| e.to_string())?;
        routes.extend(with_host_rules(node, &rules));
        add_certificates(&mut certificates, provided);
    }
    // Certificates written into process files (decision 10c).
    refused.extend(
        delivered(names, subject, workload, platform, &mut certificates)
            .await
            .map_err(|e| e.to_string())?,
    );
    Ok((
        EdgeState {
            generation,
            http_routes: routes,
            l4_routes,
            certificates,
            settings,
        },
        refused,
    ))
}
