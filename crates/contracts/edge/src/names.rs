//! The names a route answers on a node (spec 027 / H06 decisions 6, 12 and 15): filled by the
//! `domains` plugin, asked by the node target when it sends a workload's routes.
//!
//! A route answers its **generated host** (allocated on first ask, unique per installation) and
//! the **verified domains bound to it**; a host a spec names that is not bound to the route, or
//! not verified, is never configured (A-H06-3) and comes back in [`RouteHosts::refused`] with the
//! reason.

use std::fmt;
use std::sync::{Arc, PoisonError};

use async_trait::async_trait;
use ever_one_core::{OneError, WorkspaceId};
use serde::{Deserialize, Serialize};

use crate::{CertificateBundle, EdgeSettings, IssuedCertificate, KeptCertificate, Maintenance};

/// The route a name is asked for.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RouteOwner {
    /// The workspace.
    pub workspace: WorkspaceId,
    /// The project's id.
    pub project: String,
    /// The environment's id (`env_…`).
    pub environment: String,
    /// The resource's id (`res_…`).
    pub resource: String,
    /// A per-ref instance (a preview's ref), when it is not the environment's own.
    #[serde(default)]
    pub instance: Option<String>,
    /// The route's name within the workload.
    pub route: String,
}

/// How one host of a route is answered beyond its route (spec 027 / H06 decision 7).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct HostRule {
    /// The host.
    pub host: String,
    /// `X-Robots-Tag: noindex` (a generated host of a non-production environment or a preview).
    pub noindex: bool,
    /// `Strict-Transport-Security: max-age=31536000` (its domain opted in).
    pub hsts: bool,
    /// The host every request is sent on to with a `308`, by its domain's `www`/apex setting.
    #[serde(default)]
    pub redirect_to: Option<String>,
}

/// A certificate a plugin puts in One's store for the host of a resource it manages (spec 027 /
/// H06; H14's private-CA leaves): held by that plugin, written only into that
/// resource's process files that ask for the host (decision 10c), never served on a route.
#[derive(Clone, PartialEq, Eq)]
pub struct PluginCertificate {
    /// The workspace.
    pub workspace: WorkspaceId,
    /// The plugin that puts it, which alone may replace or withdraw it.
    pub plugin: String,
    /// The resource whose process files take it (`res_…`).
    pub resource: String,
    /// The host it is for (the leaf names it).
    pub host: String,
    /// The chain (PEM), the leaf first.
    pub chain_pem: String,
    /// The leaf's key (PEM).
    pub key_pem: String,
}

impl fmt::Debug for PluginCertificate {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("PluginCertificate")
            .field("workspace", &self.workspace)
            .field("plugin", &self.plugin)
            .field("resource", &self.resource)
            .field("host", &self.host)
            .field("key_pem", &"<redacted>")
            .finish_non_exhaustive()
    }
}

/// A request at a gated route (spec H06 decision 4a): its route is in `workspace`,
/// and the node's edge asks whether it passes.
#[derive(Clone, PartialEq, Eq)]
pub struct GateCheck {
    /// The route's workspace (from the scope One sent the node).
    pub workspace: WorkspaceId,
    /// The host asked for.
    pub host: String,
    /// The path and query asked for: where signing in returns.
    pub uri: String,
    /// The roles let in (any member when empty): a `platform` gate's.
    pub roles: Vec<String>,
    /// An `oidc` gate's rule (H06), when the route has one instead.
    pub oidc: Option<GateOidc>,
    /// The host token from the request's cookie, if any.
    pub token: Option<String>,
}

/// A path a gate returns to on the app's host itself (H06): one leading `/`, no
/// control character and no backslash (browsers read `\\` as `/`, and drop tabs, so `/\t/evil`
/// would leave the host).
#[must_use]
pub fn gate_return(path: &str) -> Option<&str> {
    let ok = path.starts_with('/')
        && !path.starts_with("//")
        && path.len() <= 2048
        && !path.chars().any(|c| c.is_control() || c == '\\');
    ok.then_some(path)
}

