//! Imports (spec 081 plan §5.5): a project of a connected account (an `app.project`
//! item) or a platform's project file becomes a Git deploy with its answers filled in.
//!
//! - `accounts.imports.plan` resolves the source (the item described afresh with `values: false`,
//!   within the connection's budget; a file decoded in memory, at most 1 MiB, hashed and dropped),
//!   finds its importer (`422 no_importer` without one), applies the person's overrides, previews
//!   the deploy through `deploy-flow.plan` as the person when that action is registered (without
//!   it, the finding `deploy_flow.unavailable`), and stores the row `planned` with the plan:
//!   variable names, never a value (a source's default shows as `has_default`).
//! - `accounts.imports.apply` plans again from the source (a file import is given its file again:
//!   it was never kept); a hash other than the one confirmed is `409 plan_changed` with the new
//!   plan, which the row keeps; a variable left without a value, or a blocker, is
//!   `422 plan_blocked`. Values are the given ones, then (with `copy_values`) the provider's, from
//!   the same `describe` call, then the source's defaults: they live in this call's memory only and
//!   go to `deploy-flow.create`, invoked as the person with the import's id as its idempotency key.
//!   The row is taken (`applying`, with the account that took it) before that call, so two applies
//!   never make two flows; a refused create gives it back (`planned`). Taking the row, the create
//!   and recording its flow run in a task of their own, so a caller that goes away cannot cut
//!   them apart. With an idempotency key, the same key and body answer the same import.
//! - A try that stopped between taking the row and recording its flow is
//!   finished by the account that took the row, sending the same body again, with or without its
//!   key: the create is given the flow input and deploy plan hash the row kept, never a plan made
//!   again (the flow may have made the project, which changes the plan), so the deploy flow
//!   replays the flow its key made, or makes it. Only the deploy flow's `plan_changed` gives such
//!   an import back: then its key made nothing. Anyone else is `409 import_state`.
//! - The assistant never applies: the deploy flow refuses it a create, and the apply refuses it
//!   first, before anything is taken.
//! - The consumer [`FlowEnded`] (`accounts.imports`) turns an applying import `applied` or
//!   `failed` when its flow announces its end, once however often the event comes.
//!
//! The source account sees `describe` calls only: nothing there is paused, deleted or moved.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use base64::Engine as _;
use ever_one_account_api::AccountError;
use ever_one_core::{Authorizer, OneError, PendingEvent, Principal, WorkspaceId};
use ever_one_db::OutboxWriter;
use ever_one_importer_api::{
    ImportFinding, ImportPlan, ImportSource, ImportVariable, Importer, Level, MAX_FILE_BYTES,
};
use ever_one_plugin_api::{ActionContext, ActionRegistry};
use ever_one_secrets_api::SecretValue;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use sqlx::Row;
use time::OffsetDateTime;

use crate::errors::{self, Reason};
use crate::store::{self, Connection, pg, ts};
use crate::{Deps, adopt, connect, ids};

/// The action that previews a deploy.
pub(crate) const PLAN: &str = "deploy-flow.plan";
/// The action that creates it.
pub(crate) const CREATE: &str = "deploy-flow.create";
/// The action that lists the flow a key of the caller's made.
pub(crate) const LIST: &str = "deploy-flow.list";
/// The flow events the consumer reads.
pub(crate) const FLOW_SUCCEEDED: &str = "deploy-flow.succeeded";
/// See [`FLOW_SUCCEEDED`].
pub(crate) const FLOW_FAILED: &str = "deploy-flow.failed";

/// How long a provider may take to describe a project.
const DESCRIBE_WITHIN: Duration = Duration::from_secs(20);

/// Why the assistant does not apply an import: the deploy flow refuses it a
/// create (an assistant has no session whose end would stop the flow), so it is refused before
/// the import is taken and announced.
const ASSISTANT_REFUSED: &str = "an assistant does not apply an import: it has no session whose \
     end would stop the deploy flow the apply starts. Show the person the plan; apply it yourself \
     (accounts.imports.apply with its plan_hash, from your session or key)";

/// The longest base64 text of a project file: [`MAX_FILE_BYTES`] encoded.
pub(crate) const MAX_ENCODED: usize = MAX_FILE_BYTES.div_ceil(3) * 4;

/// What an import never does (each answer's `not_done`).
pub(crate) const NOT_DONE: &[&str] = &[
    "Nothing at the source is deleted, paused or changed: the project keeps running there until you stop it.",
    "No domain is moved: each `domain.move` finding says what to change at your DNS provider, when you are ready.",
    "No data is copied: databases, files and caches stay where they are.",
];

const COLUMNS: &str = "id, workspace_id, connection_id, source_kind, item_key, file_name, \
                       file_digest, importer, plan, plan_hash, state, flow_id, copy_values, \
                       idempotency_key, request_hash, claimed_by, created_by, created_at, \
                       updated_at, finished_at";

/// An import as stored: names, never values.
#[derive(Debug, Clone)]
pub(crate) struct Import {
    pub(crate) id: String,
    pub(crate) connection_id: Option<String>,
    pub(crate) source_kind: String,
    pub(crate) item_key: Option<String>,
    pub(crate) file_name: Option<String>,
    pub(crate) file_digest: Option<String>,
    pub(crate) importer: String,
    pub(crate) plan: Value,
    pub(crate) plan_hash: String,
    pub(crate) state: String,
    pub(crate) flow_id: Option<String>,
    pub(crate) copy_values: bool,
    pub(crate) request_hash: Option<String>,
    /// The account whose apply claimed the import (`applying`): only it finishes a try that
    /// stopped part way.
    pub(crate) claimed_by: Option<String>,
    pub(crate) created_by: Option<String>,
    pub(crate) created_at: OffsetDateTime,
    pub(crate) updated_at: OffsetDateTime,
    pub(crate) finished_at: Option<OffsetDateTime>,
}

impl Import {
    fn from_row(r: &sqlx::postgres::PgRow) -> Result<Self, sqlx::Error> {
        Ok(Self {
            id: r.try_get("id")?,
            connection_id: r.try_get("connection_id")?,
            source_kind: r.try_get("source_kind")?,
            item_key: r.try_get("item_key")?,
            file_name: r.try_get("file_name")?,
            file_digest: r.try_get("file_digest")?,
            importer: r.try_get("importer")?,
            plan: r.try_get("plan")?,
            plan_hash: r.try_get("plan_hash")?,
            state: r.try_get("state")?,
            flow_id: r.try_get("flow_id")?,
            copy_values: r.try_get("copy_values")?,
            request_hash: r.try_get("request_hash")?,
            claimed_by: r.try_get("claimed_by")?,
            created_by: r.try_get("created_by")?,
            created_at: r.try_get("created_at")?,
            updated_at: r.try_get("updated_at")?,
            finished_at: r.try_get("finished_at")?,
        })
    }

    /// What every surface shows of an import; the plan only where asked (`get`).
    pub(crate) fn view(&self, with_plan: bool) -> Value {
        let mut view = json!({
            "id": self.id,
            "connection": self.connection_id,
            "source_kind": self.source_kind,
            "item_key": self.item_key,
            "file_name": self.file_name,
            "file_digest": self.file_digest,
            "importer": self.importer,
            "project": self.plan["flow_input"]["project"],
            "state": self.state,
            "flow": self.flow_id,
            "copy_values": self.copy_values,
            "plan_hash": self.plan_hash,
            "claimed_by": self.claimed_by,
            "created_by": self.created_by,
            "created_at": ts(Some(self.created_at)),
            "updated_at": ts(Some(self.updated_at)),
            "finished_at": ts(self.finished_at),
        });
        if with_plan {
            view["plan"] = self.plan.clone();
        }
        view
    }
}

/// The answer of an apply (and of the same key and body asked again).
fn answer(row: &Import) -> Value {
    json!({
        "import": row.id,
        "state": row.state,
        "flow": row.flow_id,
        "poll": format!("/v1/accounts/imports/{}", row.id),
        "flow_poll": row.flow_id.as_ref().map(|f| format!("/v1/deploy-flow/flows/{f}")),
    })
}

// ── inputs ───────────────────────────────────────────────────────────────────────────────────

/// A project file as given: its name and its content in base64. Never kept; `Debug` shows the
/// name and the content's length only.
#[derive(Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct FileInput {
    pub(crate) name: String,
    pub(crate) content_base64: String,
}

impl fmt::Debug for FileInput {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("FileInput")
            .field("name", &self.name)
            .field("content_base64_len", &self.content_base64.len())
            .finish()
    }
}

/// What the person changes in the importer's answer: the project, the environment, the
/// resource's name, the target, the ref.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Overrides {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) project: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) environment: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) resource: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) target: Option<String>,
    #[serde(default, rename = "ref", skip_serializing_if = "Option::is_none")]
    pub(crate) reference: Option<String>,
}

