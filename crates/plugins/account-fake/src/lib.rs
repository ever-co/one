//! `account-fake` — the fake account provider and importer (spec 081 / H60): the second provider
//! of the `account` and `importer` seams (constitution I), for tests, demos and the end-to-end
//! suite.
//!
//! Registers only with `{"enabled": true}` (or `ONE_ACCOUNT_FAKE=1`); never in production by
//! accident. It registers:
//!
//! - the provider `fake` (source `account.fake`, family `cloud`, every account item kind; methods
//!   `token` and `key_pair`). A credential names the fake account it reads in its `account` field
//!   (a fixture of [`fixtures`]); a token or key that starts with `revoked` is refused;
//! - [`ever_one_account_api::AccountSource`] for it into H59's `Sources`, and the account kinds;
//! - the importer `fake` ([`importer`]): items `fake/app.project`, the file `fake-platform.json`.
//!
//! Per workspace, a test scripts the provider ([`Script`]: 429s with `Retry-After`, a revocation,
//! another fixture, failing kinds, a slow call) and reads its **call log** ([`Fake::calls`]: each
//! call's operation, kind, page, whether values were asked for, and its method, always `GET`),
//! which is the read-only proof. Over HTTP: `POST /v1/account-fake/script` and
//! `GET /v1/account-fake/calls?workspace=…`, for a signed-in member of that workspace only.
//!
//! It serves loopback installations only (the public URL names this machine), unless a demo sets
//! `"allow_non_loopback": true`; what it keeps per workspace is bounded ([`MAX_CALLS`],
//! [`MAX_WORKSPACES`]).

#![cfg_attr(
    test,
    allow(
        clippy::unwrap_used,
        clippy::expect_used,
        clippy::panic,
        reason = "assertions in tests are the point"
    )
)]

pub mod fixtures;
pub mod importer;

use std::collections::{BTreeMap, HashMap};
use std::sync::{Arc, Mutex, OnceLock, PoisonError};
use std::time::Duration;

use async_trait::async_trait;
use axum::extract::{Query, State};
use axum::http::StatusCode;
use axum::routing::{get, post};
use axum::{Json, Router};
use ever_one_account_api::{
    AccountCx, AccountError, AccountProvider, AccountProviders, AccountScans, AccountSource,
    ConnectMethod, Described, Family, Field, ListPage, Method, RateBudget, SecretValue, Verified,
    kinds,
};
use ever_one_core::Authorizer as _;
use ever_one_core::WorkspaceId;
use ever_one_discovery_api::{ItemKinds, Sources};
use ever_one_http_api::HttpSurface;
use ever_one_http_api::{CurrentPrincipal, PublicUrl};
use ever_one_importer_api::Importers;
use ever_one_plugin_api::{
    Plugin, PluginContext, PluginError, PluginId, PluginManifest, PluginResult, Registrar,
    Registration,
};
use ever_one_tenancy::TenancyAuthorizer;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::fixtures::Fixture;

/// The manifest.
pub static MANIFEST: PluginManifest = PluginManifest {
    id: PluginId::new("account-fake"),
    name: "Fake account provider",
    version: "0.1.0",
    description: "Fake connected accounts and a fake importer from fixtures, for tests and demos (opt-in).",
    capabilities: &[],
    permissions: &[],
    outbound_hosts: &[],
    env: &["ONE_ACCOUNT_FAKE"],
    storage: &[],
};

/// The provider's id.
pub const PROVIDER: &str = "fake";

/// Objects per page of a listing.
pub const PAGE_SIZE: usize = 2;

/// The provider's budget: a scan keeps to half of it per hour.
pub const BUDGET: RateBudget = RateBudget {
    per_hour: 1000,
    burst: 20,
};

const ACCOUNT_FIELD: Field = Field {
    name: "account",
    label: "Fake account",
    secret: false,
    multiline: false,
    help: "The fixture to read: small, paged, sentinel, churn-a or churn-b.",
};

const TOKEN_FIELDS: &[Field] = &[
    ACCOUNT_FIELD,
    Field {
        name: "token",
        label: "Token",
        secret: true,
        multiline: false,
        help: "Any token; one that starts with `revoked` is refused.",
    },
];

