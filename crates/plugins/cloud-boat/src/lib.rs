//! Read-only Boat organization inventory for connected accounts.
//! Sandboxes have their own discovery kind and cannot be adopted as servers.

#[cfg(test)]
mod tests;

use std::collections::BTreeSet;
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use ever_one_account_api::{
    AccountCx, AccountError, AccountProvider, AccountProviders, AccountScans, AccountSource,
    ConnectMethod, Credential, Described, Family, Field, ListPage, Method, ProviderObject,
    RateBudget, SecretValue, Verified, kinds,
};
use ever_one_discovery_api::{ItemKinds, Sources, State};
use ever_one_plugin_api::{
    Capability, Plugin, PluginContext, PluginError, PluginId, PluginManifest, PluginResult,
    Registrar, Registration,
};
use serde::Deserialize;
use serde_json::Value;

static MANIFEST: PluginManifest = PluginManifest {
    id: PluginId::new("cloud-boat"),
    name: "Boat",
    version: "0.1.0",
    description: "Discover sandboxes billed to one Boat organization.",
    capabilities: &[Capability::HttpOutbound],
    permissions: &[],
    outbound_hosts: &["boat.dev"],
    env: &[],
    storage: &[],
};

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Settings {
    #[serde(default)]
    enabled: bool,
}

fn enabled(config: &Value) -> PluginResult<bool> {
    if config.is_null() {
        return Ok(false);
    }
    serde_json::from_value::<Settings>(config.clone())
        .map(|s| s.enabled)
        .map_err(|e| PluginError::config(MANIFEST.id, e))
}

/// Inventory plugin for one Boat organization per connection.
pub struct BoatPlugin;

#[async_trait]
impl Plugin for BoatPlugin {
    fn manifest(&self) -> &'static PluginManifest {
        &MANIFEST
    }

    fn configure(&self, config: &Value) -> PluginResult<()> {
        enabled(config).map(|_| ())
    }

    async fn init(&self, cx: &PluginContext) -> PluginResult<()> {
        if !enabled(cx.config())? {
            return Ok(());
        }
        let r = cx.resources();
        if let (Some(accounts), Some(scans), Some(sources), Some(items)) = (
            r.get::<AccountProviders>(),
            r.get::<AccountScans>(),
            r.get::<Sources>(),
            r.get::<ItemKinds>(),
        ) {
            let provider = Arc::new(Boat::new("https://boat.dev")?);
            accounts
                .register(provider.clone())
                .map_err(|e| PluginError::init(MANIFEST.id, e))?;
            sources.register(Arc::new(AccountSource::new(provider.as_ref(), scans)));
            kinds::register(&items);
        }
        Ok(())
    }

    fn register(&self, _registrar: &mut Registrar<'_>) -> PluginResult<Vec<Registration>> {
        Ok(Vec::new())
    }
}

const ORGS: &str = "/api/v1/orgs";
const SANDBOXES: &str = "/api/v1/sandboxes";
const LIMIT: usize = 100;
const FIELDS: &[Field] = &[
    Field {
        name: "organization_id",
        label: "Organization ID",
        secret: false,
        multiline: false,
        help: "Choose the team_ ID from GET /orgs. Personal wallets are unsupported.",
    },
    Field {
        name: "token",
        label: "Scoped organization API key",
        secret: true,
        multiline: false,
        help: "Use an expiring organization key with account.read and sandbox.read only.",
    },
];

struct Scope<'a> {
    org: &'a str,
    key: &'a str,
}

fn scope(credential: &Credential) -> Result<Scope<'_>, AccountError> {
    let field = |key| {
        credential
            .get(key)
            .map(SecretValue::expose)
            .unwrap_or_default()
    };
    let org = field("organization_id");
    if !org.strip_prefix("team_").is_some_and(|id| {
        id.len() == 36
            && id.bytes().enumerate().all(|(i, b)| {
                if matches!(i, 8 | 13 | 18 | 23) {
                    b == b'-'
                } else {
                    b.is_ascii_hexdigit()
                }
            })
    }) {
        return Err(AccountError::Invalid(
            "expected a Boat team_ organization ID".into(),
        ));
    }
    // The secret backend can rotate fields independently of the saved connection.
    if credential
        .external_id()
        .is_some_and(|expected| expected != org)
    {
        return Err(AccountError::Unauthorized(
            "the credential selects a different Boat organization".into(),
        ));
    }
    let key = field("token");
    if !key
        .strip_prefix("boat_")
        .is_some_and(|value| !value.is_empty() && value.bytes().all(|b| b.is_ascii_graphic()))
    {
        return Err(AccountError::Invalid(
            "expected a scoped Boat API key".into(),
        ));
    }
    Ok(Scope { org, key })
}

fn valid_id(id: &str) -> bool {
    id.strip_prefix("bx_").is_some_and(|s| {
        s.len() == 8
            && s.bytes()
                .all(|b| b"23456789abcdefghjkmnpqrstuvwxyz".contains(&b))
    })
}