impl Overrides {
    /// `flow_input` with the overrides in place (each under the deploy flow's own name for it).
    pub(crate) fn apply(&self, flow_input: &mut Value) {
        let Some(map) = flow_input.as_object_mut() else {
            return;
        };
        for (key, value) in [
            ("project", &self.project),
            ("environment", &self.environment),
            ("name", &self.resource),
            ("target", &self.target),
            ("ref", &self.reference),
        ] {
            if let Some(value) = value {
                map.insert(key.to_owned(), json!(value));
            }
        }
    }
}

/// `accounts.imports.plan`'s input.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct PlanInput {
    #[serde(default)]
    pub(crate) item: Option<String>,
    #[serde(default)]
    pub(crate) file: Option<FileInput>,
    #[serde(default)]
    pub(crate) overrides: Overrides,
}

/// `accounts.imports.apply`'s input. No `Debug`: it holds values.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct ApplyInput {
    pub(crate) import: String,
    pub(crate) plan_hash: String,
    #[serde(default)]
    pub(crate) values: BTreeMap<String, String>,
    #[serde(default)]
    pub(crate) copy_values: bool,
    #[serde(default)]
    pub(crate) file: Option<FileInput>,
    #[serde(default)]
    pub(crate) idempotency_key: Option<String>,
}

// ── the source ───────────────────────────────────────────────────────────────────────────────

/// A source resolved: what the importer reads, its importer, and the row's facts.
struct Source {
    read: ImportSource,
    importer: Arc<dyn Importer>,
    /// An item's connection; `None` for a file.
    connection: Option<Connection>,
    item_key: Option<String>,
    /// The item's name at its provider, or the file's name.
    name: String,
    file_name: Option<String>,
    file_digest: Option<String>,
    /// Whether the provider gives variable values (`copy_values` can work).
    values_copyable: bool,
    /// The values the provider gave (only when asked): kept out of `read`, so the importer never
    /// sees them.
    copied: BTreeMap<String, SecretValue>,
}

impl Source {
    fn view(&self) -> Value {
        match &self.connection {
            Some(connection) => json!({
                "kind": "account_item",
                "connection": connection.id,
                "provider": connection.provider,
                "item_key": self.item_key,
                "name": self.name,
            }),
            None => json!({
                "kind": "project_file",
                "file_name": self.file_name,
                "file_digest": self.file_digest,
            }),
        }
    }
}

/// The text of a refusal from an importer or another plugin, cut short.
fn short(text: &str) -> String {
    text.chars().take(300).collect()
}

/// Decodes a project file: base64, at most [`MAX_FILE_BYTES`].
///
/// # Errors
/// `invalid_input` for text that is not base64 or a file too large.
pub(crate) fn decode(text: &str) -> Result<Vec<u8>, OneError> {
    let too_large = || errors::invalid("a project file is at most 1 MiB");
    if text.len() > MAX_ENCODED + 2 {
        return Err(too_large());
    }
    let bytes = base64::engine::general_purpose::STANDARD
        .decode(text.trim())
        .map_err(|_| errors::invalid("`file.content_base64` is not base64"))?;
    if bytes.len() > MAX_FILE_BYTES {
        return Err(too_large());
    }
    Ok(bytes)
}

/// The SHA-256 of `bytes`, in hex.
fn digest(bytes: &[u8]) -> String {
    hex::encode(Sha256::digest(bytes))
}

/// Whether `name` is a file name: no directory, no control character, at most 255 bytes.
fn file_name_ok(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 255
        && name != "."
        && name != ".."
        && !name.contains(['/', '\\'])
        && !name.chars().any(char::is_control)
}

fn resolve_file(deps: &Deps, file: &FileInput) -> Result<Source, OneError> {
    let name = file.name.trim();
    if !file_name_ok(name) {
        return Err(errors::invalid(
            "`file.name` is a file's name, without a directory, at most 255 bytes",
        ));
    }
    let importer = deps.importers.for_file(name).ok_or_else(|| {
        errors::refuse(
            Reason::NoImporter,
            &format!("no importer reads a file named `{name}`"),
        )
    })?;
    let content = decode(&file.content_base64)?;
    let file_digest = digest(&content);
    Ok(Source {
        read: ImportSource::ProjectFile {
            name: name.to_owned(),
            content,
        },
        importer,
        connection: None,
        item_key: None,
        name: name.to_owned(),
        file_name: Some(name.to_owned()),
        file_digest: Some(file_digest),
        values_copyable: false,
        copied: BTreeMap::new(),
    })
}

/// The connection and item key a found item (`dsi_…`) names, through discovery, as the person.
async fn found_item(
    deps: &Deps,
    cx: &ActionContext,
    item: &str,
) -> Result<(String, String), OneError> {
    let found = ever_one_plugin_api::actions::invoke(
        &deps.actions,
        &deps.tenancy,
        cx,
        "discovery.items.get",
        json!({ "item": item }),
    )
    .await?;
    let source = found["source_id"].as_str().unwrap_or_default();
    let key = found["key"].as_str().unwrap_or_default();
    if !ids::valid(source, ids::CONNECTION) || !key.contains(':') {
        return Err(errors::refuse(
            Reason::NotImportable,
            "only a project found in a connected account is imported here",
        ));
    }
    Ok((source.to_owned(), key.to_owned()))
}

/// The item `key` of `connection`, described afresh (one call from the connection's budget),
/// with its variable values when `copy_values` (kept apart from what the importer reads).
async fn resolve_item(
    deps: &Deps,
    cx: &ActionContext,
    connection: &str,
    key: &str,
    copy_values: bool,
) -> Result<Source, OneError> {
    let Some((kind, native_id)) = key.split_once(':') else {
        return Err(errors::refuse(
            Reason::NotImportable,
            "only a project found in a connected account is imported here",
        ));
    };
    let connection = connect::found(deps, cx.workspace, connection).await?;
    match connection.state.as_str() {
        "disconnected" => {
            return Err(errors::refuse(
                Reason::Disconnected,
                "the connection was disconnected",
            ));
        }
        "revoked" => {
            return Err(errors::refuse(
                Reason::Revoked,
                "the provider refused this connection's credential: verify it again, or connect the account again",
            ));
        }
        _ => {}
    }
    let provider = deps.providers.get(&connection.provider).ok_or_else(|| {
        errors::refuse(
            Reason::ProviderUnavailable,
            &format!("the `{}` provider is not installed", connection.provider),
        )
    })?;
    // The importer first: without one, the provider is not called.
    let importer = deps
        .importers
        .for_item(&connection.provider, kind)
        .ok_or_else(|| {
            errors::refuse(
                Reason::NoImporter,
                &format!(
                    "no importer reads `{kind}` items of `{}`",
                    connection.provider
                ),
            )
        })?;
    if copy_values && !provider.gives_values() {
        return Err(errors::refuse(
            Reason::NotImportable,
            &format!(
                "`{}` gives no variable values: give them in `values`",
                connection.provider
            ),
        ));
    }
    adopt::keep_to_budget(deps, &connection, provider.as_ref()).await?;
    let credential = connect::open(deps, &connection).await?;
    let described = provider
        .describe(
            &connect::cx(cx.workspace, &connection.id, &credential, DESCRIBE_WITHIN),
            kind,
            native_id,
            copy_values,
        )
        .await
        // A provider's message is cleaned of the credential's values while it is still here.
        .map_err(|e| {
            let clean = credential.redact(&e.to_string());
            (e, clean)
        });
    drop(credential);
    let mut described = match described {
        Ok(d) => d,
        Err((AccountError::NotFound, _)) => {
            return Err(OneError::not_found(format!(
                "project `{native_id}` in connection `{}`",
                connection.id
            )));
        }
        Err((AccountError::Unsupported(_), _)) if copy_values => {
            return Err(errors::refuse(
                Reason::NotImportable,
                "the provider gives no variable values for this project: give them in `values`",
            ));
        }
        Err((e, clean)) => return Err(errors::from_provider(&e, &clean)),
    };
    let copied = described.values.take().unwrap_or_default();
    Ok(Source {
        name: described.object.name.clone(),
        read: ImportSource::AccountItem {
            provider: connection.provider.clone(),
            kind: kind.to_owned(),
            described: Box::new(described),
        },
        importer,
        values_copyable: provider.gives_values(),
        connection: Some(connection),
        item_key: Some(key.to_owned()),
        file_name: None,
        file_digest: None,
        copied,
    })
}

// ── the plan ─────────────────────────────────────────────────────────────────────────────────

fn finding(code: &str, level: Level, subject: &str, fix: &str) -> ImportFinding {
    ImportFinding {
        code: code.to_owned(),
        level,
        subject: subject.to_owned(),
        fix: fix.to_owned(),
    }
}

/// Canonical JSON: object keys sorted at every depth.
pub(crate) fn canonical(value: &Value) -> String {
    fn sorted(v: &Value) -> Value {
        match v {
            Value::Object(map) => {
                let ordered: BTreeMap<&String, Value> =
                    map.iter().map(|(k, v)| (k, sorted(v))).collect();
                Value::Object(ordered.into_iter().map(|(k, v)| (k.clone(), v)).collect())
            }
            Value::Array(items) => Value::Array(items.iter().map(sorted).collect()),
            other => other.clone(),
        }
    }
    sorted(value).to_string()
}