const KEY_PAIR_FIELDS: &[Field] = &[
    ACCOUNT_FIELD,
    Field {
        name: "key_id",
        label: "Key id",
        secret: false,
        multiline: false,
        help: "Any id.",
    },
    Field {
        name: "private_key",
        label: "Private key",
        secret: true,
        multiline: true,
        help: "Any text; one that starts with `revoked` is refused.",
    },
];

/// One call the provider answered (or refused).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Call {
    /// `verify`, `list` or `describe`.
    pub op: String,
    /// The kind listed or described.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub kind: Option<String>,
    /// The page asked for.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub page: Option<String>,
    /// The object described.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub native_id: Option<String>,
    /// Whether variable values were asked for.
    #[serde(default)]
    pub values: bool,
    /// The HTTP method a real provider would have used: always `GET`, the fake only reads.
    pub method: String,
}

/// What a test scripts for a workspace (each field changes only what it names).
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Script {
    /// The next this many calls answer 429 ...
    #[serde(default)]
    pub rate_limited_calls: u32,
    /// ... with this `Retry-After`, in seconds.
    #[serde(default)]
    pub retry_after_seconds: u64,
    /// Refuse every call as revoked (`false` lifts it).
    #[serde(default)]
    pub revoked: Option<bool>,
    /// Read this fixture instead of the credential's (`""` goes back to the credential's).
    #[serde(default)]
    pub fixture: Option<String>,
    /// Listing these kinds fails: kind → `transient`, `forbidden`, `unsupported` or `invalid`
    /// (`""` lifts it).
    #[serde(default)]
    pub fail: BTreeMap<String, String>,
    /// Every call takes this long (0 lifts it).
    #[serde(default)]
    pub delay_ms: Option<u64>,
}

#[derive(Debug, Default)]
struct Workspace {
    calls: Vec<Call>,
    limited: u32,
    retry_after: u64,
    revoked: bool,
    fixture: Option<String>,
    fail: BTreeMap<String, String>,
    delay_ms: u64,
}

/// The calls kept per workspace (the oldest go first).
pub const MAX_CALLS: usize = 1_000;

/// The workspaces the fake keeps state for at once.
pub const MAX_WORKSPACES: usize = 10_000;

/// The process's fake accounts, by workspace. Cloning shares them.
#[derive(Debug, Clone, Default)]
pub struct Fake {
    state: Arc<Mutex<HashMap<WorkspaceId, Workspace>>>,
}

/// The process's one [`Fake`].
#[must_use]
pub fn shared() -> Fake {
    static FAKE: OnceLock<Fake> = OnceLock::new();
    FAKE.get_or_init(Fake::default).clone()
}

impl Fake {
    fn with<T>(&self, workspace: WorkspaceId, f: impl FnOnce(&mut Workspace) -> T) -> T {
        let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        if !state.contains_key(&workspace) && state.len() >= MAX_WORKSPACES {
            // Bounded: a workspace's state goes when room is needed (tests reset their own).
            if let Some(oldest) = state.keys().next().copied() {
                state.remove(&oldest);
            }
        }
        let ws = state.entry(workspace).or_default();
        let out = f(ws);
        if ws.calls.len() > MAX_CALLS {
            let extra = ws.calls.len() - MAX_CALLS;
            ws.calls.drain(..extra);
        }
        out
    }

    /// Applies `script` to `workspace`.
    pub fn script(&self, workspace: WorkspaceId, script: Script) {
        self.with(workspace, |ws| {
            if script.rate_limited_calls > 0 {
                ws.limited = script.rate_limited_calls;
                ws.retry_after = script.retry_after_seconds;
            }
            if let Some(revoked) = script.revoked {
                ws.revoked = revoked;
            }
            if let Some(fixture) = script.fixture {
                ws.fixture = (!fixture.is_empty()).then_some(fixture);
            }
            for (kind, error) in script.fail {
                if error.is_empty() {
                    ws.fail.remove(&kind);
                } else {
                    ws.fail.insert(kind, error);
                }
            }
            if let Some(delay) = script.delay_ms {
                ws.delay_ms = delay;
            }
        });
    }

    /// Every call made for `workspace`, in order.
    #[must_use]
    pub fn calls(&self, workspace: WorkspaceId) -> Vec<Call> {
        self.with(workspace, |ws| ws.calls.clone())
    }

    /// Forgets everything about `workspace`.
    pub fn reset(&self, workspace: WorkspaceId) {
        self.state
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .remove(&workspace);
    }
}

