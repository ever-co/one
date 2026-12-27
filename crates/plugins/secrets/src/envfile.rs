//! `.env` import and export (spec 030 / H09 decisions 24, 25).
//!
//! **Import** reads a `.env` text ([`crate::dotenv`]) into the variables of one place. Without
//! `apply` it is a dry run: it says what each entry would do (`create`, `update`, `unchanged`,
//! `conflict`, `skip`) and changes nothing. With `apply`, an import that still has a conflict or
//! a line it cannot read is refused whole; otherwise each entry is set like
//! [`crate::ops::set`] sets it (its own audit entry and `variables.changed`). No answer of
//! either repeats a value.
//!
//! **Export** writes what a resource receives as `.env` text or JSON: names, sources and plain
//! values. Secret values are left out here, as on every action (R80); the one way to take them
//! out is the browser-only route of decision 25 ([`export_with_secrets`]), which needs
//! `secrets:manage` and is audited.

use std::collections::{BTreeMap, BTreeSet};

use ever_one_core::{Authorizer as _, OneError, PendingEvent};
use ever_one_db::OutboxWriter;
use ever_one_secrets_api::config::{Phase, ResolveRequest, ResolvedConfig, Scope, VariableKind};
use ever_one_secrets_api::{MAX_VALUE_BYTES, config, looks};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sqlx::Row as _;

use crate::Deps;
use crate::dotenv;
use crate::ops::{self, Actor, PlaceInput, SetInput};
use crate::vars::{self, Place, pg};

/// The most entries one import may hold.
pub(crate) const MAX_IMPORT_ENTRIES: usize = 500;

/// A `.env` text to import at a place.
#[derive(Debug, Clone, Default, Deserialize)]
pub(crate) struct ImportInput {
    #[serde(flatten)]
    pub(crate) place: PlaceInput,
    pub(crate) text: String,
    /// Makes the changes; without it the import is a dry run.
    #[serde(default)]
    pub(crate) apply: bool,
    /// Replaces `${VAR}` and `$VAR` with earlier entries of the same text.
    #[serde(default)]
    pub(crate) expand: bool,
    /// Names imported as secrets whatever they look like.
    #[serde(default)]
    pub(crate) secret: Vec<String>,
    /// Names imported as plain values whatever they look like.
    #[serde(default)]
    pub(crate) plain: Vec<String>,
    /// Names left out.
    #[serde(default)]
    pub(crate) skip: Vec<String>,
}

/// What an import does with one entry.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub(crate) enum Step {
    Create,
    Update,
    Unchanged,
    Conflict,
    Skip,
    /// Applying it was refused (the reason says why); the entries before and after it stand.
    Failed,
}

/// One entry of an import, never with its value.
#[derive(Debug, Clone, Serialize)]
pub(crate) struct Planned {
    pub(crate) name: String,
    /// The line the entry starts on.
    pub(crate) line: usize,
    pub(crate) action: Step,
    /// What the variable is, or would be: `plain`, `secret` or `reference`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) kind: Option<VariableKind>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) reason: Option<String>,
    /// The variable's id, once it exists.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) id: Option<String>,
}

/// A line that is not an entry.
#[derive(Debug, Clone, Serialize)]
pub(crate) struct BadLine {
    pub(crate) line: usize,
    pub(crate) message: String,
}

/// What an import did, or would do.
#[derive(Debug, Serialize)]
pub(crate) struct ImportOutcome {
    /// Whether anything was changed (`false` for a dry run).
    pub(crate) applied: bool,
    /// How many entries each action has.
    pub(crate) summary: BTreeMap<&'static str, usize>,
    pub(crate) entries: Vec<Planned>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub(crate) errors: Vec<BadLine>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub(crate) warnings: Vec<String>,
}

const fn word(step: Step) -> &'static str {
    match step {
        Step::Create => "create",
        Step::Update => "update",
        Step::Unchanged => "unchanged",
        Step::Conflict => "conflict",
        Step::Skip => "skip",
        Step::Failed => "failed",
    }
}

