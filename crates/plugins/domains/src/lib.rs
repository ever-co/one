//! `domains` — bring an existing domain, prove control, attach it to projects (rules R82, R105).
//!
//! - **Add** a name (lowercased; no IP, public suffix or platform zone; unique per team), or a
//!   wildcard `*.<name>` of one (spec H06 decision 13), whose record is the apex's. The challenge
//!   is Zero's, byte for byte: TXT `_ever-challenge.<name>` = `ever-verify=<32 hex>`, or a CNAME
//!   there to `<32 hex>.dcv.ever.internal`.
//! - **Verify** (idempotent, pollable): `verifying` while it looks, `verified` only on a real
//!   match, `failed` on none; a DNS failure is `verification-unavailable` and changes nothing.
//!   A verified name is unique across the installation.
//! - **Attach** (verified only; all or nothing; 1–50 projects) and **detach**; each mirrors into
//!   the project's registry entry `deploy.domains[]` as the person, keeping a legacy
//!   `deploy.domain` (R105). A failed Git write defers the mirror, it does not fail the attach.
//! - Pending domains are re-checked every 5 minutes for 72 hours, verified ones daily; a verified
//!   domain whose record disappears becomes `failed` (attachments stay; hosting stops serving it).
//! - The platform **never writes anyone's DNS** unless a workspace connects a DNS provider for a
//!   zone (spec H06 decision 14: then only records it manages, tagged `ever-managed=<id>`); the
//!   installation's own zones are written through the `installation_dns` setting (decision 12a),
//!   and One issues the installation's wildcard for each generated zone they hold, served on
//!   platform nodes only (decision 10b).

#![cfg_attr(
    test,
    allow(
        clippy::unwrap_used,
        clippy::expect_used,
        reason = "assertions in tests are the point"
    )
)]

mod acme;
mod actions;
mod dns;
mod flags;
mod gate;
pub mod generated;
mod kept;
mod names;
mod ops;
mod preflight;
mod proxies;
mod refresh;
mod served;
mod uploads;

use std::sync::{Arc, OnceLock};
use std::time::Duration;

use async_trait::async_trait;
use axum::extract::{Path, State};
use axum::http::StatusCode;
use axum::routing::{get, post};
use axum::{Json, Router};
use ever_one_core::{OneError, Principal};
use ever_one_db::PgPool;
use ever_one_dns_api::Resolvers;
use ever_one_http_api::{
    ApiError, ApiResult, CurrentPrincipal, HttpSurface, TopicAccess, TopicRule,
};
use ever_one_plugin_api::{
    Action, Capability, JobHandler, JobOutcome, Migration, MigrationSet, Plugin, PluginContext,
    PluginError, PluginId, PluginManifest, PluginResult, Registrar, Registration, Schedule,
};
use ever_one_project_registry_api::ProjectDirectory;
use ever_one_tenancy::{Access, TenancyAuthorizer};
use serde::Deserialize;
use serde_json::{Value, json};

use crate::ops::Actor;
pub use crate::ops::{Attached, Challenge, Domain, Mirrored};

/// The manifest.
pub static MANIFEST: PluginManifest = PluginManifest {
    id: PluginId::new("domains"),
    name: "Domains",
    version: "0.1.0",
    description: "Bring a domain, verify it with a DNS record, attach it to projects.",
    capabilities: &[
        Capability::DbOwnSchema,
        Capability::DbReadCore,
        Capability::PluginRoute,
        Capability::Page,
        Capability::RealtimeTopic,
        Capability::JobsEnqueue,
        Capability::ScheduleCron,
        Capability::AssistantTool,
        // The installation's DNS zones (spec H06 decision 12a): their tokens come from variables
        // the settings name; connected zones' tokens are sealed in the store.
        Capability::SecretsRead,
    ],
    permissions: &["domains:read", "domains:write"],
    outbound_hosts: &[],
    env: &[],
    storage: &[],
};