/// The `fake` provider.
#[derive(Debug, Clone, Default)]
pub struct FakeProvider {
    fake: Fake,
}

impl FakeProvider {
    /// The provider over `fake`.
    #[must_use]
    pub const fn new(fake: Fake) -> Self {
        Self { fake }
    }

    /// Records the call, then answers the scripted refusals of the workspace; `Ok` with the
    /// fixture to read when none applies.
    async fn begin(&self, cx: &AccountCx<'_>, call: Call) -> Result<Fixture, AccountError> {
        let listing = (call.op == "list").then(|| call.kind.clone()).flatten();
        let (delay, scripted) = self.fake.with(cx.workspace, |ws| {
            ws.calls.push(call);
            let scripted = if ws.revoked {
                Some(AccountError::Unauthorized(
                    "the fake token was revoked".into(),
                ))
            } else if ws.limited > 0 {
                ws.limited -= 1;
                Some(AccountError::RateLimited {
                    retry_after: Some(Duration::from_secs(ws.retry_after)),
                })
            } else {
                listing.and_then(|kind| {
                    ws.fail.get(&kind).map(|error| match error.as_str() {
                        "forbidden" => AccountError::Forbidden { kind: kind.clone() },
                        "unsupported" => AccountError::Unsupported(kind.clone()),
                        "invalid" => AccountError::Invalid(format!("scripted for {kind}")),
                        _ => AccountError::Transient(format!("scripted failure of {kind}")),
                    })
                })
            };
            (ws.delay_ms, scripted.map(|e| (e, ws.fixture.clone())))
        });
        if delay > 0 {
            tokio::time::sleep(Duration::from_millis(delay)).await;
        }
        let secret = cx
            .credential
            .get("token")
            .or_else(|| cx.credential.get("private_key"))
            .map(SecretValue::expose)
            .ok_or_else(|| AccountError::Invalid("the credential has no token or key".into()))?;
        if secret.starts_with("revoked") {
            return Err(AccountError::Unauthorized(
                "the fake token was revoked".into(),
            ));
        }
        let override_fixture = match scripted {
            Some((error, _)) => return Err(error),
            None => self.fake.with(cx.workspace, |ws| ws.fixture.clone()),
        };
        let name = match override_fixture {
            Some(name) => name,
            None => cx
                .credential
                .get("account")
                .map(|a| a.expose().to_owned())
                .ok_or_else(|| AccountError::Invalid("the credential names no account".into()))?,
        };
        fixtures::named(&name)
            .ok_or_else(|| AccountError::Invalid(format!("no fake account `{name}`")))
    }
}

fn call(op: &str) -> Call {
    Call {
        op: op.to_owned(),
        kind: None,
        page: None,
        native_id: None,
        values: false,
        method: "GET".to_owned(),
    }
}