fn invalid() -> AccountError {
    AccountError::Invalid("invalid or incomplete Boat inventory response".into())
}

fn valid_cursor(cursor: &str) -> bool {
    (1..=2048).contains(&cursor.len()) && cursor.bytes().all(|b| b.is_ascii_graphic())
}

struct Boat {
    http: reqwest::Client,
    base: String,
}

impl Boat {
    // The operator cannot override the API host. Tests substitute their loopback server.
    fn new(base: &str) -> PluginResult<Self> {
        let http = ever_one_outbound::builder(&MANIFEST, [base])
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .map_err(|e| PluginError::init(MANIFEST.id, e))?;
        Ok(Self {
            http,
            base: base.into(),
        })
    }

    async fn read(
        cx: &AccountCx<'_>,
        selected: &Scope<'_>,
        request: reqwest::RequestBuilder,
    ) -> Result<Reply, AccountError> {
        let timeout = cx.remaining().min(Duration::from_secs(15));
        if timeout.is_zero() {
            return Err(AccountError::Transient(
                "the request deadline passed".into(),
            ));
        }
        let response = request
            .bearer_auth(selected.key)
            .timeout(timeout)
            .send()
            .await
            .map_err(|_| AccountError::Transient("Boat did not answer".into()))?;
        match response.status().as_u16() {
            200 => ever_one_outbound::json_capped(response, ever_one_outbound::DEFAULT_BODY_CAP)
                .await
                .map_err(|error| match error {
                    ever_one_outbound::BodyError::Read(_) => {
                        AccountError::Transient("incomplete Boat response".into())
                    }
                    _ => invalid(),
                }),
            401 => Err(AccountError::Unauthorized(
                "Boat refused the API key.".into(),
            )),
            403 => Err(AccountError::Forbidden {
                kind: kinds::SANDBOX.into(),
            }),
            404 => Err(AccountError::NotFound),
            429 => Err(AccountError::RateLimited {
                retry_after: response
                    .headers()
                    .get(reqwest::header::RETRY_AFTER)
                    .and_then(|v| v.to_str().ok()?.trim().parse::<u32>().ok())
                    .map(|seconds| Duration::from_secs(seconds.into())),
            }),
            408 | 500..=599 => Err(AccountError::Transient("Boat is unavailable".into())),
            _ => Err(AccountError::Invalid(
                "Boat refused the inventory request".into(),
            )),
        }
    }

    async fn page(
        &self,
        cx: &AccountCx<'_>,
        selected: &Scope<'_>,
        cursor: Option<&str>,
        search: Option<&str>,
    ) -> Result<ListPage, AccountError> {
        if cursor.is_some_and(|value| !valid_cursor(value)) {
            return Err(invalid());
        }
        // An empty page has no team IDs. Verify membership independently on every read.
        let request = self.http.get(format!("{}{ORGS}", self.base));
        let Reply::Orgs { ok: true, orgs } = Self::read(cx, selected, request).await? else {
            return Err(invalid());
        };
        let mut matches = orgs.iter().filter(|row| row.id == selected.org);
        if matches.next().is_none_or(|org| org.kind != "org") || matches.next().is_some() {
            return Err(AccountError::Invalid(
                "Boat could not confirm membership in this organization".into(),
            ));
        }

        // Always select the ID. An account's active billing wallet can change between calls.
        let mut request = self
            .http
            .get(format!("{}{SANDBOXES}", self.base))
            .query(&[
                ("org", selected.org),
                ("orderBy", "createdAt"),
                ("sort", "asc"),
            ])
            .query(&[("limit", LIMIT)]);
        if let Some(cursor) = cursor {
            request = request.query(&[("cursor", cursor)]);
        }
        if let Some(search) = search {
            request = request.query(&[("q", search)]);
        }
        let Reply::Sandboxes {
            ok: true,
            sandboxes,
            page,
        } = Self::read(cx, selected, request).await?
        else {
            return Err(invalid());
        };
        if page.limit != LIMIT
            || sandboxes.len() > LIMIT
            || page.has_more != page.next_cursor.is_some()
            || page.next_cursor.as_deref().is_some_and(|next| {
                sandboxes.is_empty() || !valid_cursor(next) || Some(next) == cursor
            })
        {
            return Err(invalid());
        }
        let mut seen = BTreeSet::new();
        let mut objects = Vec::with_capacity(sandboxes.len());
        for sandbox in sandboxes {
            if sandbox.team.id != selected.org
                || !valid_id(&sandbox.id)
                || !seen.insert(sandbox.id.clone())
            {
                return Err(invalid());
            }
            objects.push(sandbox.object());
        }
        Ok(ListPage {
            objects,
            next: page.next_cursor,
            calls: 2,
        })
    }
}