/// An import's hash: SHA-256 of `{ flow_input, deploy_plan_hash }` in canonical JSON. What the
/// deploy flow plans is in through its own hash; the findings' texts are not.
pub(crate) fn plan_hash(flow_input: &Value, deploy: Option<&Value>) -> String {
    let deploy_hash = deploy
        .and_then(|d| d.get("plan_hash"))
        .cloned()
        .unwrap_or(Value::Null);
    let doc = json!({ "flow_input": flow_input, "deploy_plan_hash": deploy_hash });
    hex::encode(Sha256::digest(canonical(&doc).as_bytes()))
}

/// The deploy preview: `deploy-flow.plan`'s answer for `flow_input`, invoked as the person, or a
/// finding that says why there is none (the action is not registered here, or it refused).
pub(crate) async fn preview(
    actions: &ActionRegistry,
    authorizer: &dyn Authorizer,
    cx: &ActionContext,
    flow_input: &Value,
) -> (Option<Value>, Option<ImportFinding>) {
    if actions.get(PLAN).is_none() {
        return (
            None,
            Some(finding(
                "deploy_flow.unavailable",
                Level::Info,
                PLAN,
                "This installation has no Git deploy flow, so the import shows no deploy plan; applying it needs the flow.",
            )),
        );
    }
    match ever_one_plugin_api::actions::invoke(actions, authorizer, cx, PLAN, flow_input.clone())
        .await
    {
        Ok(doc) => (Some(doc), None),
        Err(e) => (
            None,
            Some(finding(
                "deploy_flow.plan_failed",
                Level::Warning,
                PLAN,
                &format!(
                    "The Git deploy flow could not plan this import: {}",
                    short(&e.to_string())
                ),
            )),
        ),
    }
}

/// A plan computed, not stored.
struct Computed {
    /// The importer's answer, the overrides in place.
    plan: ImportPlan,
    /// The deploy flow's plan, when there is one.
    deploy: Option<Value>,
    /// The importer's findings, then the preview's.
    findings: Vec<ImportFinding>,
    hash: String,
}

async fn compute(
    deps: &Deps,
    cx: &ActionContext,
    source: &Source,
    overrides: &Overrides,
) -> Result<Computed, OneError> {
    let mut plan = source
        .importer
        .plan(&source.read)
        .map_err(|e| errors::refuse(Reason::NotImportable, &short(&e.to_string())))?;
    overrides.apply(&mut plan.flow_input);
    let (deploy, note) = preview(&deps.actions, &deps.tenancy, cx, &plan.flow_input).await;
    let mut findings = plan.findings.clone();
    findings.extend(note);
    let hash = plan_hash(&plan.flow_input, deploy.as_ref());
    Ok(Computed {
        plan,
        deploy,
        findings,
        hash,
    })
}

/// The variables as a plan shows them: names, and whether each has a default, never its value.
pub(crate) fn variables_view(variables: &[ImportVariable]) -> Value {
    Value::Array(
        variables
            .iter()
            .map(|v| {
                json!({ "name": v.name, "secret_like": v.secret_like,
                        "has_default": v.default.is_some() })
            })
            .collect(),
    )
}

/// The plan document every surface shows and the row keeps.
fn plan_doc(source: &Source, overrides: &Overrides, computed: &Computed) -> Value {
    let mut findings = computed.findings.clone();
    // Blockers first, then warnings, then the rest, each in the importer's order.
    findings.sort_by_key(|f| std::cmp::Reverse(f.level));
    let deploy_blocked = computed
        .deploy
        .as_ref()
        .is_some_and(|d| d["blocked"] == true);
    json!({
        "source": source.view(),
        "importer": source.importer.id(),
        "overrides": overrides,
        "flow_input": computed.plan.flow_input,
        "variables": variables_view(&computed.plan.variables),
        "findings": findings,
        "unmapped": computed.plan.unmapped,
        "deploy_plan": computed.deploy,
        "blocked": computed.plan.blocked() || deploy_blocked,
        "not_done": NOT_DONE,
        "values_copyable": source.values_copyable,
        "plan_hash": computed.hash,
    })
}

/// Appends an import's event in the caller's transaction (the topic's fields: `id`, `provider`,
/// `name`, `state`, `at`): the provider is the connection's, or `file`; the name is the project's.
pub(crate) async fn announce(
    tx: &mut sqlx::PgConnection,
    workspace: WorkspaceId,
    kind: &str,
    id: &str,
) -> Result<(), OneError> {
    let row = sqlx::query(
        "SELECT coalesce(c.provider, 'file') AS provider,
                coalesce(i.plan->'flow_input'->>'project', i.file_name, i.id) AS name, i.state
           FROM p_accounts.imports i
           LEFT JOIN p_accounts.connections c ON c.id = i.connection_id
          WHERE i.workspace_id = $1 AND i.id = $2",
    )
    .bind(workspace.to_string())
    .bind(id)
    .fetch_one(&mut *tx)
    .await
    .map_err(pg)?;
    let provider: String = row.try_get("provider").map_err(pg)?;
    let name: String = row.try_get("name").map_err(pg)?;
    let state: String = row.try_get("state").map_err(pg)?;
    OutboxWriter::append(
        &mut *tx,
        &PendingEvent::new(
            store::topic(workspace),
            kind,
            json!({ "id": id, "provider": provider, "name": name, "state": state,
                    "at": ts(Some(OffsetDateTime::now_utc())) }),
        ),
    )
    .await
    .map(|_| ())
    .map_err(OneError::from)
}

/// `accounts.imports.plan` (plan §5.5 steps 1–5).
///
/// # Errors
/// Invalid input, the item or connection not found, no importer (`no_importer`), a source the
/// importer refuses (`not_importable`), the connection's state, wait or budget, the provider
/// refusing.
pub(crate) async fn plan(
    deps: &Deps,
    cx: &ActionContext,
    input: PlanInput,
) -> Result<Value, OneError> {
    let source = match (input.item.as_deref(), input.file.as_ref()) {
        (Some(item), None) => {
            let (connection, key) = found_item(deps, cx, item).await?;
            resolve_item(deps, cx, &connection, &key, false).await?
        }
        (None, Some(file)) => resolve_file(deps, file)?,
        _ => {
            return Err(errors::invalid(
                "name the project by `item`, or give its `file`",
            ));
        }
    };
    let computed = compute(deps, cx, &source, &input.overrides).await?;
    let doc = plan_doc(&source, &input.overrides, &computed);
    let id = ids::import();
    let mut tx = deps.pool.begin().await.map_err(pg)?;
    sqlx::query(
        "INSERT INTO p_accounts.imports
            (id, workspace_id, connection_id, source_kind, item_key, file_name, file_digest,
             importer, plan, plan_hash, created_by)
         VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11)",
    )
    .bind(&id)
    .bind(cx.workspace.to_string())
    .bind(source.connection.as_ref().map(|c| c.id.clone()))
    .bind(if source.connection.is_some() {
        "account_item"
    } else {
        "project_file"
    })
    .bind(&source.item_key)
    .bind(&source.file_name)
    .bind(&source.file_digest)
    .bind(source.importer.id())
    .bind(&doc)
    .bind(&computed.hash)
    .bind(cx.principal.account().map(|a| a.to_string()))
    .execute(&mut *tx)
    .await
    .map_err(pg)?;
    announce(&mut tx, cx.workspace, "accounts.import_planned", &id).await?;
    store::audit(
        &mut tx,
        &cx.principal,
        cx.workspace,
        "accounts.imports.plan",
        &id,
        json!({ "importer": source.importer.id(), "source": source.view(),
                "plan_hash": computed.hash }),
    )
    .await?;
    tx.commit().await.map_err(pg)?;
    let mut out = doc;
    out["import"] = json!(id);
    out["state"] = json!("planned");
    out["poll"] = json!(format!("/v1/accounts/imports/{id}"));
    Ok(out)
}

// ── apply ────────────────────────────────────────────────────────────────────────────────────

/// Why an apply did nothing.
pub(crate) enum Refusal {
    /// Any other refusal.
    Error(OneError),
    /// The plan changed since it was confirmed: the new plan, which the row now keeps.
    PlanChanged(Value),
    /// A blocker stands: the findings (names, never values).
    Blocked(Value),
}

impl From<OneError> for Refusal {
    fn from(e: OneError) -> Self {
        Self::Error(e)
    }
}

