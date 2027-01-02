//! The plugin's actions (spec 081 decision 10, plan §8): the assistant's tools, `/v1/actions`,
//! MCP, and the routes under `/v1/accounts`. One implementation each; the permission is checked
//! and the input validated against the schema before a body runs.
//!
//! A credential's fields are marked `writeOnly` in the schema of `accounts.connect`: no surface
//! echoes or logs them, and no answer carries them. So are an import's variable values and a
//! project file's content (`accounts.imports.apply`, `accounts.imports.plan`).

use std::sync::Arc;

use async_trait::async_trait;
use ever_one_core::OneError;
use ever_one_plugin_api::actions::required_str;
use ever_one_plugin_api::{Action, ActionContext};
use serde_json::{Value, json};

use crate::connect::{self, ConnectInput, Outcome};
use crate::store::{self, Filter};
use crate::{Deps, adopt, errors, imports};

macro_rules! action {
    ($ty:ident, $name:literal, $desc:literal, $perm:literal, $destructive:literal, $schema:expr, |$deps:ident, $cx:ident, $input:ident| $body:expr) => {
        pub(crate) struct $ty(pub(crate) Option<Deps>);

        #[async_trait]
        impl Action for $ty {
            fn name(&self) -> &'static str {
                $name
            }
            fn description(&self) -> &'static str {
                $desc
            }
            fn input_schema(&self) -> Value {
                $schema
            }
            fn permission(&self) -> &'static str {
                $perm
            }
            fn destructive(&self) -> bool {
                $destructive
            }
            async fn run(&self, $cx: &ActionContext, $input: Value) -> Result<Value, OneError> {
                let $deps = self.0.as_ref().ok_or_else(|| {
                    OneError::NotConfigured("the accounts plugin is not started".into())
                })?;
                $body
            }
        }
    };
}

/// The largest page a list answers.
pub(crate) const MAX_LIMIT: i64 = 200;
/// The page a list answers without a `limit`.
pub(crate) const DEFAULT_LIMIT: i64 = 50;

fn connection_prop() -> Value {
    json!({ "type": "string", "maxLength": 64, "description": "The connection's id (acc_…)." })
}

fn opt_str(input: &Value, field: &str) -> Option<String> {
    input.get(field).and_then(Value::as_str).map(str::to_owned)
}

action!(
    Providers,
    "accounts.providers",
    "List the account providers this installation has (cloud providers, other platforms, DNS providers): how each connects, the fields and scopes it asks for, and what it can list.",
    "accounts:read",
    false,
    json!({ "type": "object", "properties": {}, "additionalProperties": false }),
    |deps, _cx, _input| Ok(connect::providers(deps))
);

action!(
    Preview,
    "accounts.preview",
    "Preview a provider's current server inventory once with a read-only token supplied through secure credential input. Never ask for a token in conversation. No connection or discovery items are saved.",
    "accounts:connect",
    true,
    crate::preview::schema(),
    |deps, cx, input| crate::preview::run(deps, cx, input).await
);

action!(
    Connect,
    "accounts.connect",
    "Connect an account you already have at a provider. The credential is verified and probed before anything is saved, then kept in the workspace's secrets backend by reference; One only reads with it. The first scan follows. Never put a credential anywhere but `fields`.",
    "accounts:connect",
    // A credential is handed over: the assistant asks the person first.
    true,
    json!({ "type": "object", "properties": {
        "provider": { "type": "string", "minLength": 1, "maxLength": 40, "description": "The provider's id (`accounts.providers`)." },
        "name": { "type": "string", "minLength": 1, "maxLength": 100, "description": "A name for the connection (default: the account's name at the provider)." },
        "method": { "type": "string", "enum": ["token", "key_pair", "service_account", "oauth"], "description": "The connect method (default: the provider's first)." },
        "fields": { "type": "object", "writeOnly": true,
                    "description": "The method's fields by name. Secret: never echoed, logged or stored outside the secrets backend.",
                    "additionalProperties": { "type": "string", "maxLength": 16384 } }
    }, "required": ["provider", "fields"], "additionalProperties": false }),
    |deps, cx, input| {
        let input: ConnectInput = serde_json::from_value(input)
            .map_err(|_| errors::invalid("the input is not a connect request"))?;
        connect::connect(deps, cx, input).await
    }
);