#[async_trait]
impl AccountProvider for FakeProvider {
    fn id(&self) -> &'static str {
        PROVIDER
    }

    fn source_kind(&self) -> &'static str {
        "account.fake"
    }

    fn title(&self) -> &'static str {
        "Fake account"
    }

    fn family(&self) -> Family {
        Family::Cloud
    }

    fn connect_methods(&self) -> Vec<ConnectMethod> {
        vec![
            ConnectMethod {
                method: Method::Token,
                fields: TOKEN_FIELDS,
                scopes: "Read is enough: the fake account is only ever read.",
            },
            ConnectMethod {
                method: Method::KeyPair,
                fields: KEY_PAIR_FIELDS,
                scopes: "Read is enough: the fake account is only ever read.",
            },
        ]
    }

    fn capabilities(&self) -> Vec<&'static str> {
        kinds::ALL.to_vec()
    }

    fn rate_budget(&self) -> RateBudget {
        BUDGET
    }

    /// A fixture's projects keep their variables' values (`describe` with values gives them).
    fn gives_values(&self) -> bool {
        true
    }

    async fn verify(&self, cx: &AccountCx<'_>) -> Result<Verified, AccountError> {
        let fixture = self.begin(cx, call("verify")).await?;
        Ok(Verified {
            external_id: fixture.account.id,
            external_name: fixture.account.name,
            scopes: vec!["read".into()],
            notes: Vec::new(),
        })
    }

    async fn list(
        &self,
        cx: &AccountCx<'_>,
        kind: &str,
        page: Option<&str>,
    ) -> Result<ListPage, AccountError> {
        let fixture = self
            .begin(
                cx,
                Call {
                    kind: Some(kind.to_owned()),
                    page: page.map(str::to_owned),
                    ..call("list")
                },
            )
            .await?;
        if !kinds::ALL.contains(&kind) {
            return Err(AccountError::Unsupported(kind.to_owned()));
        }
        let from = match page {
            None => 0,
            Some(token) => token
                .parse::<usize>()
                .map_err(|_| AccountError::Invalid(format!("page `{token}`")))?,
        };
        let all: Vec<_> = fixture.of_kind(kind).cloned().collect();
        let objects: Vec<_> = all.iter().skip(from).take(PAGE_SIZE).cloned().collect();
        let next = (from + PAGE_SIZE < all.len()).then(|| (from + PAGE_SIZE).to_string());
        Ok(ListPage {
            objects,
            next,
            calls: 1,
        })
    }

    async fn describe(
        &self,
        cx: &AccountCx<'_>,
        kind: &str,
        native_id: &str,
        values: bool,
    ) -> Result<Described, AccountError> {
        let fixture = self
            .begin(
                cx,
                Call {
                    kind: Some(kind.to_owned()),
                    native_id: Some(native_id.to_owned()),
                    values,
                    ..call("describe")
                },
            )
            .await?;
        let object = fixture
            .object(kind, native_id)
            .cloned()
            .ok_or(AccountError::NotFound)?;
        let key = format!("{kind}:{native_id}");
        let details = fixture
            .details
            .get(&key)
            .cloned()
            .unwrap_or_else(|| serde_json::to_value(&object.facts).unwrap_or_default());
        let values = if values {
            let found = fixture.values.get(&key).ok_or_else(|| {
                AccountError::Unsupported("this object has no variable values".into())
            })?;
            Some(
                found
                    .iter()
                    .map(|(name, value)| (name.clone(), SecretValue::new(value.clone())))
                    .collect(),
            )
        } else {
            None
        };
        Ok(Described {
            object,
            details,
            values,
        })
    }
}

/// The plugin's settings (key `account-fake`).
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct Settings {
    #[serde(default)]
    enabled: bool,
    /// Serve an installation whose public URL is not this machine (a demo). Off by default.
    #[serde(default)]
    allow_non_loopback: bool,
}

/// Whether the public URL names this machine, by the installation's own rule
/// (`PublicUrl::is_loopback`): `localhost` and `.localhost` names, `127/8` and `[::1]`. A user name
/// in front of the host does not count.
fn is_loopback(public_url: &str) -> bool {
    ever_one_http_api::PublicUrl(public_url.to_owned()).is_loopback()
}

/// Why it does not start on an installation that is not this machine. It names the public URL
/// without a user name or password written in it.
fn refusal(public_url: &str) -> String {
    format!(
        "its accounts are fixtures and its routes script them, so it serves loopback \
         installations only (the public URL is {}); a demo installation sets \
         \"allow_non_loopback\": true",
        PublicUrl(public_url.to_owned()).shown()
    )
}

fn settings(config: &Value) -> PluginResult<Settings> {
    if config.is_null() {
        return Ok(Settings::default());
    }
    serde_json::from_value(config.clone()).map_err(|e| PluginError::config(MANIFEST.id, e))
}

/// The plugin.
#[derive(Default)]
pub struct FakeAccountPlugin {
    fake: OnceLock<Option<Routes>>,
}

/// What the routes share.
#[derive(Clone)]
struct Routes {
    fake: Fake,
    tenancy: TenancyAuthorizer,
}

impl FakeAccountPlugin {
    /// A fresh plugin.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }
}