const MIGRATIONS: &[Migration] = &[
    Migration {
        version: 20_261_021_120_000,
        name: "domains",
        sql: include_str!("../migrations/20261021120000_domains.sql"),
    },
    Migration {
        version: 20_261_114_170_000,
        name: "edge_names",
        sql: include_str!("../migrations/20261114170000_edge_names.sql"),
    },
    Migration {
        version: 20_261_115_090_000,
        name: "certificates",
        sql: include_str!("../migrations/20261115090000_certificates.sql"),
    },
    Migration {
        version: 20_261_115_120_000,
        name: "dns",
        sql: include_str!("../migrations/20261115120000_dns.sql"),
    },
    Migration {
        version: 20_261_115_150_000,
        name: "served_hosts",
        sql: include_str!("../migrations/20261115150000_served_hosts.sql"),
    },
    Migration {
        version: 20_261_115_170_000,
        name: "installation_dns",
        sql: include_str!("../migrations/20261115170000_installation_dns.sql"),
    },
    Migration {
        version: 20_261_115_200_000,
        name: "uploaded_certificates",
        sql: include_str!("../migrations/20261115200000_uploaded_certificates.sql"),
    },
    Migration {
        version: 20_261_116_090_000,
        name: "one_dns01",
        sql: include_str!("../migrations/20261116090000_one_dns01.sql"),
    },
    Migration {
        version: 20_261_117_090_000,
        name: "installation_wildcards",
        sql: include_str!("../migrations/20261117090000_installation_wildcards.sql"),
    },
    Migration {
        version: 20_261_122_090_000,
        name: "proxied_domains",
        sql: include_str!("../migrations/20261122090000_proxied_domains.sql"),
    },
    Migration {
        version: 20_261_122_150_000,
        name: "delivered_certificates",
        sql: include_str!("../migrations/20261122150000_delivered_certificates.sql"),
    },
    Migration {
        version: 20_261_123_090_000,
        name: "plugin_certificates",
        sql: include_str!("../migrations/20261123090000_plugin_certificates.sql"),
    },
    Migration {
        version: 20_261_123_180_000,
        name: "gate_codes",
        sql: include_str!("../migrations/20261123180000_gate_codes.sql"),
    },
    Migration {
        version: 20_261_124_100_000,
        name: "gate_oidc",
        sql: include_str!("../migrations/20261124100000_gate_oidc.sql"),
    },
    Migration {
        version: 20_261_124_120_000,
        name: "route_flags",
        sql: include_str!("../migrations/20261124120000_route_flags.sql"),
    },
    Migration {
        version: 20_261_128_090_000,
        name: "domain_hsts",
        sql: include_str!("../migrations/20261128090000_domain_hsts.sql"),
    },
    Migration {
        version: 20_261_129_090_000,
        name: "domain_redirect",
        sql: include_str!("../migrations/20261129090000_domain_redirect.sql"),
    },
    // A node without public ingress: its hosts point at the relay (spec 027 / H06).
    Migration {
        version: 20_261_201_100_000,
        name: "served_relay",
        sql: include_str!("../migrations/20261201100000_served_relay.sql"),
    },
];

const RECHECK_JOB: &str = "domains.recheck";

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields, default)]
struct Settings {
    /// Zones the platform serves itself (never addable as a custom domain).
    reserved: Vec<String>,
    /// The zone of production's generated hosts (spec H06 decision 12; `ever.app` hosted).
    prod_zone: String,
    /// The zone of every other environment's and previews' generated hosts (`ever.app`).
    nonprod_zone: String,
    /// The label prefix of every generated host ([`generated::valid_zones`]): `one-` in
    /// production, `one-dev-` / `one-stage-` on One's own dev and stage, which share the zone
    /// `ever.app` with it and with Ever Works' managed Apps (`one-dev-<resource>-<project>`).
    /// Unset: `one-` when a zone is `ever.app`, empty otherwise.
    host_prefix: Option<String>,
    /// The ACME directory nodes order certificates from (decision 8: Let's Encrypt).
    acme_directory: String,
    /// The ACME account's contact address.
    acme_email: Option<String>,
    /// The installation's own zones One writes the generated hosts' `A`/`AAAA` records into
    /// (decision 12a): provider, zone, and the variable holding its token. None by default: a
    /// self-host with a wildcard record at one server needs no writes. A generated zone one of
    /// them holds also gets the installation's wildcard, issued by One by DNS-01 and served on
    /// platform nodes only (decision 10b).
    installation_dns: Vec<dns::InstallationZone>,
    /// Proxies verification recognises in front of a domain besides the built-in ones
    /// (Cloudflare's published ranges): `[{ name, ranges[] }]` (decision 14a).
    proxies: Vec<proxies::Proxy>,
}