action!(
    List,
    "accounts.list",
    "List the workspace's connected accounts, newest first: provider, name, state, what the credential reads. Disconnected ones are listed only when asked for, unless their credential could not be erased three days in a row (`credential.erase_failing`).",
    "accounts:read",
    false,
    json!({ "type": "object", "properties": {
        "provider": { "type": "string", "maxLength": 40 },
        "state": { "type": "string", "enum": ["ok", "degraded", "revoked", "disconnected"] },
        "all": { "type": "boolean", "description": "Disconnected connections too." },
        "limit": { "type": "integer", "minimum": 1, "maximum": MAX_LIMIT },
        "cursor": { "type": "string", "maxLength": 64 }
    }, "additionalProperties": false }),
    |deps, cx, input| {
        let filter = Filter {
            provider: opt_str(&input, "provider"),
            state: opt_str(&input, "state"),
            all: input.get("all").and_then(Value::as_bool).unwrap_or(false),
            cursor: opt_str(&input, "cursor"),
            limit: input
                .get("limit")
                .and_then(Value::as_i64)
                .unwrap_or(DEFAULT_LIMIT)
                .clamp(1, MAX_LIMIT),
        };
        let (rows, next) = store::connections(&deps.pool, cx.workspace, &filter).await?;
        let rows: Vec<Value> = rows.iter().map(store::Connection::view).collect();
        Ok(json!({ "accounts": rows, "next": next }))
    }
);

action!(
    Get,
    "accounts.get",
    "Show one connected account: provider, state, what its credential reads and lacks, where the credential is kept (the backend and the field names, never a value), and the calls made this hour.",
    "accounts:read",
    false,
    json!({ "type": "object", "properties": { "connection": connection_prop() },
            "required": ["connection"], "additionalProperties": false }),
    |deps, cx, input| {
        let connection =
            connect::found(deps, cx.workspace, required_str(&input, "connection")?).await?;
        let mut view = connection.view();
        view["calls_this_hour"] = json!(store::spent(&deps.pool, &connection.id).await?);
        Ok(view)
    }
);

action!(
    Verify,
    "accounts.verify",
    "Check a connected account's credential again (read calls only): `ok`, `degraded` when it reads less than before, `revoked` when the provider refuses it.",
    "accounts:connect",
    false,
    json!({ "type": "object", "properties": { "connection": connection_prop() },
            "required": ["connection"], "additionalProperties": false }),
    |deps, cx, input| {
        let connection =
            connect::found(deps, cx.workspace, required_str(&input, "connection")?).await?;
        if connection.state == "disconnected" {
            return Err(errors::refuse(
                errors::Reason::Disconnected,
                "the connection was disconnected",
            ));
        }
        let (outcome, updated) =
            connect::reverify(deps, &cx.principal, &connection, connect::Calls::CountAfter).await?;
        if let Outcome::Unavailable(why) = outcome {
            return Err(errors::refuse(errors::Reason::ProviderUnavailable, &why));
        }
        Ok(updated.view())
    }
);