/// The names that are secrets in the scopes above `place` (the scope each is a secret of).
async fn secret_above(
    deps: &Deps,
    actor: &Actor,
    place: &Place,
    names: &[String],
) -> Result<BTreeMap<String, Scope>, OneError> {
    if place.scope == Scope::Workspace || names.is_empty() {
        return Ok(BTreeMap::new());
    }
    let rows = sqlx::query(
        "SELECT name, scope, kind, file FROM p_secrets.variables
          WHERE workspace_id = $1 AND deleted_at IS NULL AND name = ANY($2)
            AND (scope = 'workspace'
              OR (scope = 'project' AND $5 <> 'project' AND project_id = $3)
              OR (scope = 'environment' AND $5 = 'resource' AND environment_id = $4))",
    )
    .bind(actor.workspace.to_string())
    .bind(names)
    .bind(&place.project_id)
    .bind(&place.environment_id)
    .bind(place.scope.as_str())
    .fetch_all(&deps.pool)
    .await
    .map_err(pg)?;
    let mut out = BTreeMap::new();
    for r in &rows {
        let kind: String = r.try_get("kind").map_err(pg)?;
        let file: Option<Value> = r.try_get("file").map_err(pg)?;
        let secret = match VariableKind::parse(&kind) {
            Some(VariableKind::Secret | VariableKind::Generated | VariableKind::External) => true,
            Some(VariableKind::File) => file
                .as_ref()
                .and_then(|f| f.get("secret"))
                .and_then(Value::as_bool)
                .unwrap_or(false),
            _ => false,
        };
        let scope: String = r.try_get("scope").map_err(pg)?;
        if secret && let Some(scope) = Scope::parse(&scope) {
            out.insert(r.try_get::<String, _>("name").map_err(pg)?, scope);
        }
    }
    Ok(out)
}

/// What an entry is, or would be, as a variable that is not a secret.
fn open_kind(value: &str, literal: bool) -> VariableKind {
    if !literal && value.contains("${{") {
        VariableKind::Reference
    } else {
        VariableKind::Plain
    }
}