impl Default for Settings {
    fn default() -> Self {
        let zones = generated::Zones::hosted();
        Self {
            reserved: vec!["ever.app".into(), "ever.sh".into(), "ever.co".into()],
            prod_zone: zones.prod,
            nonprod_zone: zones.nonprod,
            host_prefix: None,
            acme_directory: "https://acme-v02.api.letsencrypt.org/directory".into(),
            acme_email: None,
            installation_dns: Vec::new(),
            proxies: Vec::new(),
        }
    }
}

impl Settings {
    /// The generated hosts' zones and prefix: the configured prefix, or the zones' default.
    fn zones(&self) -> generated::Zones {
        generated::Zones {
            prod: self.prod_zone.clone(),
            nonprod: self.nonprod_zone.clone(),
            prefix: self.host_prefix.clone().unwrap_or_else(|| {
                generated::Zones::default_prefix(&self.prod_zone, &self.nonprod_zone).to_owned()
            }),
        }
    }
}

#[derive(Clone)]
pub(crate) struct Deps {
    pub(crate) pool: PgPool,
    pub(crate) tenancy: TenancyAuthorizer,
    pub(crate) projects: ProjectDirectory,
    pub(crate) resolvers: Resolvers,
    pub(crate) reserved: Vec<String>,
    /// The resources (spec H06: a binding names a resource of the workspace).
    pub(crate) specs: Option<ever_one_resources_api::slots::ResourceSpecs>,
    /// Where generated hosts live and the nodes' ACME issuer (spec H06).
    pub(crate) edge: names::EdgeConfig,
    /// The installation's key ring: the keys of kept certificates are sealed with it (spec H06
    /// decision 10a); without it no certificate is kept.
    pub(crate) sealer: Option<Arc<ever_one_crypto::Sealer>>,
    /// The DNS providers that write records into connected zones (spec H06 decision 14).
    pub(crate) writers: ever_one_dns_api::DnsWriters,
    /// The installation's own zones (decision 12a; the `installation_dns` setting).
    pub(crate) installation_dns: Vec<dns::InstallationZone>,
    /// The targets that send a resource's edge scopes again when its names change.
    pub(crate) refresh: Option<ever_one_edge_api::EdgeRefresh>,
    /// The proxies verification recognises (built-in and the `proxies` setting).
    pub(crate) proxies: Vec<proxies::Proxy>,
    /// One's own address: where a gated route's visitors sign in.
    pub(crate) public_url: String,
}

/// The plugin.
#[derive(Default)]
pub struct DomainsPlugin {
    deps: OnceLock<Deps>,
}

impl DomainsPlugin {
    /// A fresh plugin.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }
}

fn settings(config: &Value) -> PluginResult<Settings> {
    if config.is_null() {
        return Ok(Settings::default());
    }
    let mut s: Settings =
        serde_json::from_value(config.clone()).map_err(|e| PluginError::config(MANIFEST.id, e))?;
    s.installation_dns = std::mem::take(&mut s.installation_dns)
        .into_iter()
        .map(dns::InstallationZone::checked)
        .collect::<Result<_, _>>()
        .map_err(|e| PluginError::config(MANIFEST.id, e))?;
    s.proxies = std::mem::take(&mut s.proxies)
        .into_iter()
        .map(proxies::Proxy::checked)
        .collect::<Result<_, _>>()
        .map_err(|e| PluginError::config(MANIFEST.id, e))?;
    if !generated::valid_prefix(&s.zones().prefix) {
        return Err(PluginError::config(
            MANIFEST.id,
            "host_prefix must be empty or a label start ending in one `-` (`dev-`, `stage-`), at most 16 characters",
        ));
    }
    if !generated::valid_zones(&s.zones()) {
        return Err(PluginError::config(
            MANIFEST.id,
            "on the shared zone `ever.app` host_prefix must start with `one-` (`one-`, `one-dev-`): Ever Works' Apps hold every other label there",
        ));
    }
    let mut zones: Vec<&str> = s.installation_dns.iter().map(|z| z.zone.as_str()).collect();
    zones.sort_unstable();
    if zones.windows(2).any(|w| w[0] == w[1]) {
        return Err(PluginError::config(
            MANIFEST.id,
            "installation_dns names a zone twice",
        ));
    }
    Ok(s)
}