/// Whether an `oidc` gate's `allowed` addresses let `email` in (H06): an address
/// exactly, or `@domain` for a whole domain, whatever the case.
#[must_use]
pub fn gate_lets_in(allowed: &[String], email: &str) -> bool {
    let email = email.to_ascii_lowercase();
    allowed.iter().any(|entry| {
        let entry = entry.to_ascii_lowercase();
        if entry.starts_with('@') {
            email.len() > entry.len() && email.ends_with(&entry)
        } else {
            email == entry
        }
    })
}

/// A one-time code an `oidc` gate's sign-in grants (H06): the team's issuer named
/// `email` (verified), or `group`, and the route lets them in.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GateGrant {
    /// The route's workspace.
    pub workspace: WorkspaceId,
    /// The host the browser goes back to.
    pub host: String,
    /// The verified address.
    pub email: String,
    /// The group that let them in, when one did.
    pub group: Option<String>,
    /// The path on the host it goes back to.
    pub back: String,
}

/// Who an `oidc` gate lets in (H06), as the route has it now: a token that names an
/// address or a group no longer on it does not pass.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct GateOidc {
    /// The issuer.
    pub issuer: String,
    /// Verified addresses (or `@domain`) let in.
    pub allowed_emails: Vec<String>,
    /// Groups let in.
    pub allowed_groups: Vec<String>,
}

/// A route behind a gate, as the node target sent it (H06): what a gate's sign-in
/// start needs, found by host.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GatedRoute {
    /// The workspace.
    pub workspace: WorkspaceId,
    /// The environment's id.
    pub environment: String,
    /// The resource's id.
    pub resource: String,
    /// The node route's id.
    pub route: String,
    /// Its gate.
    pub auth: crate::Auth,
}

/// The gated routes the node target keeps (H06): a narrow read of what it sent.
#[async_trait]
pub trait GateRoutes: Send + Sync {
    /// The gated route that answers `host`, if one does.
    ///
    /// # Errors
    /// The store's.
    async fn gated(&self, host: &str) -> Result<Option<GatedRoute>, OneError>;
}

/// The gated routes slot (filled by the node target).
#[derive(Clone, Default)]
pub struct EdgeGates {
    inner: ever_one_core::BoundSlot<dyn GateRoutes>,
}

ever_one_core::single_provider_slot!(EdgeGates, inner, dyn GateRoutes);

impl fmt::Debug for EdgeGates {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("EdgeGates").finish_non_exhaustive()
    }
}

impl EdgeGates {
    /// An empty slot.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Installs the provider.
    ///
    /// # Errors
    /// `not-the-provider` (forbidden) through a copy the server bound to a plugin that does not
    /// provide the slot; the provider is unchanged.
    pub fn install(&self, gates: Arc<dyn GateRoutes>) -> Result<(), ever_one_core::OneError> {
        self.inner.install(gates)
    }

    /// See [`GateRoutes::gated`]; none without the node target.
    ///
    /// # Errors
    /// The provider's.
    pub async fn gated(&self, host: &str) -> Result<Option<GatedRoute>, OneError> {
        let gates = self
            .inner
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .clone();
        match gates {
            Some(gates) => gates.gated(host).await,
            None => Ok(None),
        }
    }
}

impl fmt::Debug for GateCheck {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("GateCheck")
            .field("workspace", &self.workspace)
            .field("host", &self.host)
            .field("uri", &self.uri)
            .field("roles", &self.roles)
            .field("oidc", &self.oidc)
            .field("token", &self.token.as_ref().map(|_| "<redacted>"))
            .finish()
    }
}