action!(
    Scan,
    "accounts.scan",
    "Scan a connected account now (read calls only): what it holds is compared with the last scan, as discovery does for servers. The same rate rules as `discovery.scan` apply.",
    "accounts:connect",
    false,
    json!({ "type": "object", "properties": { "connection": connection_prop() },
            "required": ["connection"], "additionalProperties": false }),
    |deps, cx, input| {
        let connection =
            connect::found(deps, cx.workspace, required_str(&input, "connection")?).await?;
        if connection.state == "disconnected" {
            return Err(errors::refuse(
                errors::Reason::Disconnected,
                "the connection was disconnected",
            ));
        }
        if connection.state == "revoked" {
            return Err(errors::refuse(
                errors::Reason::Revoked,
                "the provider refused this connection's credential: verify it again, or connect the account again",
            ));
        }
        ever_one_plugin_api::actions::invoke(
            &deps.actions,
            &deps.tenancy,
            cx,
            "discovery.scan",
            json!({
                "source_kind": ever_one_account_api::source_kind_of(&connection.provider),
                "source_id": connection.id,
            }),
        )
        .await
    }
);

action!(
    Disconnect,
    "accounts.disconnect",
    "Disconnect an account: its credential is removed from the secrets backend (every version) and scans stop. Nothing at the provider changes, and what was adopted or imported from it keeps working.",
    "accounts:connect",
    true,
    json!({ "type": "object", "properties": { "connection": connection_prop() },
            "required": ["connection"], "additionalProperties": false }),
    |deps, cx, input| connect::disconnect(deps, cx, required_str(&input, "connection")?).await
);

fn adopt_schema() -> Value {
    json!({ "type": "object", "properties": {
        "item": { "type": "string", "maxLength": 64,
                  "description": "The found server's item id (dsi_…), from discovery." },
        "connection": connection_prop(),
        "native_id": { "type": "string", "minLength": 1, "maxLength": 200,
                       "description": "The server's id at the provider (with `connection`, instead of `item`)." },
        "name": { "type": "string", "minLength": 1, "maxLength": 63,
                  "description": "The server's name in One: lowercase letters, digits and hyphens (default: the provider and the machine's id there, such as `digitalocean-4242`; not its name at the provider, which can change between two tries). Give the same on every try of one adoption." },
        "method": { "type": "string", "enum": ["connect", "ssh"],
                    "description": "`connect`: you run the install command the answer shows once. `ssh`: One installs the agent over SSH." },
        "ssh": { "type": "object", "properties": {
            "user": { "type": "string", "minLength": 1, "maxLength": 64 },
            "port": { "type": "integer", "minimum": 1, "maximum": 65535 },
            "host": { "type": "string", "minLength": 1, "maxLength": 253,
                      "description": "Where to connect (default: the server's public address at the provider)." },
            "private_key": { "type": "string", "minLength": 1, "maxLength": 16384, "writeOnly": true,
                             "description": "The private key One connects with. Secret: sealed by `compute`, never echoed, logged or shown again, and forgotten once the adoption joins or expires unless `keep_key`." },
            "host_key": { "type": "string", "minLength": 1, "maxLength": 128,
                          "description": "The host key fingerprint the machine must present (`SHA256:…`, as `ssh-keygen -l` prints it). Without one the first host key the machine presents is trusted and pinned, and the answer's `warning` says so." },
            "jump": { "type": ["object", "null"], "properties": {
                "user": { "type": "string", "minLength": 1, "maxLength": 64 },
                "port": { "type": "integer", "minimum": 1, "maximum": 65535 },
                "host": { "type": "string", "minLength": 1, "maxLength": 253 }
            }, "required": ["host"], "additionalProperties": false,
                      "description": "One jump host, reached first with the same key." },
            "keep_key": { "type": "boolean",
                          "description": "Keep the key in `compute` after the adoption joins or expires (for SSH repair later). By default it is forgotten then." }
        }, "required": ["user", "private_key"], "additionalProperties": false }
    }, "required": ["method"], "additionalProperties": false })
}

/// `accounts.adopt_server` (plan §5.4), written out because its answer shows a value once.
pub(crate) struct AdoptServer(pub(crate) Option<Deps>);