/// A DNS failure is its own problem (`verification-unavailable`), never "failed".
fn problem(e: OneError) -> ApiError {
    match e {
        OneError::Upstream { service, message } if service == "dns" => ApiError {
            kind: "verification-unavailable",
            status: 503,
            title: "DNS could not be checked",
            detail: message
                .strip_prefix("verification-unavailable: ")
                .unwrap_or(&message)
                .to_owned(),
            reason: None,
        },
        other => ApiError::from(other),
    }
}

async fn actor(deps: &Deps, p: &Principal, permission: &str) -> ApiResult<Actor> {
    let a = Access::require(&deps.pool, &deps.tenancy, p, permission).await?;
    Ok(Actor {
        principal: a.principal,
        account: a.account,
        workspace: a.workspace,
    })
}

/// Spec 044 / H23: `domains:read` held somewhere (a read then keeps what the principal reaches,
/// `ops::visible`).
async fn reader(deps: &Deps, p: &Principal) -> ApiResult<Actor> {
    let a = Access::require_anywhere(&deps.pool, &deps.tenancy, p, "domains:read").await?;
    Ok(Actor {
        principal: a.principal,
        account: a.account,
        workspace: a.workspace,
    })
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Connect {
    provider: String,
    zone: String,
    token: String,
}

async fn dns_list(
    State(deps): State<Deps>,
    CurrentPrincipal(p): CurrentPrincipal,
) -> ApiResult<Json<Vec<dns::Connection>>> {
    let a = actor(&deps, &p, "domains:read").await?;
    Ok(Json(dns::connections(&deps.pool, a.workspace).await?))
}

async fn dns_connect(
    State(deps): State<Deps>,
    CurrentPrincipal(p): CurrentPrincipal,
    Json(body): Json<Connect>,
) -> ApiResult<(StatusCode, Json<dns::Connection>)> {
    let a = actor(&deps, &p, "domains:write").await?;
    Ok((
        StatusCode::CREATED,
        Json(dns::connect(&deps, &a, &body.provider, &body.zone, &body.token).await?),
    ))
}

async fn dns_disconnect(
    State(deps): State<Deps>,
    CurrentPrincipal(p): CurrentPrincipal,
    Path(id): Path<String>,
) -> ApiResult<Json<Value>> {
    let a = actor(&deps, &p, "domains:write").await?;
    let left = dns::disconnect(&deps, &a, &id).await?;
    Ok(Json(json!({ "disconnected": id, "records_left": left })))
}

async fn dns_records(
    State(deps): State<Deps>,
    CurrentPrincipal(p): CurrentPrincipal,
    Path(id): Path<String>,
) -> ApiResult<Json<Vec<dns::Managed>>> {
    let a = actor(&deps, &p, "domains:read").await?;
    Ok(Json(dns::records(&deps.pool, a.workspace, &id).await?))
}

async fn dns_sync(
    State(deps): State<Deps>,
    CurrentPrincipal(p): CurrentPrincipal,
    Path(id): Path<String>,
) -> ApiResult<Json<dns::Synced>> {
    let a = actor(&deps, &p, "domains:write").await?;
    dns::records(&deps.pool, a.workspace, &id).await?;
    Ok(Json(dns::sync(&deps, &id).await?))
}

async fn dns_replace(
    State(deps): State<Deps>,
    CurrentPrincipal(p): CurrentPrincipal,
    Path(id): Path<String>,
) -> ApiResult<Json<dns::Managed>> {
    let a = actor(&deps, &p, "domains:write").await?;
    Ok(Json(dns::confirm_replace(&deps, &a, &id).await?))
}

async fn list(
    State(deps): State<Deps>,
    CurrentPrincipal(p): CurrentPrincipal,
) -> ApiResult<Json<Vec<Domain>>> {
    let a = reader(&deps, &p).await?;
    let all = {
        let mut conn = deps
            .pool
            .acquire()
            .await
            .map_err(|e| ApiError::from(ops::pg(e)))?;
        ops::list(&mut conn, a.workspace).await?
    };
    Ok(Json(ops::visible(&deps, &p, a.workspace, all).await?))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Add {
    name: String,
    method: Option<String>,
}

async fn add(
    State(deps): State<Deps>,
    CurrentPrincipal(p): CurrentPrincipal,
    Json(body): Json<Add>,
) -> ApiResult<(StatusCode, Json<Domain>)> {
    let a = actor(&deps, &p, "domains:write").await?;
    Ok((
        StatusCode::CREATED,
        Json(ops::add(&deps, &a, &body.name, body.method.as_deref()).await?),
    ))
}

async fn show(
    State(deps): State<Deps>,
    CurrentPrincipal(p): CurrentPrincipal,
    Path(name): Path<String>,
) -> ApiResult<Json<Domain>> {
    let a = reader(&deps, &p).await?;
    let domain = {
        let mut conn = deps
            .pool
            .acquire()
            .await
            .map_err(|e| ApiError::from(ops::pg(e)))?;
        ops::get(&mut conn, a.workspace, &name).await?
    };
    // Outside what a binding reaches, a domain is not found (decision 10).
    ops::visible(&deps, &p, a.workspace, vec![domain])
        .await?
        .pop()
        .map(Json)
        .ok_or_else(|| ApiError::from(OneError::not_found("domain")))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct GateStart {
    host: String,
    #[serde(rename = "return", default = "slash")]
    back: String,
}

fn slash() -> String {
    "/".to_owned()
}

/// `POST /v1/domains/forward-auth/start` (spec H06 decision 4a): the console's `/gate` page
/// asks for the signed-in person's way back to a gated app's host.
async fn gate_start(
    State(deps): State<Deps>,
    CurrentPrincipal(p): CurrentPrincipal,
    Json(body): Json<GateStart>,
) -> ApiResult<Json<Value>> {
    let redirect = gate::start(&deps.pool, &p, &body.host, &body.back).await?;
    Ok(Json(json!({ "redirect": redirect })))
}

async fn verify(
    State(deps): State<Deps>,
    CurrentPrincipal(p): CurrentPrincipal,
    Path(name): Path<String>,
) -> ApiResult<Json<Domain>> {
    let a = actor(&deps, &p, "domains:write").await?;
    ops::verify(&deps, &a.principal, a.workspace, &name)
        .await
        .map(Json)
        .map_err(problem)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Projects {
    projects: Vec<String>,
}

async fn attach(
    State(deps): State<Deps>,
    CurrentPrincipal(p): CurrentPrincipal,
    Path(name): Path<String>,
    Json(body): Json<Projects>,
) -> ApiResult<Json<Value>> {
    let a = actor(&deps, &p, "domains:write").await?;
    let mirrored = ops::attach(&deps, &a, &name, &body.projects).await?;
    Ok(Json(json!({ "mirrored": mirrored })))
}

async fn detach(
    State(deps): State<Deps>,
    CurrentPrincipal(p): CurrentPrincipal,
    Path(name): Path<String>,
    Json(body): Json<Projects>,
) -> ApiResult<Json<Value>> {
    let a = actor(&deps, &p, "domains:write").await?;
    let mirrored = ops::detach(&deps, &a, &name, &body.projects).await?;
    Ok(Json(json!({ "mirrored": mirrored })))
}

async fn remove(
    State(deps): State<Deps>,
    CurrentPrincipal(p): CurrentPrincipal,
    Path(name): Path<String>,
) -> ApiResult<StatusCode> {
    let a = actor(&deps, &p, "domains:write").await?;
    ops::remove(&deps, &a, &name).await?;
    Ok(StatusCode::NO_CONTENT)
}

/// Domains attached to one project (the project's Domains tab).
async fn of_project(
    State(deps): State<Deps>,
    CurrentPrincipal(p): CurrentPrincipal,
    Path(slug): Path<String>,
) -> ApiResult<Json<Vec<Domain>>> {
    let a = reader(&deps, &p).await?;
    let project = deps.projects.resolve(a.workspace, &slug).await?;
    if !deps
        .tenancy
        .visible(&p, a.workspace, "domains:read")
        .await?
        .matches(&project.access_scope())
    {
        return Err(OneError::not_found("project").into());
    }
    let mut conn = deps
        .pool
        .acquire()
        .await
        .map_err(|e| ApiError::from(ops::pg(e)))?;
    Ok(Json(
        ops::list(&mut conn, a.workspace)
            .await?
            .into_iter()
            .filter(|d| d.attached.iter().any(|x| x.project_id == project.id))
            .collect(),
    ))
}

struct Recheck(Deps);

/// Opens and moves on One's DNS-01 orders.
struct CertificatesIssue(Deps);

#[async_trait]
impl JobHandler for CertificatesIssue {
    fn kind(&self) -> &'static str {
        acme::ISSUE_JOB
    }

    async fn run(&self, _payload: Value) -> JobOutcome {
        match acme::run(&self.0).await {
            Ok(n) => {
                if n > 0 {
                    tracing::info!(issued = n, "certificates issued by DNS-01");
                }
                JobOutcome::Done
            }
            Err(e) => e.into(),
        }
    }
}

/// Warns about uploaded certificates that end soon.
struct CertificatesExpiry(Deps);

#[async_trait]
impl JobHandler for CertificatesExpiry {
    fn kind(&self) -> &'static str {
        kept::EXPIRY_JOB
    }

    async fn run(&self, _payload: Value) -> JobOutcome {
        match uploads::warn_expiring(&self.0).await {
            Ok(n) => {
                if n > 0 {
                    tracing::info!(warnings = n, "uploaded certificates end soon");
                }
                JobOutcome::Done
            }
            Err(e) => e.into(),
        }
    }
}

/// Drops the kept certificates no host needs.
struct CertificatesSweep(Deps);

#[async_trait]
impl JobHandler for CertificatesSweep {
    fn kind(&self) -> &'static str {
        kept::SWEEP_JOB
    }

    async fn run(&self, _payload: Value) -> JobOutcome {
        match kept::sweep(&self.0.pool).await {
            Ok(gone) => {
                if gone > 0 {
                    tracing::info!(gone, "kept certificates no host needs were dropped");
                }
                JobOutcome::Done
            }
            Err(e) => e.into(),
        }
    }
}

/// Sends one resource's edge scopes again (`{"workspace", "environment", "resource"}`).
struct EdgeRefreshJob(Deps);

#[async_trait]
impl JobHandler for EdgeRefreshJob {
    fn kind(&self) -> &'static str {
        refresh::REFRESH_JOB
    }

    async fn run(&self, payload: Value) -> JobOutcome {
        let Some(renamed) = refresh::renamed(&payload) else {
            return JobOutcome::Park(format!("not a resource to refresh: {payload}"));
        };
        let Some(slot) = &self.0.refresh else {
            return JobOutcome::Done;
        };
        match slot.refresh(&renamed).await {
            Ok(sent) => {
                tracing::debug!(resource = %renamed.resource, sent, "edge scopes sent again");
                JobOutcome::Done
            }
            Err(e) => JobOutcome::Retry(e.to_string()),
        }
    }
}