impl Refusal {
    /// The refusal as the workspace error the action layer carries.
    pub(crate) fn into_error(self) -> OneError {
        match self {
            Self::Error(e) => e,
            Self::PlanChanged(plan) => errors::refuse(
                Reason::PlanChanged,
                &format!(
                    "the plan changed since it was confirmed (plan_hash is now {}): review it, then apply again",
                    plan["plan_hash"].as_str().unwrap_or("unknown")
                ),
            ),
            Self::Blocked(blocked) => {
                let subjects: Vec<String> = blocked["findings"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .map(|f| {
                        format!(
                            "{} ({})",
                            f["code"].as_str().unwrap_or_default(),
                            f["subject"].as_str().unwrap_or_default()
                        )
                    })
                    .collect();
                errors::refuse(
                    Reason::PlanBlocked,
                    &format!("nothing was applied; blockers: {}", subjects.join(", ")),
                )
            }
        }
    }
}

/// Whether `name` is a variable name the deploy flow takes.
fn variable_name_ok(name: &str) -> bool {
    let mut chars = name.chars();
    name.len() <= 128
        && chars
            .next()
            .is_some_and(|c| c.is_ascii_alphabetic() || c == '_')
        && chars.all(|c| c.is_ascii_alphanumeric() || c == '_')
}

/// The variables a create gives a value to: exactly those the deploy plan gives one (`${given}`),
/// as `deploy-flow.create` takes them, each with the importer's default where it has one (a name
/// the flow detected besides the importer's has none); the importer's own without a deploy plan.
pub(crate) fn flow_variables(
    variables: &[ImportVariable],
    deploy: Option<&Value>,
) -> Vec<ImportVariable> {
    let Some(deploy) = deploy else {
        return variables.to_vec();
    };
    let mut out: Vec<ImportVariable> = Vec::new();
    for name in deploy["operations"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|o| o["op"] == "set_variable" && o["input"]["value"] == "${given}")
        .filter_map(|o| o["subject"].as_str())
    {
        if out.iter().any(|v| v.name == name) {
            continue;
        }
        out.push(
            variables
                .iter()
                .find(|v| v.name == name)
                .cloned()
                .unwrap_or_else(|| ImportVariable {
                    name: name.to_owned(),
                    secret_like: true,
                    default: None,
                }),
        );
    }
    out
}

/// The values an apply sets, one per variable of the plan: the given one, else the copied one,
/// else the source's default; and the names left without any. A given value for a name the plan
/// does not set is refused, by name.
///
/// # Errors
/// `invalid_input` naming the names (never a value).
pub(crate) fn values_for(
    variables: &[ImportVariable],
    given: &BTreeMap<String, String>,
    copied: &BTreeMap<String, SecretValue>,
) -> Result<(BTreeMap<String, SecretValue>, Vec<String>), OneError> {
    if given.keys().any(|n| !variable_name_ok(n)) {
        return Err(errors::invalid(
            "a key of `values` is a variable name ([A-Za-z_][A-Za-z0-9_]*, at most 128)",
        ));
    }
    let names: BTreeSet<&str> = variables.iter().map(|v| v.name.as_str()).collect();
    let unknown: Vec<&str> = given
        .keys()
        .map(String::as_str)
        .filter(|n| !names.contains(n))
        .collect();
    if !unknown.is_empty() {
        return Err(errors::invalid(&format!(
            "the plan sets no variable named {}",
            unknown.join(", ")
        )));
    }
    let mut out = BTreeMap::new();
    let mut missing = Vec::new();
    for variable in variables {
        let value = given
            .get(&variable.name)
            .map(|v| SecretValue::new(v.clone()))
            .or_else(|| copied.get(&variable.name).cloned())
            .or_else(|| variable.default.clone().map(SecretValue::new));
        match value {
            Some(value) => {
                out.insert(variable.name.clone(), value);
            }
            None => missing.push(variable.name.clone()),
        }
    }
    Ok((out, missing))
}

/// The request hash of an apply: the import, the confirmed hash, the given values' names (never
/// a value), `copy_values` and the file's digest.
pub(crate) fn request_hash<'a>(
    import: &str,
    confirmed: &str,
    names: impl Iterator<Item = &'a String>,
    copy_values: bool,
    file_digest: Option<&str>,
) -> String {
    let names: BTreeSet<&String> = names.collect();
    let doc = json!({ "import": import, "plan_hash": confirmed, "values": names,
                      "copy_values": copy_values, "file_digest": file_digest });
    hex::encode(Sha256::digest(canonical(&doc).as_bytes()))
}

/// What `deploy-flow.create` is given: the import's flow input as planned, the deploy plan's
/// hash, the values (sealed by the flow, never shown again), and the import's id as the key.
pub(crate) fn create_input(
    flow_input: &Value,
    deploy_hash: &str,
    values: BTreeMap<String, SecretValue>,
    key: &str,
) -> Value {
    let mut input = flow_input.clone();
    if let Some(map) = input.as_object_mut() {
        map.insert("plan_hash".into(), json!(deploy_hash));
        if !values.is_empty() {
            map.insert(
                "values".into(),
                Value::Object(
                    values
                        .into_iter()
                        .map(|(name, value)| (name, Value::String(value.expose().to_owned())))
                        .collect(),
                ),
            );
        }
        map.insert("idempotency_key".into(), json!(key));
    }
    input
}

/// `accounts.imports.apply` (plan §5.5, apply steps 1–4).
///
/// # Errors
/// [`Refusal::PlanChanged`], [`Refusal::Blocked`], or: the assistant (forbidden), the import not
/// found, not `planned` nor a stopped try of this caller's with this request (`import_state`),
/// the key used for another request (`idempotency_mismatch`), no deploy flow here
/// (`deploy_flow_unavailable`), what resolving the source refuses, what the create refuses.
#[allow(
    clippy::too_many_lines,
    reason = "the apply's steps, one after another"
)]
pub(crate) async fn apply(
    deps: &Deps,
    cx: &ActionContext,
    input: ApplyInput,
) -> Result<Value, Refusal> {
    if matches!(cx.principal, Principal::Assistant { .. }) {
        return Err(OneError::forbidden(ASSISTANT_REFUSED).into());
    }
    let not_found = || OneError::not_found(format!("import `{}`", input.import));
    if !ids::valid(&input.import, ids::IMPORT) {
        return Err(not_found().into());
    }
    let row = get(&deps.pool, cx.workspace, &input.import)
        .await?
        .ok_or_else(not_found)?;
    let file_digest = match &input.file {
        Some(file) => Some(digest(&decode(&file.content_base64)?)),
        None => None,
    };
    let request = request_hash(
        &input.import,
        &input.plan_hash,
        input.values.keys(),
        input.copy_values,
        file_digest.as_deref(),
    );
    // The same key and body: the same answer.
    if let Some(key) = input.idempotency_key.as_deref()
        && let Some(earlier) = by_key(&deps.pool, cx.workspace, key).await?
    {
        if earlier.id != row.id || earlier.request_hash.as_deref() != Some(request.as_str()) {
            return Err(errors::refuse(
                Reason::IdempotencyMismatch,
                &format!(
                    "this idempotency key was used for another request: it answers import {} ({}); nothing was applied: use another key",
                    earlier.id, earlier.state
                ),
            )
            .into());
        }
        if earlier.flow_id.is_some() || earlier.state != "applying" {
            return Ok(answer(&earlier));
        }
    }
    // A try that stopped between taking the import and recording its flow: the account that took
    // it finishes it with the same request, with or without its key.
    // The deploy flow keeps keys per caller, so anyone else's create could make a second flow.
    let resume = row.state == "applying" && row.flow_id.is_none();
    if resume {
        let caller = cx.principal.account().map(|a| a.to_string());
        if caller.is_none() || row.claimed_by != caller {
            return Err(errors::refuse(
                Reason::ImportState,
                &format!(
                    "import {} is being applied by the account that started applying it: only that account finishes it, by sending the same request again",
                    row.id
                ),
            )
            .into());
        }
        if row.request_hash.as_deref() != Some(request.as_str()) {
            return Err(errors::refuse(
                Reason::ImportState,
                &format!(
                    "import {} is being applied with another request: send that same request again (its plan_hash, value names, copy_values and file) to finish it",
                    row.id
                ),
            )
            .into());
        }
    } else if row.state != "planned" {
        return Err(errors::refuse(
            Reason::ImportState,
            &format!(
                "import {} is `{}`: an import is applied once; plan it again to import once more",
                row.id, row.state
            ),
        )
        .into());
    }
    if deps.actions.get(CREATE).is_none() {
        return Err(errors::refuse(
            Reason::DeployFlowUnavailable,
            "this installation has no Git deploy flow, which applies an import",
        )
        .into());
    }
    // A try that stopped after its create committed: the flow the import's key made is recorded
    // as it is, without reading the source again, which a revoked connection, a provider outage
    // or a spent budget would refuse.
    if resume && let Some(flow) = made_flow(deps, cx, &row.id).await {
        let row = record_flow(deps, cx, &row.id, &flow).await?;
        return Ok(answer(&row));
    }
    let overrides: Overrides =
        serde_json::from_value(row.plan["overrides"].clone()).unwrap_or_default();
    let source = if row.source_kind == "project_file" {
        let file = input.file.as_ref().ok_or_else(|| {
            errors::invalid(
                "a file import is applied with its file again (`file`): it was never kept",
            )
        })?;
        if input.copy_values {
            return Err(errors::invalid(
                "a project file has no values to copy: give them in `values`",
            )
            .into());
        }
        if file_digest != row.file_digest || Some(file.name.trim()) != row.file_name.as_deref() {
            return Err(errors::refuse(
                Reason::PlanChanged,
                "the file is not the one planned: plan it again",
            )
            .into());
        }
        resolve_file(deps, file)?
    } else {
        if input.file.is_some() {
            return Err(errors::invalid("`file` goes with a file import").into());
        }
        let (Some(connection), Some(key)) = (row.connection_id.as_deref(), row.item_key.as_deref())
        else {
            return Err(not_found().into());
        };
        resolve_item(deps, cx, connection, key, input.copy_values).await?
    };
    let job = if resume {
        resumed(&row, &source, &input.values)?
    } else {
        first_try(deps, cx, &row, &source, &overrides, &input, request).await?
    };
    drop(source);
    // The rest runs in a task of its own, so a caller that goes away cannot cut the apply off
    // between taking the import, the create and recording its flow.
    let (deps, cx, id) = (deps.clone(), cx.clone(), row.id);
    tokio::spawn(async move { carry(&deps, &cx, &id, job).await })
        .await
        .map_err(|e| OneError::internal(format!("the apply's task stopped: {e}")))?
        .map_err(Refusal::from)
}