/// Whether a request at a gated route passes.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "verdict", rename_all = "kebab-case")]
pub enum GateVerdict {
    /// It passes, as `account`.
    Allow {
        /// The account let in.
        account: String,
    },
    /// Signing in comes first, at `location` (no token, or a stale one).
    SignIn {
        /// Where the browser goes.
        location: String,
    },
    /// A signed-in person the gate does not let in (not a member, or without its roles).
    Deny {
        /// Why, for the page the person sees.
        reason: String,
    },
}

/// A host's session after signing in through a gate: the token for its cookie.
#[derive(Clone, PartialEq, Eq)]
pub struct GateSession {
    /// The cookie's value.
    pub token: String,
    /// How long it lasts, in seconds.
    pub max_age_s: u32,
}

impl fmt::Debug for GateSession {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("GateSession")
            .field("token", &"<redacted>")
            .field("max_age_s", &self.max_age_s)
            .finish()
    }
}

/// The resource a host answers for (its generated host, or a domain bound to one of its routes).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HostOwner {
    /// The workspace.
    pub workspace: WorkspaceId,
    /// The environment's id (`env_…`).
    pub environment: String,
    /// The resource's id (`res_…`).
    pub resource: String,
}

/// A host a spec names that the edge will not serve, and why.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RefusedHost {
    /// The host.
    pub host: String,
    /// Why, in words a person acts on.
    pub reason: String,
}

/// The hosts a route answers.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RouteHosts {
    /// Its generated host.
    pub generated: String,
    /// The verified domains bound to it.
    pub bound: Vec<String>,
    /// The hosts the spec names that are not served.
    pub refused: Vec<RefusedHost>,
}

impl RouteHosts {
    /// Every host served: the generated one first.
    #[must_use]
    pub fn served(&self) -> Vec<String> {
        let mut out = vec![self.generated.clone()];
        for host in &self.bound {
            if !out.contains(host) {
                out.push(host.clone());
            }
        }
        out
    }
}

/// What a node serves of one workload after an `edge.apply` (decision 12a): the hosts of each of
/// its routes, and the node's public addresses, which the DNS records of those hosts point at.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Serving {
    /// The workload: a route owner whose `route` is empty.
    pub workload: RouteOwner,
    /// The node's target id (`tgt_…`).
    pub target: String,
    /// The node's public IPv4 addresses.
    pub v4: Vec<String>,
    /// The node's public IPv6 addresses (only these: an IPv6-only node).
    pub v6: Vec<String>,
    /// The relay's name when the node has no public ingress and serves through One's relay
    /// (decision 17): its hosts point there (a `CNAME`), and `v4`/`v6` are empty.
    pub relay: Option<String>,
    /// Each route's name and the hosts the node serves for it; empty when the workload has no
    /// route (any more).
    pub routes: Vec<(String, Vec<String>)>,
}

/// What the `domains` plugin provides behind [`EdgeNames`].
#[async_trait]
pub trait RouteNames: Send + Sync {
    /// The route's hosts; `declared` are the hosts its spec names.
    ///
    /// # Errors
    /// The store's.
    async fn hosts(&self, owner: &RouteOwner, declared: &[String]) -> Result<RouteHosts, OneError>;

    /// The workload's generated host when it has one already; never allocates one (a preview's
    /// pull-request comment names it, spec 033 / H12). By default nothing is known.
    ///
    /// # Errors
    /// The store's.
    async fn generated_host(&self, owner: &RouteOwner) -> Result<Option<String>, OneError> {
        let _ = owner;
        Ok(None)
    }

    /// How each of `hosts` (the route's, served) is answered beyond the route (decision 7): only
    /// the hosts with a rule. By default none has one.
    ///
    /// # Errors
    /// The store's.
    async fn host_rules(
        &self,
        owner: &RouteOwner,
        hosts: &[String],
    ) -> Result<Vec<HostRule>, OneError> {
        let _ = (owner, hosts);
        Ok(Vec::new())
    }