#[async_trait]
impl Plugin for FakeAccountPlugin {
    fn manifest(&self) -> &'static PluginManifest {
        &MANIFEST
    }

    fn configure(&self, config: &Value) -> PluginResult<()> {
        settings(config).map(|_| ())
    }

    async fn init(&self, cx: &PluginContext) -> PluginResult<()> {
        let enabled = settings(cx.config())?.enabled
            || ever_one_plugin_api::env::var(&crate::MANIFEST, "ONE_ACCOUNT_FAKE")
                .is_ok_and(|v| v == "1");
        if !enabled {
            let _ = self.fake.set(None);
            return Ok(());
        }
        let r = cx.resources();
        let settings = settings(cx.config())?;
        let public_url = r.get::<PublicUrl>().map(|u| u.0).unwrap_or_default();
        if !settings.allow_non_loopback && !is_loopback(&public_url) {
            return Err(PluginError::config(MANIFEST.id, refusal(&public_url)));
        }
        let tenancy = r.require::<TenancyAuthorizer>(MANIFEST.id)?;
        let fake = shared();
        let provider = Arc::new(FakeProvider::new(fake.clone()));
        r.require::<AccountProviders>(MANIFEST.id)?
            .register(provider.clone())
            .map_err(|e| PluginError::init(MANIFEST.id, e))?;
        let scans = r.require::<AccountScans>(MANIFEST.id)?;
        r.require::<Sources>(MANIFEST.id)?
            .register(Arc::new(AccountSource::new(provider.as_ref(), scans)));
        kinds::register(&r.require::<ItemKinds>(MANIFEST.id)?);
        r.require::<Importers>(MANIFEST.id)?
            .register(Arc::new(importer::FakeImporter))
            .map_err(|e| PluginError::init(MANIFEST.id, e))?;
        let _ = self.fake.set(Some(Routes { fake, tenancy }));
        Ok(())
    }

    fn register(&self, _registrar: &mut Registrar<'_>) -> PluginResult<Vec<Registration>> {
        Ok(Vec::new())
    }
}

type Refusal = (StatusCode, Json<Value>);

/// The workspace `raw` names, when the signed-in caller is a member of it (else 404, as for a
/// workspace that does not exist).
async fn member_workspace(
    routes: &Routes,
    principal: &ever_one_core::Principal,
    raw: Option<&str>,
) -> Result<WorkspaceId, Refusal> {
    let workspace = raw
        .and_then(|w| w.parse::<WorkspaceId>().ok())
        .ok_or_else(|| {
            (
                StatusCode::BAD_REQUEST,
                Json(json!({ "error": "`workspace` is a workspace id" })),
            )
        })?;
    // Any member reads the team (`teams:read` is every role's, guests' too).
    routes
        .tenancy
        .authorize(principal, workspace, "teams:read")
        .await
        .map_err(|_| {
            (
                StatusCode::NOT_FOUND,
                Json(json!({ "error": "no such workspace" })),
            )
        })?;
    Ok(workspace)
}

/// `POST /script` `{ "workspace": "<id>", …Script }`, by a member of that workspace.
async fn script(
    State(routes): State<Routes>,
    CurrentPrincipal(principal): CurrentPrincipal,
    Json(body): Json<Value>,
) -> Result<Json<Value>, Refusal> {
    let refuse = |why: String| (StatusCode::BAD_REQUEST, Json(json!({ "error": why })));
    let Value::Object(mut body) = body else {
        return Err(refuse("the body is an object".into()));
    };
    let raw = body.remove("workspace");
    let workspace =
        member_workspace(&routes, &principal, raw.as_ref().and_then(Value::as_str)).await?;
    let script: Script =
        serde_json::from_value(Value::Object(body)).map_err(|e| refuse(e.to_string()))?;
    routes.fake.script(workspace, script);
    Ok(Json(json!({ "ok": true })))
}

/// `GET /calls?workspace=<id>`, by a member of that workspace.
async fn calls(
    State(routes): State<Routes>,
    CurrentPrincipal(principal): CurrentPrincipal,
    Query(query): Query<BTreeMap<String, String>>,
) -> Result<Json<Value>, Refusal> {
    let workspace = member_workspace(
        &routes,
        &principal,
        query.get("workspace").map(String::as_str),
    )
    .await?;
    Ok(Json(json!({ "calls": routes.fake.calls(workspace) })))
}

impl HttpSurface for FakeAccountPlugin {
    fn plugin(&self) -> PluginId {
        MANIFEST.id
    }

    fn router(&self) -> Router {
        let Some(Some(routes)) = self.fake.get().cloned() else {
            return Router::new();
        };
        Router::new()
            .route("/script", post(script))
            .route("/calls", get(calls))
            .with_state(routes)
    }
}

#[cfg(test)]
mod tests {
    use std::collections::{BTreeMap, BTreeSet};
    use std::sync::Arc;
    use std::time::{Duration, Instant};