/// Syncs one connected zone (`{"connection": id}`) or every one (`{}`).
struct DnsSync(Deps);

#[async_trait]
impl JobHandler for DnsSync {
    fn kind(&self) -> &'static str {
        dns::SYNC_JOB
    }

    async fn run(&self, payload: Value) -> JobOutcome {
        let ids = if let Some(id) = payload.get("connection").and_then(Value::as_str) {
            vec![id.to_owned()]
        } else {
            if let Err(e) =
                dns::ensure_installation(&self.0.pool, &self.0.installation_dns, false).await
            {
                return e.into();
            }
            match dns::all(&self.0.pool).await {
                Ok(ids) => ids,
                Err(e) => return e.into(),
            }
        };
        for id in ids {
            // One zone's provider trouble never stops the pass; the connection says why.
            if let Err(e) = dns::sync(&self.0, &id).await {
                tracing::debug!(connection = %id, error = %e, "dns sync");
            }
        }
        JobOutcome::Done
    }
}

#[async_trait]
impl JobHandler for Recheck {
    fn kind(&self) -> &'static str {
        RECHECK_JOB
    }

    async fn run(&self, _payload: Value) -> JobOutcome {
        let due = match ops::due(&self.0).await {
            Ok(d) => d,
            Err(e) => return e.into(),
        };
        for (workspace, name) in due {
            // One domain's DNS trouble never stops the pass.
            if let Err(e) = ops::verify(&self.0, &Principal::System, workspace, &name).await {
                tracing::debug!(%name, error = %e, "domain re-check");
            }
        }
        JobOutcome::Done
    }
}