/// What taking an import keeps of its apply.
struct Claim {
    doc: Value,
    hash: String,
    copy_values: bool,
    key: Option<String>,
    request: String,
}

/// The apply's last steps, as its task carries them. No `Debug`: it holds values.
struct Job {
    /// The import to take first; `None` when finishing a try that took it already.
    claim: Option<Claim>,
    flow_input: Value,
    deploy_hash: String,
    values: BTreeMap<String, SecretValue>,
}

/// The blocker of a variable left without a value.
fn value_needed(name: &str) -> ImportFinding {
    finding(
        "variable.value_needed",
        Level::Blocker,
        name,
        "Give its value in `values`, or copy it with `copy_values` when the provider gives values.",
    )
}

/// A try that stopped between taking the import and recording its flow, finished: the flow input
/// and deploy plan hash the import kept, never a plan made again (the flow its key may have made
/// changes what a new plan says, so it would refuse a replay), with the values found again for the
/// kept deploy plan's variables.
///
/// # Errors
/// [`Refusal::Blocked`] when a variable has no value now (the import stays `applying`: a flow may
/// run); what the importer refuses.
fn resumed(
    row: &Import,
    source: &Source,
    given: &BTreeMap<String, String>,
) -> Result<Job, Refusal> {
    let deploy = &row.plan["deploy_plan"];
    let Some(deploy_hash) = deploy["plan_hash"].as_str().map(str::to_owned) else {
        return Err(OneError::internal(format!(
            "import {} was taken without a deploy plan",
            row.id
        ))
        .into());
    };
    let plan = source
        .importer
        .plan(&source.read)
        .map_err(|e| errors::refuse(Reason::NotImportable, &short(&e.to_string())))?;
    let variables = flow_variables(&plan.variables, Some(deploy));
    let (values, missing) = values_for(&variables, given, &source.copied)?;
    if !missing.is_empty() {
        let blockers: Vec<ImportFinding> = missing.iter().map(|n| value_needed(n)).collect();
        return Err(Refusal::Blocked(json!({
            "import": row.id,
            "findings": blockers,
            "deploy_plan": deploy,
        })));
    }
    Ok(Job {
        claim: None,
        flow_input: row.plan["flow_input"].clone(),
        deploy_hash,
        values,
    })
}

/// A first try: the source planned again and compared with the confirmed hash, the values and the
/// blockers, and what taking the import keeps.
///
/// # Errors
/// [`Refusal::PlanChanged`] (the row keeps the new plan), [`Refusal::Blocked`], what planning
/// refuses.
async fn first_try(
    deps: &Deps,
    cx: &ActionContext,
    row: &Import,
    source: &Source,
    overrides: &Overrides,
    input: &ApplyInput,
    request: String,
) -> Result<Job, Refusal> {
    let computed = compute(deps, cx, source, overrides).await?;
    let doc = plan_doc(source, overrides, &computed);
    if computed.hash != input.plan_hash {
        replan(deps, cx, &row.id, &doc, &computed.hash).await?;
        let mut changed = doc;
        changed["import"] = json!(row.id);
        changed["state"] = json!("planned");
        return Err(Refusal::PlanChanged(changed));
    }
    let variables = flow_variables(&computed.plan.variables, computed.deploy.as_ref());
    let (values, missing) = values_for(&variables, &input.values, &source.copied)?;
    let mut blockers: Vec<ImportFinding> = missing.iter().map(|n| value_needed(n)).collect();
    blockers.extend(
        computed
            .findings
            .iter()
            .filter(|f| f.level == Level::Blocker)
            .cloned(),
    );
    let deploy_hash = computed
        .deploy
        .as_ref()
        .and_then(|d| d["plan_hash"].as_str())
        .map(str::to_owned);
    match (&computed.deploy, &deploy_hash) {
        (Some(deploy), Some(_)) if deploy["blocked"] == true => blockers.push(finding(
            "deploy_flow.blocked",
            Level::Blocker,
            PLAN,
            "The deploy plan has a blocker: see `deploy_plan.findings`.",
        )),
        (Some(_), Some(_)) => {}
        _ => blockers.extend(
            computed
                .findings
                .iter()
                .filter(|f| f.code.starts_with("deploy_flow."))
                .map(|f| ImportFinding {
                    level: Level::Blocker,
                    ..f.clone()
                }),
        ),
    }
    let Some(deploy_hash) = deploy_hash.filter(|_| blockers.is_empty()) else {
        return Err(Refusal::Blocked(json!({
            "import": row.id,
            "findings": blockers,
            "deploy_plan": computed.deploy,
        })));
    };
    Ok(Job {
        claim: Some(Claim {
            doc,
            hash: computed.hash,
            copy_values: input.copy_values,
            key: input.idempotency_key.clone(),
            request,
        }),
        flow_input: computed.plan.flow_input,
        deploy_hash,
        values,
    })
}

/// Takes the import (unless the try took it already), has the deploy flow create it with the
/// import's id as the key, and records the flow: what a caller that goes away cannot cut apart.
///
/// # Errors
/// What taking the import refuses, what the create refuses, a create that answers no flow,
/// storage.
async fn carry(deps: &Deps, cx: &ActionContext, id: &str, job: Job) -> Result<Value, OneError> {
    let first = job.claim.is_some();
    if let Some(c) = &job.claim {
        claim(
            deps,
            cx,
            id,
            &c.doc,
            &c.hash,
            c.copy_values,
            c.key.as_deref(),
            &c.request,
            job.values.keys(),
        )
        .await?;
    }
    let create = create_input(&job.flow_input, &job.deploy_hash, job.values, id);
    let ask = |input: Value| {
        ever_one_plugin_api::actions::invoke(&deps.actions, &deps.tenancy, cx, CREATE, input)
    };
    let mut created = ask(create.clone()).await;
    // Two tries of one import race: the first one runs on after its caller left, and its caller's
    // resend finishes it. When one create plans after the other's flow made the project, the
    // deploy flow says the plan changed, but the other create has committed by then, so asked once
    // more under the same key it answers that flow: a resend's and a first try's alike (given back,
    // the import would be `planned` while the resend's flow runs, which its `record_flow` would
    // then not find).
    if created
        .as_ref()
        .is_err_and(|e| reason_of(e) == "plan_changed")
    {
        created = ask(create).await;
    }
    let flow = match created {
        Ok(out) => created_flow(&out)?,
        Err(e) => {
            // A first try's refused create made nothing: the import is given back. A finished
            // try's only when the deploy flow says its plan changed, as it then made nothing under
            // the key either; after any other refusal a flow its key made may run, and the next
            // try finds it. An import another try recorded a flow on
            // meanwhile is not given back: its flow is the answer.
            if (first || reason_of(&e) == "plan_changed")
                && !give_back(deps, cx, id, &e).await?
                && let Some(row) = get(&deps.pool, cx.workspace, id).await?
                && row.flow_id.is_some()
            {
                return Ok(answer(&row));
            }
            return Err(e);
        }
    };
    let row = record_flow(deps, cx, id, &flow).await?;
    // Ids only: what the flow was given is the flow's to keep.
    tracing::info!(import = %row.id, flow = %flow, "accounts: an import's deploy flow was created");
    Ok(answer(&row))
}

/// The flow the caller's create made under the import's key, as the deploy flow lists it (keys are
/// each caller's own, so only the account that took the import finds it); `None` when its key
/// made none, or the deploy flow cannot say (the create, asked with the key, replays it then).
async fn made_flow(deps: &Deps, cx: &ActionContext, id: &str) -> Option<String> {
    let listed = ever_one_plugin_api::actions::invoke(
        &deps.actions,
        &deps.tenancy,
        cx,
        LIST,
        json!({ "idempotency_key": id }),
    )
    .await
    .map_err(|e| {
        tracing::debug!(import = %id, reason = %reason_of(&e),
            "accounts: the deploy flow did not list the import's key");
    })
    .ok()?;
    listed["flows"].as_array()?.first()?["id"]
        .as_str()
        .filter(|f| !f.is_empty())
        .map(str::to_owned)
}