#[async_trait]
impl Action for AdoptServer {
    fn name(&self) -> &'static str {
        "accounts.adopt_server"
    }
    fn description(&self) -> &'static str {
        "Adopt a server found in a connected account as a server of the workspace, by its found item (`item`) or by `connection` and `native_id`. `method: connect` answers the server's token and install command, shown once and never again: run the command on the machine. `method: ssh` has One install the agent over SSH with the key given (sealed by `compute`, never shown again, forgotten once the adoption joins or expires unless `ssh.keep_key`); give `ssh.host_key` to have the machine's host key checked (without it the first one presented is trusted, and `warning` says so). The server is kept as your own (`byo`): removing it from One never touches the machine at its provider. Asking again with the same input after a try that stopped part way is safe: it gives back the same server (with a new token for `connect` only while its agent has never linked: otherwise no token, and `next` says why). A second adopt of a machine adopted already, through this connection or another connection of the same account, answers `already_adopted` with that adoption and, while it waits for its agent, how to finish it; a machine that is one of the workspace's servers the platform made is not adopted as another. Once its server is removed, the adoption is `released` and the machine may be adopted again. Each adopt keeps to the connection's wait and its hourly budget (`provider_unavailable`, `budget_spent`, saying when to try again)."
    }
    fn input_schema(&self) -> Value {
        adopt_schema()
    }
    fn permission(&self) -> &'static str {
        "accounts:connect"
    }
    fn destructive(&self) -> bool {
        // A server is added, and for `ssh` a private key is handed over: the assistant asks first.
        true
    }
    fn shown_once(&self) -> &'static [&'static str] {
        &["/token", "/install"]
    }
    async fn run(&self, cx: &ActionContext, input: Value) -> Result<Value, OneError> {
        let deps = self
            .0
            .as_ref()
            .ok_or_else(|| OneError::NotConfigured("the accounts plugin is not started".into()))?;
        let input: adopt::AdoptInput = serde_json::from_value(input)
            .map_err(|_| errors::invalid("the input is not an adoption request"))?;
        adopt::adopt(deps, cx, input).await
    }
}

action!(
    Adoptions,
    "accounts.adoptions.list",
    "List the workspace's adopted servers, newest first: the connection, the machine's id at the provider, the server in One, how it was adopted and where it stands (`waiting_link`, `bootstrapping`, `joined`, `expired`, or `released` once its server was removed).",
    "accounts:read",
    false,
    json!({ "type": "object", "properties": {
        "connection": connection_prop(),
        "state": { "type": "string", "enum": ["waiting_link", "bootstrapping", "joined", "expired", "released"] },
        "limit": { "type": "integer", "minimum": 1, "maximum": MAX_LIMIT },
        "cursor": { "type": "string", "maxLength": 64 }
    }, "additionalProperties": false }),
    |deps, cx, input| {
        let limit = input
            .get("limit")
            .and_then(Value::as_i64)
            .unwrap_or(DEFAULT_LIMIT)
            .clamp(1, MAX_LIMIT);
        let (rows, next) = adopt::links(
            &deps.pool,
            cx.workspace,
            input.get("connection").and_then(Value::as_str),
            input.get("state").and_then(Value::as_str),
            input.get("cursor").and_then(Value::as_str),
            limit,
        )
        .await?;
        let rows: Vec<Value> = rows.iter().map(adopt::Link::view).collect();
        Ok(json!({ "adoptions": rows, "next": next }))
    }
);

action!(
    Adoption,
    "accounts.adoptions.get",
    "Show one adopted server: the connection, the machine's id at the provider, the server in One, how it was adopted and where it stands.",
    "accounts:read",
    false,
    json!({ "type": "object", "properties": {
        "adoption": { "type": "string", "maxLength": 64, "description": "The adoption's id (asl_…)." }
    }, "required": ["adoption"], "additionalProperties": false }),
    |deps, cx, input| {
        let id = required_str(&input, "adoption")?;
        let not_found = || OneError::not_found(format!("adoption `{id}`"));
        if !crate::ids::valid(id, crate::ids::SERVER_LINK) {
            return Err(not_found());
        }
        let mut conn = deps.pool.acquire().await.map_err(store::pg)?;
        adopt::link(&mut conn, &cx.workspace.to_string(), id)
            .await?
            .map(|l| l.view())
            .ok_or_else(not_found)
    }
);