/// Imports a `.env` text (see the module's note).
#[allow(
    clippy::too_many_lines,
    reason = "the plan and its application read best as one pass over the entries"
)]
pub(crate) async fn import(
    deps: &Deps,
    actor: &Actor,
    input: ImportInput,
) -> Result<ImportOutcome, OneError> {
    let as_secret: BTreeSet<&str> = input.secret.iter().map(String::as_str).collect();
    let as_plain: BTreeSet<&str> = input.plain.iter().map(String::as_str).collect();
    let skipped: BTreeSet<&str> = input.skip.iter().map(String::as_str).collect();
    if let Some(both) = as_secret.intersection(&as_plain).next() {
        return Err(OneError::invalid(format!(
            "`{both}` is named in both `secret` and `plain`"
        )));
    }
    let place = ops::place(deps, actor, &input.place).await?;
    let parsed = dotenv::parse(&input.text, input.expand);
    if parsed.entries.len() > MAX_IMPORT_ENTRIES {
        return Err(OneError::invalid(format!(
            "too-many-entries: an import holds at most {MAX_IMPORT_ENTRIES} entries"
        )));
    }
    // A later entry of one name replaces an earlier one, as a shell reading the file would.
    let mut warnings = Vec::new();
    let mut last: BTreeMap<&str, usize> = BTreeMap::new();
    for (at, entry) in parsed.entries.iter().enumerate() {
        if let Some(before) = last.insert(entry.name.as_str(), at) {
            warnings.push(format!(
                "`{}` is set on line {} and again on line {}: the last one is used",
                entry.name, parsed.entries[before].line, entry.line
            ));
        }
    }
    let entries: Vec<&dotenv::Entry> = parsed
        .entries
        .iter()
        .enumerate()
        .filter(|(at, e)| last.get(e.name.as_str()) == Some(at))
        .map(|(_, e)| e)
        .collect();

    let existing: BTreeMap<String, vars::Variable> = {
        let mut conn = deps.pool.acquire().await.map_err(pg)?;
        vars::at_place(&mut conn, actor.workspace, &place)
            .await?
            .into_iter()
            .map(|v| (v.name.clone(), v))
            .collect()
    };
    let new_names: Vec<String> = entries
        .iter()
        .filter(|e| !existing.contains_key(&e.name))
        .map(|e| e.name.clone())
        .collect();
    let above = secret_above(deps, actor, &place, &new_names).await?;

    let mut plan: Vec<Planned> = Vec::with_capacity(entries.len());
    for entry in &entries {
        let name = entry.name.as_str();
        let mut planned = Planned {
            name: entry.name.clone(),
            line: entry.line,
            action: Step::Create,
            kind: None,
            reason: None,
            id: None,
        };
        let conflict = |mut p: Planned, why: String| {
            p.action = Step::Conflict;
            p.reason = Some(why);
            p
        };
        if skipped.contains(name) {
            planned.action = Step::Skip;
            plan.push(planned);
            continue;
        }
        if entry.value.len() > MAX_VALUE_BYTES {
            plan.push(conflict(
                planned,
                format!("the value is larger than {} KiB", MAX_VALUE_BYTES / 1024),
            ));
            continue;
        }
        let looks_secret = looks::secret_name(name) || looks::secret_value(&entry.value).is_some();
        if let Some(v) = existing.get(name) {
            planned.id = Some(v.id.clone());
            match v.kind {
                VariableKind::Secret => {
                    planned.kind = Some(VariableKind::Secret);
                    if as_plain.contains(name) {
                        plan.push(conflict(
                            planned,
                            "it is a secret here: unset it before making it a plain value".into(),
                        ));
                        continue;
                    }
                    // A secret is write-only: whether the value differs is not said.
                    planned.action = Step::Update;
                }
                VariableKind::Plain | VariableKind::Reference => {
                    if as_secret.contains(name) {
                        planned.kind = Some(VariableKind::Secret);
                        planned.action = Step::Update;
                    } else {
                        let kind = open_kind(&entry.value, v.literal);
                        planned.kind = Some(kind);
                        let same = kind == v.kind
                            && v.plain_value(&deps.sealer)?.as_deref()
                                == Some(entry.value.as_str());
                        planned.action = if same { Step::Unchanged } else { Step::Update };
                    }
                }
                VariableKind::Generated | VariableKind::File | VariableKind::External => {
                    planned.kind = Some(v.kind);
                    let what = match v.kind {
                        VariableKind::Generated => "a generated value",
                        VariableKind::File => "a file",
                        _ => "a key of a secret manager",
                    };
                    plan.push(conflict(
                        planned,
                        format!("it is {what} here: an import does not replace it"),
                    ));
                    continue;
                }
            }
        } else if as_secret.contains(name) || (looks_secret && !as_plain.contains(name)) {
            planned.kind = Some(VariableKind::Secret);
        } else if let Some(scope) = above.get(name) {
            planned.kind = Some(open_kind(&entry.value, false));
            plan.push(conflict(
                planned,
                format!(
                    "it is a secret of the {}: a plain value here would take its place \
                     (name it in `secret`, or in `skip`)",
                    scope.as_str()
                ),
            ));
            continue;
        } else {
            planned.kind = Some(open_kind(&entry.value, false));
        }
        plan.push(planned);
    }
    let errors: Vec<BadLine> = parsed
        .errors
        .iter()
        .map(|e| BadLine {
            line: e.line,
            message: e.message.clone(),
        })
        .collect();

    let mut applied = false;
    if input.apply {
        let blocked: Vec<String> = errors
            .iter()
            .map(|e| format!("line {}: {}", e.line, e.message))
            .chain(
                plan.iter()
                    .filter(|p| p.action == Step::Conflict)
                    .map(|p| format!("{}: {}", p.name, p.reason.clone().unwrap_or_default())),
            )
            .collect();
        if !blocked.is_empty() {
            let shown: Vec<&str> = blocked.iter().take(5).map(String::as_str).collect();
            return Err(OneError::Conflict(format!(
                "import-conflicts: nothing was imported; {} of the text's entries cannot be ({}{}). \
                 Run it without `apply` for the whole list",
                blocked.len(),
                shown.join("; "),
                if blocked.len() > shown.len() {
                    "; …"
                } else {
                    ""
                }
            )));
        }
        for (planned, entry) in plan.iter_mut().zip(&entries) {
            if !matches!(planned.action, Step::Create | Step::Update) {
                continue;
            }
            let existed = planned.action == Step::Update;
            let secret = planned.kind == Some(VariableKind::Secret);
            let set = ops::set(
                deps,
                actor,
                SetInput {
                    place: input.place.clone(),
                    name: entry.name.clone(),
                    // An existing variable keeps its kind unless the import makes it a secret.
                    kind: (secret || !existed).then_some(planned.kind).flatten(),
                    value: Some(entry.value.clone()),
                    multiline: entry.multiline.then_some(true),
                    replace: secret && existed,
                    ..SetInput::default()
                },
            )
            .await;
            match set {
                Ok(outcome) => {
                    planned.id = Some(outcome.variable.id);
                    warnings.extend(
                        outcome
                            .warnings
                            .into_iter()
                            .map(|w| format!("{}: {w}", entry.name)),
                    );
                }
                Err(e) => {
                    planned.action = Step::Failed;
                    planned.reason = Some(e.to_string());
                }
            }
        }
        applied = true;
    }
    let mut summary: BTreeMap<&'static str, usize> = BTreeMap::new();
    for planned in &plan {
        *summary.entry(word(planned.action)).or_default() += 1;
    }
    Ok(ImportOutcome {
        applied,
        summary,
        entries: plan,
        errors,
        warnings,
    })
}