#[async_trait]
impl Plugin for DomainsPlugin {
    fn manifest(&self) -> &'static PluginManifest {
        &MANIFEST
    }

    /// Spec 044 / H23: role bindings read the domains attached to the projects they reach;
    /// writing a domain stays the workspace role's.
    fn hosting_verbs(&self) -> bool {
        true
    }

    fn migrations(&self) -> Option<MigrationSet> {
        Some(MigrationSet {
            schema: "p_domains",
            migrations: MIGRATIONS,
        })
    }

    fn sealed_columns(&self) -> &'static [ever_one_plugin_api::SealedColumn] {
        // The keys of the certificates nodes obtained (spec 027 / H06 decision 10a), the tokens
        // of connected DNS providers (decision 14), and One's ACME account per directory.
        &[
            ever_one_plugin_api::SealedColumn {
                table: "p_domains.certificates",
                column: "key_sealed",
                key: &["workspace_id", "host", "source"],
                aad: "domains:certificate:{workspace_id}:{host}:{source}",
                seals_plain: false,
            },
            ever_one_plugin_api::SealedColumn {
                table: "p_domains.dns_providers",
                column: "token_sealed",
                key: &["workspace_id", "id"],
                aad: "domains:dns-provider:{workspace_id}:{id}",
                seals_plain: false,
            },
            ever_one_plugin_api::SealedColumn {
                table: "p_domains.acme_accounts",
                column: "credentials_sealed",
                key: &["directory"],
                aad: "domains:acme-account:{directory}",
                seals_plain: false,
            },
        ]
    }

    fn configure(&self, config: &Value) -> PluginResult<()> {
        settings(config).map(|_| ())
    }

    async fn init(&self, cx: &PluginContext) -> PluginResult<()> {
        let r = cx.resources();
        let config = settings(cx.config())?;
        let deps = Deps {
            pool: r.require::<PgPool>(MANIFEST.id)?,
            tenancy: r.require::<TenancyAuthorizer>(MANIFEST.id)?,
            projects: r.require::<ProjectDirectory>(MANIFEST.id)?,
            resolvers: r.require::<Resolvers>(MANIFEST.id)?,
            reserved: config.reserved.clone(),
            specs: r.get::<ever_one_resources_api::slots::ResourceSpecs>(),
            edge: names::EdgeConfig {
                zones: config.zones(),
                acme_directory: config.acme_directory,
                acme_email: config.acme_email,
            },
            sealer: r.get::<Arc<ever_one_crypto::Sealer>>(),
            writers: r.get::<ever_one_dns_api::DnsWriters>().unwrap_or_default(),
            installation_dns: config.installation_dns,
            refresh: r.get::<ever_one_edge_api::EdgeRefresh>(),
            proxies: proxies::known(config.proxies),
            public_url: r
                .get::<ever_one_http_api::PublicUrl>()
                .map_or_else(|| "http://localhost:8970".to_owned(), |u| u.0),
        };
        // The installation's zones become connections now; a store that is not ready yet is
        // caught up by the hourly pass.
        if let Err(e) = dns::ensure_installation(&deps.pool, &deps.installation_dns, true).await {
            tracing::warn!(error = %e, "installation DNS zones not recorded yet");
        }
        // The names a route answers on a node (spec H06): the node target asks through the slot.
        if let Some(slot) = r.get::<ever_one_edge_api::EdgeNames>() {
            slot.install(names::provider(&deps))
                .map_err(|e| PluginError::init(MANIFEST.id, e))?;
        }
        // Spec 083 / H62: whether the domain a deploy names can be bound and answer.
        if let Some(checks) = r.get::<ever_one_preflight_api::PreflightChecks>() {
            checks.register(Arc::new(preflight::DomainVerifiable {
                pool: deps.pool.clone(),
                authorizer: Arc::new(deps.tenancy.clone()),
            }));
        }
        let _ = self.deps.set(deps);
        Ok(())
    }

    fn register(&self, registrar: &mut Registrar<'_>) -> PluginResult<Vec<Registration>> {
        Ok(vec![
            registrar.page("/domains")?,
            // The `platform` gate's sign-in: a visitor of a gated app signs in here.
            registrar.page("/gate")?,
            registrar.page("/projects/:project/domains")?,
        ])
    }

    fn job_handlers(&self) -> Vec<Arc<dyn JobHandler>> {
        self.deps
            .get()
            .map(|d| {
                vec![
                    Arc::new(Recheck(d.clone())) as Arc<dyn JobHandler>,
                    Arc::new(DnsSync(d.clone())),
                    Arc::new(EdgeRefreshJob(d.clone())),
                    Arc::new(CertificatesSweep(d.clone())),
                    Arc::new(CertificatesExpiry(d.clone())),
                    Arc::new(CertificatesIssue(d.clone())),
                ]
            })
            .unwrap_or_default()
    }

    fn schedules(&self) -> Vec<Schedule> {
        vec![
            Schedule {
                kind: RECHECK_JOB,
                every: Duration::from_mins(5),
                payload: json!({}),
            },
            // Decision 14a: the hourly pass rewrites what someone deleted and removes strays.
            Schedule {
                kind: dns::SYNC_JOB,
                every: Duration::from_hours(1),
                payload: json!({}),
            },
            // Decision 16: kept certificates no host needs any more go, daily.
            Schedule {
                kind: kept::SWEEP_JOB,
                every: Duration::from_hours(24),
                payload: json!({}),
            },
            // Decision 9: uploaded certificates that end soon are warned about.
            Schedule {
                kind: kept::EXPIRY_JOB,
                every: Duration::from_hours(6),
                payload: json!({}),
            },
            // Decision 8: One's DNS-01 orders move on every minute.
            Schedule {
                kind: acme::ISSUE_JOB,
                every: Duration::from_mins(1),
                payload: json!({}),
            },
        ]
    }

    fn actions(&self) -> Vec<Arc<dyn Action>> {
        self.deps.get().map(actions::all).unwrap_or_default()
    }
}