    /// The page the route answers with while its maintenance flag is set (decision 7a, H06):
    /// runtime state kept outside the release. By default none is set.
    ///
    /// # Errors
    /// The store's.
    async fn maintenance(&self, owner: &RouteOwner) -> Result<Option<Maintenance>, OneError> {
        let _ = owner;
        Ok(None)
    }

    /// The node settings every edge state carries (the ACME issuer, HTTP/3).
    fn settings(&self) -> EdgeSettings;

    /// The resources `host` answers for (its generated host's, those of the routes it is bound
    /// to); none for a host no route answers.
    ///
    /// # Errors
    /// The store's.
    async fn owners_of(&self, host: &str) -> Result<Vec<HostOwner>, OneError> {
        let _ = host;
        Ok(Vec::new())
    }

    /// Keeps `certificate`, obtained by a node for a host of `owner` (decision 10a); `false`
    /// when a certificate for the host that lasts as long or longer is kept already.
    ///
    /// # Errors
    /// `Invalid` for a certificate that does not parse, does not name the host or has expired;
    /// the store's.
    async fn keep(
        &self,
        owner: &HostOwner,
        certificate: &IssuedCertificate,
    ) -> Result<bool, OneError> {
        let _ = (owner, certificate);
        Err(OneError::NotConfigured(
            "keeping certificates needs the domains plugin".into(),
        ))
    }

    /// The certificate kept for `host` of `owner`, its key opened.
    ///
    /// # Errors
    /// The store's.
    async fn kept(
        &self,
        owner: &HostOwner,
        host: &str,
    ) -> Result<Option<KeptCertificate>, OneError> {
        let _ = (owner, host);
        Ok(None)
    }

    /// Records what a node serves of a workload, replacing what was recorded for that workload on
    /// that node (decision 12a); the DNS records of the hosts follow.
    ///
    /// # Errors
    /// The store's.
    async fn serving(&self, serving: &Serving) -> Result<(), OneError> {
        let _ = serving;
        Ok(())
    }

    /// The certificates One serves for any of `hosts` of `workspace` that have not expired, keys
    /// opened, one per host: the ones the workspace uploaded or One issued for it (decisions 8, 9)
    /// and, on a platform node only (`platform`: a target without a workspace), the
    /// installation's wildcards (decision 10b). A host without one is served by ACME on the node.
    ///
    /// # Errors
    /// The store's; a key that does not open.
    async fn provided(
        &self,
        workspace: WorkspaceId,
        hosts: &[String],
        platform: bool,
    ) -> Result<Vec<CertificateBundle>, OneError> {
        let _ = (workspace, hosts, platform);
        Ok(Vec::new())
    }

    /// The hosts among `hosts` of `workspace` whose TLS ends at a trusted proxy in front
    /// (decision 11, H06), each with the ranges it trusts: served over HTTP on 80 to
    /// those only, never by ACME on the node nor with a certificate. None by default.
    ///
    /// # Errors
    /// The store's.
    async fn terminated(
        &self,
        workspace: WorkspaceId,
        hosts: &[String],
    ) -> Result<Vec<(String, Vec<String>)>, OneError> {
        let _ = (workspace, hosts);
        Ok(Vec::new())
    }

    /// Records that the workload `resource` of `environment` has the certificates of `hosts`
    /// written into its process files (decision 10c, H06), replacing what was
    /// recorded for it: a renewal of one of them sends its scopes again. Nothing by default.
    ///
    /// # Errors
    /// The store's.
    async fn delivering(
        &self,
        workspace: WorkspaceId,
        environment: &str,
        resource: &str,
        hosts: &[String],
    ) -> Result<(), OneError> {
        let _ = (workspace, environment, resource, hosts);
        Ok(())
    }

    /// Whether the workload `resource` of `environment` was recorded as taking the certificate
    /// of `host` into its process files ([`RouteNames::delivering`]). No by default.
    ///
    /// # Errors
    /// The store's.
    async fn delivers(
        &self,
        workspace: WorkspaceId,
        environment: &str,
        resource: &str,
        host: &str,
    ) -> Result<bool, OneError> {
        let _ = (workspace, environment, resource, host);
        Ok(false)
    }