/// The flow a create answered.
///
/// # Errors
/// An answer without one, never recorded as an empty flow: the import stays `applying`, as the
/// create may have made a flow, and the next try of the account that took it asks again.
fn created_flow(out: &Value) -> Result<String, OneError> {
    out["flow"]
        .as_str()
        .filter(|f| !f.is_empty())
        .map(str::to_owned)
        .ok_or_else(|| OneError::internal("the deploy flow's create answered no flow"))
}

/// Keeps the new plan of an import that is still `planned` (its plan changed under it), with
/// its event and audit row.
async fn replan(
    deps: &Deps,
    cx: &ActionContext,
    id: &str,
    doc: &Value,
    hash: &str,
) -> Result<(), OneError> {
    let mut tx = deps.pool.begin().await.map_err(pg)?;
    let updated = sqlx::query(
        "UPDATE p_accounts.imports SET plan = $3, plan_hash = $4, updated_at = now()
          WHERE workspace_id = $1 AND id = $2 AND state = 'planned'",
    )
    .bind(cx.workspace.to_string())
    .bind(id)
    .bind(doc)
    .bind(hash)
    .execute(&mut *tx)
    .await
    .map_err(pg)?
    .rows_affected();
    if updated > 0 {
        announce(&mut tx, cx.workspace, "accounts.import_planned", id).await?;
        store::audit(
            &mut tx,
            &cx.principal,
            cx.workspace,
            "accounts.imports.replan",
            id,
            json!({ "plan_hash": hash }),
        )
        .await?;
    }
    tx.commit().await.map_err(pg)
}

/// Takes the import for this apply (`planned` → `applying`), with the plan it applies, the key,
/// the request's hash and the account that takes it, its event and audit row: of two applies at
/// once, one takes it.
#[allow(
    clippy::too_many_arguments,
    reason = "what the row keeps of the apply, each its own column"
)]
async fn claim<'a>(
    deps: &Deps,
    cx: &ActionContext,
    id: &str,
    doc: &Value,
    hash: &str,
    copy_values: bool,
    key: Option<&str>,
    request: &str,
    names: impl Iterator<Item = &'a String>,
) -> Result<(), OneError> {
    let mut tx = deps.pool.begin().await.map_err(pg)?;
    let taken = sqlx::query(
        "UPDATE p_accounts.imports
            SET state = 'applying', plan = $3, plan_hash = $4, copy_values = $5,
                idempotency_key = $6, request_hash = $7, claimed_by = $8, updated_at = now()
          WHERE workspace_id = $1 AND id = $2 AND state = 'planned'
         RETURNING id",
    )
    .bind(cx.workspace.to_string())
    .bind(id)
    .bind(doc)
    .bind(hash)
    .bind(copy_values)
    .bind(key)
    .bind(request)
    .bind(cx.principal.account().map(|a| a.to_string()))
    .fetch_optional(&mut *tx)
    .await;
    let taken = match taken {
        Ok(row) => row.is_some(),
        Err(sqlx::Error::Database(db)) if db.code().as_deref() == Some("23505") => {
            return Err(errors::refuse(
                Reason::IdempotencyMismatch,
                "this idempotency key was used for another import: nothing was applied; use another key",
            ));
        }
        Err(e) => return Err(pg(e)),
    };
    if !taken {
        return Err(errors::refuse(
            Reason::ImportState,
            &format!("import {id} was taken by another apply meanwhile"),
        ));
    }
    let names: Vec<&String> = names.collect();
    announce(&mut tx, cx.workspace, "accounts.import_started", id).await?;
    store::audit(
        &mut tx,
        &cx.principal,
        cx.workspace,
        "accounts.imports.apply",
        id,
        json!({ "plan_hash": hash, "copy_values": copy_values, "values": names }),
    )
    .await?;
    tx.commit().await.map_err(pg)
}

/// A refusal's reason: the code at the head of its message (`plan_changed`), or its kind.
pub(crate) fn reason_of(e: &OneError) -> String {
    let inner = match e {
        OneError::Invalid(d)
        | OneError::Conflict(d)
        | OneError::TooMany(d)
        | OneError::NotConfigured(d)
        | OneError::Upstream { message: d, .. } => d.as_str(),
        _ => "",
    };
    let code = inner.split_once(':').map(|(head, _)| head).filter(|head| {
        !head.is_empty()
            && head.len() <= 40
            && head.chars().all(|c| c.is_ascii_lowercase() || c == '_')
    });
    match (code, e) {
        (Some(code), _) => code.to_owned(),
        (None, OneError::NotFound(_)) => "not_found".to_owned(),
        (None, OneError::Forbidden(_)) => "forbidden".to_owned(),
        _ => "refused".to_owned(),
    }
}

/// Gives an import back (`applying` → `planned`) when the create refused: nothing was made, so
/// it may be applied again. The audit row names the refusal's reason, not its text. Whether it
/// gave it back: not when another try recorded the import's flow meanwhile.
async fn give_back(
    deps: &Deps,
    cx: &ActionContext,
    id: &str,
    why: &OneError,
) -> Result<bool, OneError> {
    let reason = reason_of(why);
    let mut tx = deps.pool.begin().await.map_err(pg)?;
    let updated = sqlx::query(
        "UPDATE p_accounts.imports
            SET state = 'planned', idempotency_key = NULL, request_hash = NULL, claimed_by = NULL,
                updated_at = now()
          WHERE workspace_id = $1 AND id = $2 AND state = 'applying' AND flow_id IS NULL",
    )
    .bind(cx.workspace.to_string())
    .bind(id)
    .execute(&mut *tx)
    .await
    .map_err(pg)?
    .rows_affected();
    if updated > 0 {
        announce(&mut tx, cx.workspace, "accounts.import_planned", id).await?;
        store::audit(
            &mut tx,
            &cx.principal,
            cx.workspace,
            "accounts.imports.apply_refused",
            id,
            json!({ "reason": reason }),
        )
        .await?;
    }
    tx.commit().await.map_err(pg)?;
    Ok(updated > 0)
}

/// Records the flow an apply made, with its audit row when it did record it (another try may have
/// recorded it first), then asks the flow whether it ended already (its end may have been announced
/// before the flow was recorded here: the consumer found no import then).
async fn record_flow(
    deps: &Deps,
    cx: &ActionContext,
    id: &str,
    flow: &str,
) -> Result<Import, OneError> {
    let mut tx = deps.pool.begin().await.map_err(pg)?;
    let recorded = sqlx::query(
        "UPDATE p_accounts.imports SET flow_id = $3, updated_at = now()
          WHERE workspace_id = $1 AND id = $2 AND state = 'applying' AND flow_id IS NULL",
    )
    .bind(cx.workspace.to_string())
    .bind(id)
    .bind(flow)
    .execute(&mut *tx)
    .await
    .map_err(pg)?
    .rows_affected();
    if recorded > 0 {
        store::audit(
            &mut tx,
            &cx.principal,
            cx.workspace,
            "accounts.imports.flow",
            id,
            json!({ "flow": flow }),
        )
        .await?;
    }
    tx.commit().await.map_err(pg)?;
    if let Ok(found) = ever_one_plugin_api::actions::invoke(
        &deps.actions,
        &deps.tenancy,
        cx,
        "deploy-flow.get",
        json!({ "flow": flow }),
    )
    .await
        && let Some(status) = found["status"].as_str()
        && matches!(status, "succeeded" | "failed")
    {
        settle(&deps.pool, cx.workspace, flow, status == "succeeded").await?;
    }
    get(&deps.pool, cx.workspace, id)
        .await?
        .ok_or_else(|| OneError::not_found(format!("import `{id}`")))
}

/// Ends the imports `flow` made: `applied` when it succeeded (also after a failure, when the flow
/// was retried), `failed` when it failed while applying; each change once, with its event and
/// audit row.
///
/// # Errors
/// Storage.
pub(crate) async fn settle(
    pool: &sqlx::PgPool,
    workspace: WorkspaceId,
    flow: &str,
    succeeded: bool,
) -> Result<(), OneError> {
    let (state, sql) = if succeeded {
        (
            "applied",
            "UPDATE p_accounts.imports SET state = 'applied', finished_at = now(), updated_at = now()
              WHERE workspace_id = $1 AND flow_id = $2 AND state IN ('applying', 'failed')
             RETURNING id",
        )
    } else {
        (
            "failed",
            "UPDATE p_accounts.imports SET state = 'failed', finished_at = now(), updated_at = now()
              WHERE workspace_id = $1 AND flow_id = $2 AND state = 'applying'
             RETURNING id",
        )
    };
    let mut tx = pool.begin().await.map_err(pg)?;
    let rows = sqlx::query(sql)
        .bind(workspace.to_string())
        .bind(flow)
        .fetch_all(&mut *tx)
        .await
        .map_err(pg)?;
    for row in &rows {
        let id: String = row.try_get("id").map_err(pg)?;
        let kind = if succeeded {
            "accounts.import_applied"
        } else {
            "accounts.import_failed"
        };
        announce(&mut tx, workspace, kind, &id).await?;
        store::audit(
            &mut tx,
            &Principal::System,
            workspace,
            "accounts.imports.finished",
            &id,
            json!({ "flow": flow, "state": state }),
        )
        .await?;
    }
    tx.commit().await.map_err(pg)
}