/// A resource's configuration to export.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct ExportInput {
    pub(crate) resource: String,
    /// `env` (the default) or `json`.
    #[serde(default)]
    pub(crate) format: Option<String>,
    #[serde(default)]
    pub(crate) phase: Option<String>,
}

/// Which text an export is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Format {
    Env,
    Json,
}

fn format_of(word: Option<&str>) -> Result<Format, OneError> {
    match word {
        None | Some("env") => Ok(Format::Env),
        Some("json") => Ok(Format::Json),
        Some(other) => Err(OneError::invalid(format!(
            "`format` is `env` or `json`, not `{other}`"
        ))),
    }
}

fn phase_of(word: Option<&str>) -> Result<Phase, OneError> {
    match word {
        None | Some("runtime") => Ok(Phase::Runtime),
        Some("build") => Ok(Phase::Build),
        Some(other) => Err(OneError::invalid(format!(
            "`phase` is `runtime` or `build`, not `{other}`"
        ))),
    }
}

async fn resolved(
    deps: &Deps,
    actor: &Actor,
    resource: &str,
    phase: Phase,
) -> Result<ResolvedConfig, OneError> {
    deps.config
        .resolve(&ResolveRequest {
            workspace: actor.workspace,
            resource_id: resource.to_owned(),
            phase,
            process: None,
            principal: Some(actor.principal.clone()),
            release: config::ReleaseContext::default(),
        })
        .await
}