    /// The certificates written into `resource`'s process files for any of `hosts` (decision
    /// 10c): a certificate a plugin put for that resource first, else the one
    /// [`RouteNames::provided`] gives. [`RouteNames::provided`] by default.
    ///
    /// # Errors
    /// The store's; a key that does not open.
    async fn for_files(
        &self,
        workspace: WorkspaceId,
        resource: &str,
        hosts: &[String],
        platform: bool,
    ) -> Result<Vec<CertificateBundle>, OneError> {
        let _ = resource;
        self.provided(workspace, hosts, platform).await
    }

    /// Keeps `certificate`, replacing the one its plugin put for the host before, and sends the
    /// scopes of the workloads that take the host again; its id.
    ///
    /// # Errors
    /// `NotConfigured` by default; `Conflict` for a host another plugin holds; `Invalid` for a
    /// chain that does not name the host, has expired or is not the key's; the store's.
    async fn put_certificate(&self, certificate: &PluginCertificate) -> Result<String, OneError> {
        let _ = certificate;
        Err(OneError::NotConfigured(
            "a plugin's certificates are kept by the `domains` plugin".into(),
        ))
    }

    /// Whether a request at a gated route passes (decision 4a). Denied by default: the gate needs
    /// the `domains` plugin.
    ///
    /// # Errors
    /// The store's.
    async fn gate(&self, check: &GateCheck) -> Result<GateVerdict, OneError> {
        let _ = check;
        Ok(GateVerdict::Deny {
            reason: "the sign-in gate needs the `domains` plugin".into(),
        })
    }

    /// The session for `host` that the one-time `code` stands for, once: none for a code that is
    /// unknown, used, expired or for another host. None by default.
    ///
    /// # Errors
    /// The store's; no key ring.
    async fn gate_session(&self, host: &str, code: &str) -> Result<Option<GateSession>, OneError> {
        let _ = (host, code);
        Ok(None)
    }

    /// The browser's way back to the host with a one-time code for `grant`: the `oidc` gate's
    /// sign-in, once the team's issuer named someone the route lets in.
    ///
    /// # Errors
    /// `NotConfigured` by default; `NotFound` for a host the workspace serves no app at;
    /// `Invalid` for a path that leaves the host; the store's.
    async fn gate_grant(&self, grant: &GateGrant) -> Result<String, OneError> {
        let _ = grant;
        Err(OneError::NotConfigured(
            "the sign-in gate needs the `domains` plugin".into(),
        ))
    }

    /// Removes the certificate `plugin` put for `host`, sending the scopes of the workloads that
    /// take the host again; `false` when it put none. Nothing by default.
    ///
    /// # Errors
    /// The store's.
    async fn withdraw_certificate(
        &self,
        workspace: WorkspaceId,
        plugin: &str,
        host: &str,
    ) -> Result<bool, OneError> {
        let _ = (workspace, plugin, host);
        Ok(false)
    }
}

/// The route names slot (filled by `domains`).
#[derive(Clone, Default)]
pub struct EdgeNames {
    inner: ever_one_core::BoundSlot<dyn RouteNames>,
}

ever_one_core::single_provider_slot!(EdgeNames, inner, dyn RouteNames);

impl fmt::Debug for EdgeNames {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("EdgeNames").finish_non_exhaustive()
    }
}

impl EdgeNames {
    /// An empty slot.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Installs the provider.
    ///
    /// # Errors
    /// `not-the-provider` (forbidden) through a copy the server bound to a plugin that does not
    /// provide the slot; the provider is unchanged.
    pub fn install(&self, names: Arc<dyn RouteNames>) -> Result<(), ever_one_core::OneError> {
        self.inner.install(names)
    }