    use async_trait::async_trait;
    use ever_one_account_api::testing::{Recorded, Subject, run};
    use ever_one_account_api::{AccountCx, AccountError, AccountProvider, Credential, kinds};
    use ever_one_core::WorkspaceId;
    use serde_json::json;

    use super::{Fake, FakeProvider, Script, fixtures};

    struct OnFake {
        fake: Fake,
        workspace: WorkspaceId,
        fixture: &'static str,
    }

    #[async_trait]
    impl Subject for OnFake {
        fn provider(&self) -> Arc<dyn AccountProvider> {
            Arc::new(FakeProvider::new(self.fake.clone()))
        }
        fn workspace(&self) -> WorkspaceId {
            self.workspace
        }
        fn credential(&self) -> Credential {
            Credential::new()
                .with("account", self.fixture)
                .with("token", "fake-token")
        }
        fn revoked(&self) -> Credential {
            Credential::new()
                .with("account", self.fixture)
                .with("token", "revoked-token")
        }
        fn expected(&self) -> BTreeMap<String, BTreeSet<String>> {
            let mut out: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
            for object in fixtures::named(self.fixture).unwrap().objects {
                out.entry(object.kind).or_default().insert(object.native_id);
            }
            out
        }
        async fn rate_limit_next(&self, retry_after: Duration) {
            self.fake.script(
                self.workspace,
                Script {
                    rate_limited_calls: 1,
                    retry_after_seconds: retry_after.as_secs(),
                    ..Script::default()
                },
            );
        }
        fn requests(&self) -> Vec<Recorded> {
            self.fake
                .calls(self.workspace)
                .into_iter()
                .map(|call| Recorded {
                    method: call.method,
                    path: format!("/{}/{}", call.op, call.kind.unwrap_or_default()),
                    query: call.page.map(|p| format!("page={p}")).unwrap_or_default(),
                    body: String::new(),
                })
                .collect()
        }
    }

    #[tokio::test]
    async fn the_conformance_suite_passes_on_the_fake() {
        for fixture in ["paged", "small"] {
            let subject = OnFake {
                fake: Fake::default(),
                workspace: WorkspaceId::new(),
                fixture,
            };
            let report = run(&subject)
                .await
                .unwrap_or_else(|f| panic!("{fixture}: {f:#?}"));
            assert_eq!(report.kinds, kinds::ALL.len(), "{fixture}");
            if fixture == "paged" {
                // Seven servers in pages of two: four pages of servers, one empty page per other kind.
                assert_eq!(report.objects, 7);
                assert_eq!(report.pages, 4 + kinds::ALL.len() - 1);
            }
            // Control: the call log is what the read-only proof read, and it holds every call.
            let calls = subject.fake.calls(subject.workspace);
            assert!(calls.iter().all(|c| c.method == "GET"));
            assert!(calls.iter().any(|c| c.op == "verify"));
        }
    }

    #[tokio::test]
    async fn scripts_change_one_workspace_only() {
        let fake = Fake::default();
        let provider = FakeProvider::new(fake.clone());
        let (ws, other) = (WorkspaceId::new(), WorkspaceId::new());
        let credential = Credential::new()
            .with("account", "churn-a")
            .with("token", "t");
        let cx = |workspace| AccountCx {
            workspace,
            connection: "acc_1",
            credential: &credential,
            deadline: Instant::now() + Duration::from_mins(1),
        };
        fake.script(
            ws,
            serde_json::from_value(json!({
                "fixture": "churn-b",
                "fail": { "cloud.volume": "forbidden" }
            }))
            .unwrap(),
        );
        let servers = provider.list(&cx(ws), kinds::SERVER, None).await.unwrap();
        let ids: Vec<&str> = servers
            .objects
            .iter()
            .map(|o| o.native_id.as_str())
            .collect();
        assert_eq!(ids, ["c-2", "c-3"], "churn-b");
        assert_eq!(
            provider
                .list(&cx(ws), kinds::VOLUME, None)
                .await
                .unwrap_err(),
            AccountError::Forbidden {
                kind: kinds::VOLUME.into()
            }
        );
        // Control: the other workspace reads its credential's account, unscripted.
        let servers = provider
            .list(&cx(other), kinds::SERVER, None)
            .await
            .unwrap();
        assert_eq!(servers.objects[0].native_id, "c-1");
        assert_eq!(
            provider
                .list(&cx(other), kinds::VOLUME, None)
                .await
                .unwrap()
                .objects
                .len(),
            1
        );
        fake.script(
            ws,
            serde_json::from_value(json!({ "revoked": true })).unwrap(),
        );
        assert!(matches!(
            provider.verify(&cx(ws)).await,
            Err(AccountError::Unauthorized(_))
        ));
        assert!(provider.verify(&cx(other)).await.is_ok());
        assert_eq!(fake.calls(ws).len(), 3);
        fake.reset(ws);
        assert!(fake.calls(ws).is_empty());
    }