/// The consumer of the deploy flow's ends (`accounts.imports`): the import the flow made is
/// `applied` or `failed`.
pub(crate) struct FlowEnded(pub(crate) Deps);

#[async_trait]
impl ever_one_plugin_api::EventConsumer for FlowEnded {
    fn name(&self) -> &'static str {
        "accounts.imports"
    }

    fn wants(&self, event_type: &str) -> bool {
        event_type == FLOW_SUCCEEDED || event_type == FLOW_FAILED
    }

    async fn handle(&self, event: &ever_one_core::Event) -> Result<(), OneError> {
        let Some(workspace) = event
            .topic
            .strip_prefix("deploy-flow:")
            .and_then(|ws| ws.parse::<WorkspaceId>().ok())
        else {
            return Ok(());
        };
        let Some(flow) = event.data.get("id").and_then(Value::as_str) else {
            return Ok(());
        };
        settle(
            &self.0.pool,
            workspace,
            flow,
            event.event_type.as_str() == FLOW_SUCCEEDED,
        )
        .await
    }
}

// ── reads ────────────────────────────────────────────────────────────────────────────────────

/// The import `id` of `workspace`.
///
/// # Errors
/// Storage.
pub(crate) async fn get(
    pool: &sqlx::PgPool,
    workspace: WorkspaceId,
    id: &str,
) -> Result<Option<Import>, OneError> {
    let row = sqlx::query(sqlx::AssertSqlSafe(format!(
        "SELECT {COLUMNS} FROM p_accounts.imports WHERE workspace_id = $1 AND id = $2"
    )))
    .bind(workspace.to_string())
    .bind(id)
    .fetch_optional(pool)
    .await
    .map_err(pg)?;
    row.as_ref().map(Import::from_row).transpose().map_err(pg)
}

async fn by_key(
    pool: &sqlx::PgPool,
    workspace: WorkspaceId,
    key: &str,
) -> Result<Option<Import>, OneError> {
    let row = sqlx::query(sqlx::AssertSqlSafe(format!(
        "SELECT {COLUMNS} FROM p_accounts.imports WHERE workspace_id = $1 AND idempotency_key = $2"
    )))
    .bind(workspace.to_string())
    .bind(key)
    .fetch_optional(pool)
    .await
    .map_err(pg)?;
    row.as_ref().map(Import::from_row).transpose().map_err(pg)
}