    fn get(&self) -> Result<Arc<dyn RouteNames>, OneError> {
        self.inner
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
            .ok_or_else(|| {
                OneError::NotConfigured(
                    "routes on a server need the domains plugin, which names them".into(),
                )
            })
    }

    /// See [`RouteNames::hosts`].
    ///
    /// # Errors
    /// [`OneError::NotConfigured`] without the `domains` plugin; the provider's.
    pub async fn hosts(
        &self,
        owner: &RouteOwner,
        declared: &[String],
    ) -> Result<RouteHosts, OneError> {
        self.get()?.hosts(owner, declared).await
    }

    /// See [`RouteNames::generated_host`].
    ///
    /// # Errors
    /// [`OneError::NotConfigured`] without the `domains` plugin; the provider's.
    pub async fn generated_host(&self, owner: &RouteOwner) -> Result<Option<String>, OneError> {
        self.get()?.generated_host(owner).await
    }

    /// See [`RouteNames::host_rules`].
    ///
    /// # Errors
    /// [`OneError::NotConfigured`] without the `domains` plugin; the provider's.
    pub async fn host_rules(
        &self,
        owner: &RouteOwner,
        hosts: &[String],
    ) -> Result<Vec<HostRule>, OneError> {
        self.get()?.host_rules(owner, hosts).await
    }

    /// See [`RouteNames::maintenance`].
    ///
    /// # Errors
    /// [`OneError::NotConfigured`] without the `domains` plugin; the provider's.
    pub async fn maintenance(&self, owner: &RouteOwner) -> Result<Option<Maintenance>, OneError> {
        self.get()?.maintenance(owner).await
    }

    /// See [`RouteNames::owners_of`].
    ///
    /// # Errors
    /// [`OneError::NotConfigured`] without the `domains` plugin; the provider's.
    pub async fn owners_of(&self, host: &str) -> Result<Vec<HostOwner>, OneError> {
        self.get()?.owners_of(host).await
    }

    /// See [`RouteNames::keep`].
    ///
    /// # Errors
    /// [`OneError::NotConfigured`] without the `domains` plugin; the provider's.
    pub async fn keep(
        &self,
        owner: &HostOwner,
        certificate: &IssuedCertificate,
    ) -> Result<bool, OneError> {
        self.get()?.keep(owner, certificate).await
    }

    /// See [`RouteNames::kept`].
    ///
    /// # Errors
    /// [`OneError::NotConfigured`] without the `domains` plugin; the provider's.
    pub async fn kept(
        &self,
        owner: &HostOwner,
        host: &str,
    ) -> Result<Option<KeptCertificate>, OneError> {
        self.get()?.kept(owner, host).await
    }

    /// See [`RouteNames::serving`]; nothing to record without the `domains` plugin.
    ///
    /// # Errors
    /// The provider's.
    pub async fn serving(&self, serving: &Serving) -> Result<(), OneError> {
        match self.get() {
            Ok(names) => names.serving(serving).await,
            Err(_) => Ok(()),
        }
    }

    /// See [`RouteNames::gate`].
    ///
    /// # Errors
    /// The provider's.
    pub async fn gate(&self, check: &GateCheck) -> Result<GateVerdict, OneError> {
        match self.get() {
            Ok(names) => names.gate(check).await,
            Err(_) => Ok(GateVerdict::Deny {
                reason: "the sign-in gate needs the `domains` plugin".into(),
            }),
        }
    }

    /// See [`RouteNames::gate_grant`].
    ///
    /// # Errors
    /// [`OneError::NotConfigured`] without the `domains` plugin; the provider's.
    pub async fn gate_grant(&self, grant: &GateGrant) -> Result<String, OneError> {
        self.get()?.gate_grant(grant).await
    }