#[derive(Deserialize)]
#[serde(tag = "type")]
enum Reply {
    #[serde(rename = "org.list")]
    Orgs { ok: bool, orgs: Vec<Org> },
    #[serde(rename = "sandbox.list")]
    Sandboxes {
        ok: bool,
        sandboxes: Vec<Sandbox>,
        #[serde(rename = "pageInfo")]
        page: PageInfo,
    },
}

#[derive(Deserialize)]
struct Org {
    id: String,
    #[serde(rename = "type")]
    kind: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct PageInfo {
    limit: usize,
    has_more: bool,
    #[serde(deserialize_with = "Option::deserialize")]
    next_cursor: Option<String>,
}

#[derive(Deserialize)]
struct Team {
    id: String,
}

// Deliberately omit free-form names, user identities, URLs, network and session data.
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Sandbox {
    id: String,
    team: Team,
    state: String,
    #[serde(rename = "type")]
    size: Option<String>,
    health: Option<String>,
    access: Option<String>,
    snapshot_available: bool,
}

impl Sandbox {
    fn object(self) -> ProviderObject {
        let (state, status) = match self.state.as_str() {
            s @ ("running" | "ready" | "idle") => (State::Running, s),
            "archived" => (State::Stopped, "archived"),
            s @ ("error" | "cancelled") => (State::Failed, s),
            s @ ("init" | "provisioning" | "provisioned" | "cloning" | "archiving") => {
                (State::Unknown, s)
            }
            _ => (State::Unknown, "unknown"),
        };
        let mut object = ProviderObject::new(kinds::SANDBOX, &self.id, &self.id)
            .fact("status", status)
            .fact("snapshot_available", self.snapshot_available)
            .fact(
                "size",
                self.size
                    .filter(|s| matches!(s.as_str(), "small" | "default" | "large" | "xlarge")),
            )
            .fact(
                "health",
                self.health
                    .filter(|s| matches!(s.as_str(), "ok" | "degraded")),
            )
            .fact(
                "access",
                self.access
                    .filter(|s| matches!(s.as_str(), "owner" | "use" | "view")),
            );
        object.state = state;
        object
    }
}

#[async_trait]
impl AccountProvider for Boat {
    fn id(&self) -> &'static str {
        "boat"
    }
    fn source_kind(&self) -> &'static str {
        "account.boat"
    }
    fn title(&self) -> &'static str {
        MANIFEST.name
    }
    fn family(&self) -> Family {
        Family::Cloud
    }
    fn connect_methods(&self) -> Vec<ConnectMethod> {
        vec![ConnectMethod {
            method: Method::Token,
            fields: FIELDS,
            scopes: "An expiring organization API key with account.read and sandbox.read.",
        }]
    }
    fn capabilities(&self) -> Vec<&'static str> {
        vec![kinds::SANDBOX]
    }
    fn read_cost(&self) -> u32 {
        // Check membership and then the selected wallet, even on an empty page.
        2
    }
    fn rate_budget(&self) -> RateBudget {
        RateBudget {
            per_hour: 1800,
            burst: 20,
        }
    }

    async fn verify(&self, cx: &AccountCx<'_>) -> Result<Verified, AccountError> {
        let selected = scope(cx.credential)?;
        // An organization key may have access to fewer wallets than /orgs lists.
        self.page(cx, &selected, None, None).await?;
        Ok(Verified {
            external_id: selected.org.into(),
            external_name: "Boat organization".into(),
            ..Verified::default()
        })
    }

    async fn list(
        &self,
        cx: &AccountCx<'_>,
        kind: &str,
        page: Option<&str>,
    ) -> Result<ListPage, AccountError> {
        if kind != kinds::SANDBOX {
            return Err(AccountError::Unsupported(
                "Boat lists sandboxes only".into(),
            ));
        }
        self.page(cx, &scope(cx.credential)?, page, None).await
    }

    async fn describe(
        &self,
        cx: &AccountCx<'_>,
        kind: &str,
        native_id: &str,
        values: bool,
    ) -> Result<Described, AccountError> {
        if kind != kinds::SANDBOX || values {
            return Err(AccountError::Unsupported(
                "Boat only describes sandbox metadata".into(),
            ));
        }
        if !valid_id(native_id) {
            return Err(AccountError::Invalid("invalid Boat sandbox ID".into()));
        }
        // The individual sandbox endpoint does not document an organization selector.
        // Query the scoped list instead. A search match alone is insufficient.
        let page = self
            .page(cx, &scope(cx.credential)?, None, Some(native_id))
            .await?;
        let object = page
            .objects
            .into_iter()
            .find(|row| row.native_id == native_id)
            .ok_or_else(|| {
                if page.next.is_some() {
                    invalid()
                } else {
                    AccountError::NotFound
                }
            })?;
        Ok(Described {
            details: serde_json::to_value(&object.facts).map_err(|_| invalid())?,
            object,
            values: None,
        })
    }
}