    #[tokio::test]
    async fn values_come_only_when_asked_for() {
        let fake = Fake::default();
        let provider = FakeProvider::new(fake.clone());
        let ws = WorkspaceId::new();
        let credential = Credential::new()
            .with("account", "sentinel")
            .with("token", "t");
        let cx = AccountCx {
            workspace: ws,
            connection: "acc_1",
            credential: &credential,
            deadline: Instant::now() + Duration::from_mins(1),
        };
        let plain = provider
            .describe(&cx, kinds::PROJECT, "prj-s", false)
            .await
            .unwrap();
        assert!(plain.values.is_none());
        let with = provider
            .describe(&cx, kinds::PROJECT, "prj-s", true)
            .await
            .unwrap();
        assert_eq!(
            with.values.unwrap()["API_SECRET"].expose(),
            fixtures::SENTINEL_VALUE
        );
        assert!(matches!(
            provider.describe(&cx, kinds::DATABASE, "db-s", true).await,
            Err(AccountError::Unsupported(_))
        ));
        assert_eq!(
            provider
                .describe(&cx, kinds::DATABASE, "nope", false)
                .await
                .unwrap_err(),
            AccountError::NotFound
        );
        let values: Vec<bool> = fake.calls(ws).iter().map(|c| c.values).collect();
        assert_eq!(values, [false, true, true, false]);
    }

    #[test]
    fn settings_refuse_unknown_fields() {
        assert!(super::settings(&serde_json::Value::Null).is_ok());
        assert!(
            super::settings(&json!({ "enabled": true }))
                .unwrap()
                .enabled
        );
        assert!(super::settings(&json!({ "enabled": true, "surprise": 1 })).is_err());
        assert!(
            super::settings(&json!({ "enabled": true, "allow_non_loopback": true }))
                .unwrap()
                .allow_non_loopback
        );
    }

    #[test]
    fn only_a_loopback_public_url_is_this_machine() {
        for url in [
            "http://localhost:8970",
            "http://127.0.0.1:3000",
            "http://[::1]:80",
            "http://127.0.0.2:3000",
            "http://one.localhost:8970",
        ] {
            assert!(super::is_loopback(url), "{url}");
        }
        for url in [
            "https://one-app.ever.co",
            "http://127.0.0.1@one-app.ever.co",
            "http://localhost.one.ever.co",
            "http://admin@localhost:8970",
            "http://localhost:80@evil.example.com",
            "not a url",
        ] {
            assert!(!super::is_loopback(url), "{url}");
        }
    }

    #[tokio::test]
    async fn what_is_kept_per_workspace_is_bounded() {
        let fake = Fake::default();
        let provider = FakeProvider::new(fake.clone());
        let ws = WorkspaceId::new();
        let credential = Credential::new()
            .with("account", "small")
            .with("token", "t");
        let cx = AccountCx {
            workspace: ws,
            connection: "acc_1",
            credential: &credential,
            deadline: Instant::now() + Duration::from_mins(1),
        };
        for _ in 0..(super::MAX_CALLS + 5) {
            let _ = provider.verify(&cx).await;
        }
        assert_eq!(
            fake.calls(ws).len(),
            super::MAX_CALLS,
            "the oldest calls went"
        );
    }

    /// The refusal names the public URL without the user name or password
    /// written in it.
    #[test]
    fn its_refusal_never_shows_the_public_urls_user_name_or_password() {
        let text = super::refusal("http://admin:s3cret@localhost:8970");
        for secret in ["admin", "s3cret"] {
            assert!(!text.contains(secret), "{secret}: {text}");
        }
        assert!(text.contains("http://localhost:8970"), "{text}");
    }
}