    /// See [`RouteNames::gate_session`]; none without the `domains` plugin.
    ///
    /// # Errors
    /// The provider's.
    pub async fn gate_session(
        &self,
        host: &str,
        code: &str,
    ) -> Result<Option<GateSession>, OneError> {
        match self.get() {
            Ok(names) => names.gate_session(host, code).await,
            Err(_) => Ok(None),
        }
    }

    /// See [`RouteNames::for_files`]; none without the `domains` plugin.
    ///
    /// # Errors
    /// The provider's.
    pub async fn for_files(
        &self,
        workspace: WorkspaceId,
        resource: &str,
        hosts: &[String],
        platform: bool,
    ) -> Result<Vec<CertificateBundle>, OneError> {
        if hosts.is_empty() {
            return Ok(Vec::new());
        }
        match self.get() {
            Ok(names) => names.for_files(workspace, resource, hosts, platform).await,
            Err(_) => Ok(Vec::new()),
        }
    }

    /// See [`RouteNames::put_certificate`].
    ///
    /// # Errors
    /// [`OneError::NotConfigured`] without the `domains` plugin; the provider's.
    pub async fn put_certificate(
        &self,
        certificate: &PluginCertificate,
    ) -> Result<String, OneError> {
        self.get()?.put_certificate(certificate).await
    }

    /// See [`RouteNames::withdraw_certificate`]; nothing without the `domains` plugin.
    ///
    /// # Errors
    /// The provider's.
    pub async fn withdraw_certificate(
        &self,
        workspace: WorkspaceId,
        plugin: &str,
        host: &str,
    ) -> Result<bool, OneError> {
        match self.get() {
            Ok(names) => names.withdraw_certificate(workspace, plugin, host).await,
            Err(_) => Ok(false),
        }
    }

    /// See [`RouteNames::provided`]; none without the `domains` plugin.
    ///
    /// # Errors
    /// The provider's.
    pub async fn provided(
        &self,
        workspace: WorkspaceId,
        hosts: &[String],
        platform: bool,
    ) -> Result<Vec<CertificateBundle>, OneError> {
        if hosts.is_empty() {
            return Ok(Vec::new());
        }
        match self.get() {
            Ok(names) => names.provided(workspace, hosts, platform).await,
            Err(_) => Ok(Vec::new()),
        }
    }

    /// See [`RouteNames::terminated`]; none without the `domains` plugin.
    ///
    /// # Errors
    /// The provider's.
    pub async fn terminated(
        &self,
        workspace: WorkspaceId,
        hosts: &[String],
    ) -> Result<Vec<(String, Vec<String>)>, OneError> {
        if hosts.is_empty() {
            return Ok(Vec::new());
        }
        match self.get() {
            Ok(names) => names.terminated(workspace, hosts).await,
            Err(_) => Ok(Vec::new()),
        }
    }

    /// See [`RouteNames::delivering`]; nothing to record without the `domains` plugin.
    ///
    /// # Errors
    /// The provider's.
    pub async fn delivering(
        &self,
        workspace: WorkspaceId,
        environment: &str,
        resource: &str,
        hosts: &[String],
    ) -> Result<(), OneError> {
        match self.get() {
            Ok(names) => {
                names
                    .delivering(workspace, environment, resource, hosts)
                    .await
            }
            Err(_) => Ok(()),
        }
    }

    /// See [`RouteNames::delivers`]; no without the `domains` plugin.
    ///
    /// # Errors
    /// The provider's.
    pub async fn delivers(
        &self,
        workspace: WorkspaceId,
        environment: &str,
        resource: &str,
        host: &str,
    ) -> Result<bool, OneError> {
        match self.get() {
            Ok(names) => names.delivers(workspace, environment, resource, host).await,
            Err(_) => Ok(false),
        }
    }

    /// See [`RouteNames::settings`].
    ///
    /// # Errors
    /// [`OneError::NotConfigured`] without the `domains` plugin.
    pub fn settings(&self) -> Result<EdgeSettings, OneError> {
        Ok(self.get()?.settings())
    }
}