impl HttpSurface for DomainsPlugin {
    fn plugin(&self) -> PluginId {
        MANIFEST.id
    }

    fn router(&self) -> Router {
        let Some(deps) = self.deps.get().cloned() else {
            return Router::new();
        };
        Router::new()
            .route("/", get(list).post(add))
            .route("/project/{slug}", get(of_project))
            .route("/{name}", get(show).delete(remove))
            .route("/{name}/verify", post(verify))
            .route("/{name}/attach", post(attach))
            .route("/{name}/detach", post(detach))
            .route("/dns-providers", get(dns_list).post(dns_connect))
            .route("/dns-providers/{id}", axum::routing::delete(dns_disconnect))
            .route("/dns-providers/{id}/records", get(dns_records))
            .route("/dns-providers/{id}/sync", post(dns_sync))
            .route("/dns-records/{id}/replace", post(dns_replace))
            .route("/forward-auth/start", post(gate_start))
            .with_state(deps)
    }

    fn topics(&self) -> &'static [TopicRule] {
        &[TopicRule {
            prefix: "domains:",
            access: TopicAccess::Workspace {
                permission: "domains:read",
            },
        }]
    }
    fn event_fields(&self) -> &'static [(&'static str, &'static [&'static str])] {
        &[
            ("domain.added", &["name", "method"]),
            ("domain.verified", &["name", "status", "previous"]),
            ("domain.failed", &["name", "status", "previous"]),
            ("domain.checked", &["name", "status"]),
            ("domain.attached", &["name", "project_id", "project"]),
            ("domain.detached", &["name", "project_id", "project"]),
            ("domain.removed", &["name"]),
            ("route.maintenance", &["resource", "routes", "maintenance"]),
            ("domain.hsts_changed", &["name", "hsts"]),
            ("domain.redirect_changed", &["name", "redirect"]),
            ("certificate.uploaded", &["host", "not_after", "issuer"]),
            ("certificate.removed", &["host"]),
            ("certificate.expiring", &["host", "days", "days_left"]),
            ("certificate.issued", &["host", "not_after", "issuer"]),
            (
                "certificate.put",
                &["host", "plugin", "resource", "not_after", "issuer"],
            ),
            ("certificate.withdrawn", &["host", "plugin", "resource"]),
            ("dns.connected", &["provider", "zone"]),
            ("dns.disconnected", &["zone", "records_left"]),
            (
                "dns.replace-confirmed",
                &["name", "type", "value", "replaces"],
            ),
        ]
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    #[test]
    fn installation_zones_are_checked_and_named_once() {
        let one = json!({ "provider": "fake", "zone": "Ever.App", "token_env": "ONE_DNS_TOKEN" });
        let s = super::settings(&json!({ "installation_dns": [one.clone()] })).unwrap();
        assert_eq!(s.installation_dns[0].zone, "ever.app");
        assert!(super::settings(&json!({ "installation_dns": [one.clone(), one] })).is_err());
        assert!(
            super::settings(
                &json!({ "installation_dns": [{ "provider": "fake", "zone": "ever.app" }] })
            )
            .is_err(),
            "the token's variable is required"
        );
        assert!(
            super::settings(&json!({}))
                .unwrap()
                .installation_dns
                .is_empty()
        );
    }
}