fn import_prop() -> Value {
    json!({ "type": "string", "maxLength": 64, "description": "The import's id (aim_…)." })
}

fn file_prop() -> Value {
    json!({ "type": "object", "properties": {
        "name": { "type": "string", "minLength": 1, "maxLength": 255,
                  "description": "The file's name (`fake-platform.json`, …): it picks the importer." },
        "content_base64": { "type": "string", "minLength": 1, "maxLength": imports::MAX_ENCODED + 2,
                            "writeOnly": true,
                            "description": "The file's content in base64, at most 1 MiB once decoded. Read in memory, hashed and dropped: never kept, echoed or logged." }
    }, "required": ["name", "content_base64"], "additionalProperties": false })
}

fn plan_schema() -> Value {
    json!({ "type": "object", "properties": {
        "item": { "type": "string", "maxLength": 64,
                  "description": "The found project's item id (dsi_…), from discovery: a project a connected account holds." },
        "file": file_prop(),
        "overrides": { "type": "object", "properties": {
            "project": { "type": "string", "minLength": 1, "maxLength": 100,
                         "description": "The project in One (an existing project's slug, or a new one's name; default: the source project's name)." },
            "environment": { "type": "string", "minLength": 1, "maxLength": 31,
                             "description": "The environment (default production)." },
            "resource": { "type": "string", "minLength": 1, "maxLength": 41,
                          "description": "The resource's name ([a-z][a-z0-9-]{0,40})." },
            "target": { "type": "string", "maxLength": 64,
                        "description": "Where it runs (tgt_…)." },
            "ref": { "type": "string", "minLength": 1, "maxLength": 255,
                     "description": "The branch, tag or commit to deploy (default: the source's branch)." }
        }, "additionalProperties": false }
    }, "additionalProperties": false })
}

fn apply_schema() -> Value {
    json!({ "type": "object", "properties": {
        "import": import_prop(),
        "plan_hash": { "type": "string", "minLength": 64, "maxLength": 64,
                       "description": "The plan_hash of the plan you confirmed (`accounts.imports.plan` answers it)." },
        "values": { "type": "object", "writeOnly": true, "maxProperties": 200,
                    "additionalProperties": { "type": "string", "maxLength": 65536 },
                    "description": "Values of the plan's variables, by name. Secret: held in memory for this call only, sealed by the deploy flow, never shown again." },
        "copy_values": { "type": "boolean",
                         "description": "Also copy the variables' values from the provider (one more read of the project), when it gives them (`values_copyable`). Given values win; a source's default fills what is left." },
        "file": file_prop(),
        "idempotency_key": { "type": "string", "minLength": 1, "maxLength": 255,
                             "description": "Makes the apply happen once (REST: the Idempotency-Key header): the same key and body answer the same import." }
    }, "required": ["import", "plan_hash"], "additionalProperties": false })
}

action!(
    ImportsPlan,
    "accounts.imports.plan",
    "Plan importing a project from a connected account (`item`, a found `app.project`) or from a platform's project file (`file`): the importer maps it to a Git deploy (repository, ref, root, project, build and start commands, variables by name), lists what to read first (variables that need a value, domains to move, what One detects again), what has no equivalent, and the deploy flow's own plan. Nothing is made and nothing at the source changes: the provider is read once. Apply it with `accounts.imports.apply` and its plan_hash.",
    "accounts:import",
    false,
    plan_schema(),
    |deps, cx, input| {
        let input: imports::PlanInput = serde_json::from_value(input)
            .map_err(|_| errors::invalid("the input is not an import plan request"))?;
        imports::plan(deps, cx, input).await
    }
);