/// The export of `config`: `secrets` holds the secret values to write, when they were asked for.
fn written(
    resource: &str,
    phase: Phase,
    format: Format,
    config: &ResolvedConfig,
    secrets: Option<&BTreeMap<String, String>>,
) -> Value {
    let mut out = json!({
        "resource_id": resource,
        "phase": phase,
        "format": if format == Format::Env { "env" } else { "json" },
        "secrets": secrets.is_some(),
    });
    let value_of = |v: &config::ResolvedVar| -> Option<String> {
        if v.is_secret() {
            secrets.and_then(|s| s.get(&v.name).cloned())
        } else {
            Some(v.value.clone().unwrap_or_default())
        }
    };
    match format {
        Format::Json => {
            let variables: Vec<Value> = config
                .env
                .iter()
                .map(|v| {
                    let mut row =
                        json!({ "name": v.name, "secret": v.is_secret(), "source": v.source });
                    if let Some(value) = value_of(v) {
                        row["value"] = Value::String(value);
                    }
                    row
                })
                .collect();
            out["variables"] = Value::Array(variables);
        }
        Format::Env => {
            let mut text = String::new();
            for v in &config.env {
                if let Some(value) = value_of(v) {
                    text.push_str(&v.name);
                    text.push('=');
                    text.push_str(&dotenv::quote(&value));
                } else {
                    text.push_str("# ");
                    text.push_str(&v.name);
                    text.push_str(" is a secret (not exported)");
                }
                text.push('\n');
            }
            out["text"] = Value::String(text);
        }
    }
    if !config.files.is_empty() {
        // Files are mounted, not injected: an export names them and nothing more.
        out["files"] = config
            .files
            .iter()
            .map(|f| json!({ "name": f.name, "mount_path": f.mount_path }))
            .collect();
    }
    out
}

/// What a resource receives, as `.env` text or JSON: names, sources and plain values. A secret's
/// value is never part of it.
pub(crate) async fn export(
    deps: &Deps,
    actor: &Actor,
    input: &ExportInput,
) -> Result<Value, OneError> {
    let format = format_of(input.format.as_deref())?;
    let phase = phase_of(input.phase.as_deref())?;
    let config = resolved(deps, actor, &input.resource, phase).await?;
    Ok(written(&input.resource, phase, format, &config, None))
}

/// Decision 25, R81: the same export with the secret values, for a browser session with
/// `secrets:manage` (never a key, a tool or the assistant), audited as `secrets.exported`.
pub(crate) async fn export_with_secrets(
    deps: &Deps,
    actor: &Actor,
    input: &ExportInput,
) -> Result<Value, OneError> {
    if !actor.principal.is_browser() {
        return Err(OneError::Forbidden(
            "exporting secret values needs a browser session".into(),
        ));
    }
    deps.tenancy
        .authorize(&actor.principal, actor.workspace, "secrets:manage")
        .await?;
    let format = format_of(input.format.as_deref())?;
    let phase = phase_of(input.phase.as_deref())?;
    let config = resolved(deps, actor, &input.resource, phase).await?;
    let mut secrets = BTreeMap::new();
    for v in config.env.iter().filter(|v| v.is_secret()) {
        let value = deps.config.materialize(actor.workspace, &v.secret).await?;
        secrets.insert(v.name.clone(), value.expose().to_owned());
    }
    // Recorded before anything is handed out: an export nobody can find in the audit log is the
    // failure to avoid.
    let data = json!({ "resource_id": input.resource, "count": secrets.len(),
                       "phase": phase });
    let mut tx = deps.pool.begin().await.map_err(pg)?;
    ever_one_audit::record(
        &mut tx,
        &ever_one_audit::Entry::new(&actor.principal, "secrets.exported")
            .in_workspace(actor.workspace)
            .target(input.resource.clone())
            .data(data.clone()),
    )
    .await
    .map_err(OneError::from)?;
    OutboxWriter::append(
        &mut tx,
        &PendingEvent::new(
            format!("secrets:{}", actor.workspace),
            "secrets.exported",
            data,
        ),
    )
    .await
    .map_err(OneError::from)?;
    tx.commit().await.map_err(pg)?;
    Ok(written(
        &input.resource,
        phase,
        format,
        &config,
        Some(&secrets),
    ))
}