/// The workspace's imports, newest first, `limit` of them after `cursor` (an import's id).
///
/// # Errors
/// Storage.
pub(crate) async fn list(
    pool: &sqlx::PgPool,
    workspace: WorkspaceId,
    connection: Option<&str>,
    state: Option<&str>,
    cursor: Option<&str>,
    limit: i64,
) -> Result<(Vec<Import>, Option<String>), OneError> {
    let rows = sqlx::query(sqlx::AssertSqlSafe(format!(
        "SELECT {COLUMNS} FROM p_accounts.imports
          WHERE workspace_id = $1
            AND ($2::text IS NULL OR connection_id = $2)
            AND ($3::text IS NULL OR state = $3)
            AND ($4::text IS NULL OR id < $4)
          ORDER BY id DESC LIMIT $5"
    )))
    .bind(workspace.to_string())
    .bind(connection)
    .bind(state)
    .bind(cursor)
    .bind(limit + 1)
    .fetch_all(pool)
    .await
    .map_err(pg)?;
    let mut imports = rows
        .iter()
        .map(Import::from_row)
        .collect::<Result<Vec<_>, _>>()
        .map_err(pg)?;
    let next = if imports.len() > usize::try_from(limit).unwrap_or(usize::MAX) {
        imports.pop();
        imports.last().map(|i| i.id.clone())
    } else {
        None
    };
    Ok((imports, next))
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;
    use std::sync::{Arc, Mutex};

    use async_trait::async_trait;
    use base64::Engine as _;
    use ever_one_core::{AccountId, Authorizer, OneError, Principal, WorkspaceId};
    use ever_one_importer_api::{ImportVariable, Level, MAX_FILE_BYTES};
    use ever_one_plugin_api::{Action, ActionContext, ActionRegistry};
    use ever_one_secrets_api::SecretValue;
    use serde_json::{Value, json};

    use super::{
        FileInput, Overrides, Refusal, create_input, created_flow, decode, plan_hash, preview,
        request_hash, values_for, variables_view,
    };

    /// Lets every permission through: the preview's own logic is what these tests read.
    struct AllowAll;

    #[async_trait]
    impl Authorizer for AllowAll {
        async fn authorize(
            &self,
            _principal: &Principal,
            _workspace: WorkspaceId,
            _permission: &str,
        ) -> ever_one_core::Result<()> {
            Ok(())
        }
    }

    /// A stand-in `deploy-flow.plan`: records its input, answers a plan (or refuses).
    struct StandIn {
        seen: Arc<Mutex<Vec<Value>>>,
        refuse: bool,
    }

    #[async_trait]
    impl Action for StandIn {
        fn name(&self) -> &'static str {
            super::PLAN
        }
        fn description(&self) -> &'static str {
            "stand-in"
        }
        fn input_schema(&self) -> Value {
            json!({ "type": "object" })
        }
        fn permission(&self) -> &'static str {
            "deploy-flow:read"
        }
        async fn run(&self, _cx: &ActionContext, input: Value) -> Result<Value, OneError> {
            self.seen.lock().unwrap().push(input);
            if self.refuse {
                return Err(OneError::invalid("the repository cannot be read"));
            }
            Ok(json!({ "flow": "dfl_x", "plan_hash": "d".repeat(64), "blocked": false }))
        }
    }

    fn cx() -> ActionContext {
        ActionContext {
            principal: Principal::Assistant {
                on_behalf_of: AccountId::new(),
                team_sso: false,
            },
            workspace: WorkspaceId::new(),
        }
    }

    fn flow_input() -> Value {
        json!({ "repository": "fake:fake-org/shop", "ref": "main", "project": "shop",
                "variables": { "DATABASE_URL": "given" }, "domain": "generated" })
    }

    /// Without `deploy-flow.plan` the plan lists
    /// `deploy_flow.unavailable` and has no deploy plan; with the recording stand-in the deploy
    /// plan is there (control), made from exactly the flow input; a refusing one is a warning.
    #[tokio::test]
    async fn the_deploy_preview_is_there_only_when_the_flow_is() {
        let without = ActionRegistry::new();
        let (deploy, note) = preview(&without, &AllowAll, &cx(), &flow_input()).await;
        assert_eq!(deploy, None);
        let note = note.unwrap();
        assert_eq!(
            (note.code.as_str(), note.level),
            ("deploy_flow.unavailable", Level::Info)
        );

        let seen = Arc::new(Mutex::new(Vec::new()));
        let with = ActionRegistry::new();
        with.register([Arc::new(StandIn {
            seen: seen.clone(),
            refuse: false,
        }) as Arc<dyn Action>]);
        let (deploy, note) = preview(&with, &AllowAll, &cx(), &flow_input()).await;
        assert_eq!(note, None, "control: no finding with the flow");
        assert_eq!(deploy.unwrap()["plan_hash"], "d".repeat(64));
        assert_eq!(*seen.lock().unwrap(), vec![flow_input()]);

        let refusing = ActionRegistry::new();
        refusing.register([Arc::new(StandIn {
            seen: Arc::new(Mutex::new(Vec::new())),
            refuse: true,
        }) as Arc<dyn Action>]);
        let (deploy, note) = preview(&refusing, &AllowAll, &cx(), &flow_input()).await;
        let note = note.unwrap();
        assert_eq!(deploy, None);
        assert_eq!(
            (note.code.as_str(), note.level),
            ("deploy_flow.plan_failed", Level::Warning)
        );
        assert!(note.fix.contains("cannot be read"), "{}", note.fix);
    }

    /// A create's answer without a flow (or with an empty one) is an
    /// error, never an empty flow id.
    #[test]
    fn a_create_answer_without_a_flow_is_an_error() {
        assert_eq!(
            created_flow(&json!({ "flow": "dfl_1", "status": "running" })).unwrap(),
            "dfl_1"
        );
        for answer in [
            json!({ "status": "running" }),
            json!({ "flow": "" }),
            json!({ "flow": 7 }),
        ] {
            assert!(
                matches!(created_flow(&answer), Err(OneError::Internal(_))),
                "{answer}"
            );
        }
    }

    #[test]
    fn the_hash_covers_the_flow_input_and_the_deploy_plans_hash_only() {
        let deploy = json!({ "plan_hash": "a".repeat(64), "findings": [{ "fix": "x" }] });
        let base = plan_hash(&flow_input(), Some(&deploy));
        // Key order does not matter; the deploy plan's texts do not either.
        let reordered: Value = serde_json::from_str(
            r#"{ "domain": "generated", "variables": { "DATABASE_URL": "given" },
                 "project": "shop", "ref": "main", "repository": "fake:fake-org/shop" }"#,
        )
        .unwrap();
        let reworded = json!({ "plan_hash": "a".repeat(64), "findings": [{ "fix": "y" }] });
        assert_eq!(plan_hash(&reordered, Some(&reworded)), base);
        // Another ref, another deploy plan, or none: another hash.
        let mut moved = flow_input();
        moved["ref"] = json!("release");
        assert_ne!(plan_hash(&moved, Some(&deploy)), base);
        assert_ne!(
            plan_hash(&flow_input(), Some(&json!({ "plan_hash": "b".repeat(64) }))),
            base
        );
        assert_ne!(plan_hash(&flow_input(), None), base);
        assert_eq!(base.len(), 64);
    }

    #[test]
    fn overrides_land_under_the_deploy_flows_own_names() {
        let mut input = flow_input();
        Overrides {
            project: Some("shop-2".into()),
            environment: Some("staging".into()),
            resource: Some("web".into()),
            target: Some("tgt_1".into()),
            reference: Some("release".into()),
        }
        .apply(&mut input);
        assert_eq!(input["project"], "shop-2");
        assert_eq!(input["environment"], "staging");
        assert_eq!(input["name"], "web");
        assert_eq!(input["target"], "tgt_1");
        assert_eq!(input["ref"], "release");
        // Control: no override leaves the importer's answer as it was.
        let mut same = flow_input();
        Overrides::default().apply(&mut same);
        assert_eq!(same, flow_input());
    }

    fn variable(name: &str, default: Option<&str>) -> ImportVariable {
        ImportVariable {
            name: name.into(),
            secret_like: default.is_none(),
            default: default.map(str::to_owned),
        }
    }

    #[test]
    fn a_value_is_given_then_copied_then_the_sources_default() {
        let variables = [
            variable("A", Some("default-a")),
            variable("B", Some("default-b")),
            variable("C", Some("default-c")),
            variable("D", None),
        ];
        let given = BTreeMap::from([("A".to_owned(), "given-a".to_owned())]);
        let copied = BTreeMap::from([
            ("A".to_owned(), SecretValue::new("copied-a")),
            ("B".to_owned(), SecretValue::new("copied-b")),
            // A copied value for a name the plan does not set goes nowhere.
            ("Z".to_owned(), SecretValue::new("copied-z")),
        ]);
        let (values, missing) = values_for(&variables, &given, &copied).unwrap();
        let exposed: BTreeMap<&str, &str> = values
            .iter()
            .map(|(k, v)| (k.as_str(), v.expose()))
            .collect();
        assert_eq!(
            exposed,
            BTreeMap::from([("A", "given-a"), ("B", "copied-b"), ("C", "default-c")])
        );
        assert_eq!(missing, vec!["D".to_owned()]);

        // A given value for a name the plan does not set is refused by name, never by value.
        let stray = BTreeMap::from([("NOPE".to_owned(), "stray-value-1".to_owned())]);
        let e = values_for(&variables, &stray, &BTreeMap::new()).unwrap_err();
        assert!(e.to_string().contains("NOPE"), "{e}");
        assert!(!e.to_string().contains("stray-value-1"), "{e}");
        // A key that is not a variable name is refused without being echoed.
        let odd = BTreeMap::from([("not a name: hunter2".to_owned(), "x".to_owned())]);
        let e = values_for(&variables, &odd, &BTreeMap::new()).unwrap_err();
        assert!(!e.to_string().contains("hunter2"), "{e}");
    }

    /// `deploy-flow.create` takes a value for exactly the names its plan gives one: the
    /// importer's (with their defaults), and one the flow detected besides; an importer variable
    /// the flow does not give is not asked for.
    #[test]
    fn the_create_gets_values_for_exactly_the_names_the_deploy_plan_gives() {
        let importer = [variable("A", Some("default-a")), variable("B", None)];
        let deploy = json!({ "operations": [
            { "op": "set_variable", "subject": "A", "input": { "value": "${given}" } },
            { "op": "set_variable", "subject": "X", "input": { "value": "${given}" } },
            { "op": "set_variable", "subject": "G", "input": { "value": "${generated}" } },
            { "op": "create_resource", "subject": "web", "input": {} }
        ] });
        let wanted = super::flow_variables(&importer, Some(&deploy));
        assert_eq!(
            wanted,
            vec![
                variable("A", Some("default-a")),
                ImportVariable {
                    name: "X".into(),
                    secret_like: true,
                    default: None
                }
            ]
        );
        // Control: without a deploy plan, the importer's own.
        assert_eq!(super::flow_variables(&importer, None), importer.to_vec());
    }

    #[test]
    fn the_request_hash_reads_names_never_values() {
        let names = |n: &[&str]| n.iter().map(|s| (*s).to_owned()).collect::<Vec<String>>();
        let a = request_hash("aim_1", "h", names(&["A", "B"]).iter(), false, None);
        // Other values under the same names: the same request (the values are not read).
        assert_eq!(
            request_hash("aim_1", "h", names(&["B", "A"]).iter(), false, None),
            a
        );
        assert_ne!(
            request_hash("aim_1", "h", names(&["A"]).iter(), false, None),
            a
        );
        assert_ne!(
            request_hash("aim_1", "h", names(&["A", "B"]).iter(), true, None),
            a
        );
        assert_ne!(
            request_hash("aim_1", "h2", names(&["A", "B"]).iter(), false, None),
            a
        );
        assert_ne!(
            request_hash("aim_1", "h", names(&["A", "B"]).iter(), false, Some("d")),
            a
        );
    }

    /// Without a database: the create gets exactly the flow input, the
    /// deploy plan's hash, the values and the import's id as its key.
    #[test]
    fn the_create_gets_the_flow_input_the_values_and_the_imports_key() {
        let values = BTreeMap::from([("DATABASE_URL".to_owned(), SecretValue::new("v-1"))]);
        let input = create_input(&flow_input(), &"d".repeat(64), values, "aim_1");
        let mut want = flow_input();
        want["plan_hash"] = json!("d".repeat(64));
        want["values"] = json!({ "DATABASE_URL": "v-1" });
        want["idempotency_key"] = json!("aim_1");
        assert_eq!(input, want);
        // Without values, no `values` member.
        let bare = create_input(&flow_input(), "h", BTreeMap::new(), "aim_1");
        assert!(bare.get("values").is_none(), "{bare}");
    }

    #[test]
    fn a_file_is_base64_and_at_most_one_mebibyte() {
        let encode = |b: &[u8]| base64::engine::general_purpose::STANDARD.encode(b);
        assert_eq!(decode(&encode(b"{}")).unwrap(), b"{}".to_vec());
        assert_eq!(
            decode(&encode(&vec![b' '; MAX_FILE_BYTES])).unwrap().len(),
            MAX_FILE_BYTES,
            "control: 1 MiB is taken"
        );
        let large = decode(&encode(&vec![b' '; MAX_FILE_BYTES + 1])).unwrap_err();
        assert!(large.to_string().contains("1 MiB"), "{large}");
        assert!(decode("not base64 !").is_err());
        // `Debug` never shows the content.
        let file = FileInput {
            name: "fake-platform.json".into(),
            content_base64: encode(b"content-sentinel-9"),
        };
        let shown = format!("{file:?}");
        assert!(shown.contains("fake-platform.json"), "{shown}");
        assert!(!shown.contains(&file.content_base64), "{shown}");
    }

    #[test]
    fn a_plan_shows_whether_a_variable_has_a_default_never_the_default() {
        let view = variables_view(&[variable("SITE", Some("https://site-sentinel.test"))]);
        assert_eq!(
            view,
            json!([{ "name": "SITE", "secret_like": false, "has_default": true }])
        );
        assert!(!view.to_string().contains("site-sentinel"));
    }

    #[test]
    fn a_blocked_apply_names_codes_and_subjects() {
        let e = Refusal::Blocked(json!({ "findings": [
            { "code": "variable.value_needed", "subject": "DATABASE_URL", "level": "blocker" }
        ] }))
        .into_error();
        assert_eq!(super::reason_of(&e), "plan_blocked");
        let text = e.to_string();
        assert!(
            text.contains("variable.value_needed (DATABASE_URL)"),
            "{text}"
        );
        let changed = Refusal::PlanChanged(json!({ "plan_hash": "n".repeat(64) })).into_error();
        assert_eq!(super::reason_of(&changed), "plan_changed");
        assert!(changed.to_string().contains(&"n".repeat(64)));
        // An error without a reason at its head is named by its kind.
        assert_eq!(
            super::reason_of(&OneError::forbidden("no: not yours")),
            "forbidden"
        );
    }
}