action!(
    ImportsApply,
    "accounts.imports.apply",
    "Apply a planned import: the project is planned again (a file import is given its file again), refused with `plan_changed` and the new plan when it changed, or `plan_blocked` while a variable has no value. The values are the given ones, then the provider's (`copy_values`), then the source's defaults; they go to the Git deploy flow, which keeps them sealed, and never anywhere else. The deploy flow creates the project, as you, and the import follows it to `applied` or `failed`. Nothing at the source is paused, deleted or moved. With the same idempotency_key and input, it answers the same import.",
    "accounts:import",
    // It makes a project, an app and its variables: the assistant asks first.
    true,
    apply_schema(),
    |deps, cx, input| {
        let input: imports::ApplyInput = serde_json::from_value(input)
            .map_err(|_| errors::invalid("the input is not an import apply request"))?;
        imports::apply(deps, cx, input)
            .await
            .map_err(imports::Refusal::into_error)
    }
);

action!(
    ImportsList,
    "accounts.imports.list",
    "List the workspace's imports, newest first: the source (a connected account's project, or a file), the importer, the project in One, the state (`planned`, `applying`, `applied`, `failed`, `discarded`) and the deploy flow.",
    "accounts:read",
    false,
    json!({ "type": "object", "properties": {
        "connection": connection_prop(),
        "state": { "type": "string", "enum": ["planned", "applying", "applied", "failed", "discarded"] },
        "limit": { "type": "integer", "minimum": 1, "maximum": MAX_LIMIT },
        "cursor": { "type": "string", "maxLength": 64 }
    }, "additionalProperties": false }),
    |deps, cx, input| {
        let limit = input
            .get("limit")
            .and_then(Value::as_i64)
            .unwrap_or(DEFAULT_LIMIT)
            .clamp(1, MAX_LIMIT);
        let (rows, next) = imports::list(
            &deps.pool,
            cx.workspace,
            input.get("connection").and_then(Value::as_str),
            input.get("state").and_then(Value::as_str),
            input.get("cursor").and_then(Value::as_str),
            limit,
        )
        .await?;
        let rows: Vec<Value> = rows.iter().map(|i| i.view(false)).collect();
        Ok(json!({ "imports": rows, "next": next }))
    }
);

action!(
    ImportsGet,
    "accounts.imports.get",
    "Show one import: its source, its plan (variables by name, never a value), its state and its deploy flow.",
    "accounts:read",
    false,
    json!({ "type": "object", "properties": { "import": import_prop() },
            "required": ["import"], "additionalProperties": false }),
    |deps, cx, input| {
        let id = required_str(&input, "import")?;
        let not_found = || OneError::not_found(format!("import `{id}`"));
        if !crate::ids::valid(id, crate::ids::IMPORT) {
            return Err(not_found());
        }
        imports::get(&deps.pool, cx.workspace, id)
            .await?
            .map(|i| i.view(true))
            .ok_or_else(not_found)
    }
);

/// Every action of the plugin.
pub(crate) fn all(deps: &Deps) -> Vec<Arc<dyn Action>> {
    with(Some(deps))
}

/// The actions' descriptions without a running plugin (the `OpenAPI` document of an unstarted
/// build): running one answers "not started".
pub(crate) fn described() -> Vec<Arc<dyn Action>> {
    with(None)
}

fn with(deps: Option<&Deps>) -> Vec<Arc<dyn Action>> {
    let d = || deps.cloned();
    vec![
        Arc::new(Providers(d())),
        Arc::new(Preview(d())),
        Arc::new(Connect(d())),
        Arc::new(List(d())),
        Arc::new(Get(d())),
        Arc::new(Verify(d())),
        Arc::new(Scan(d())),
        Arc::new(Disconnect(d())),
        Arc::new(AdoptServer(d())),
        Arc::new(Adoptions(d())),
        Arc::new(Adoption(d())),
        Arc::new(ImportsPlan(d())),
        Arc::new(ImportsApply(d())),
        Arc::new(ImportsList(d())),
        Arc::new(ImportsGet(d())),
    ]
}
