//! Variable operations (spec 030 / H09 decisions 3–7, 18, 21, 26): what every surface does,
//! once. Each write is one transaction holding the row, its audit entry (names, scope, kind;
//! never a value) and the `variables.changed` event; a secret's value goes to its backend first,
//! at the variable's own slot, so a row is never visible without its value.

use ever_one_core::{Authorizer as _, OneError, PendingEvent, Principal, WorkspaceId};
use ever_one_db::OutboxWriter;
use ever_one_resources_api::ids;
use ever_one_secrets_api::config::{
    self, MAX_VARIABLES_PER_SCOPE, Phase, ResolveRequest, ResolvedConfig, Scope, VariableKind,
    VariablePhase,
};
use ever_one_secrets_api::redact::Redactor;
use ever_one_secrets_api::{
    MAX_VALUE_BYTES, SLOT_ENVIRONMENT, SecretTarget, SecretValue, SecretsError, looks,
    valid_environment, valid_variable_name,
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sqlx::PgConnection;

use crate::files::FileSpec;
use crate::generate::{Generator, SiblingKind};
use crate::rotate;
use crate::vars::{self, Place, Settings, Variable, pg};
use crate::{DEFAULT_BACKEND_FOR_WORKSPACE, Deps, effective};

/// The id prefix of variables.
pub(crate) const VARIABLE: &str = "var";

/// Who acts, and where.
#[derive(Debug, Clone)]
pub(crate) struct Actor {
    pub(crate) principal: Principal,
    pub(crate) workspace: WorkspaceId,
}

impl Actor {
    pub(crate) fn account(&self) -> Option<String> {
        self.principal.account().map(|a| a.to_string())
    }
}

/// Which place an input names: exactly one of `workspace`, `project`, `environment`, `resource`.
#[derive(Debug, Clone, Default, Deserialize)]
pub(crate) struct PlaceInput {
    #[serde(default)]
    pub(crate) workspace: bool,
    #[serde(default)]
    pub(crate) project: Option<String>,
    #[serde(default)]
    pub(crate) environment: Option<String>,
    #[serde(default)]
    pub(crate) resource: Option<String>,
    /// Narrows a workspace or project variable to one environment name.
    #[serde(default)]
    pub(crate) environment_name: Option<String>,
}

/// The place an input names, checked against the workspace.
pub(crate) async fn place(
    deps: &Deps,
    actor: &Actor,
    input: &PlaceInput,
) -> Result<Place, OneError> {
    let named = usize::from(input.workspace)
        + usize::from(input.project.is_some())
        + usize::from(input.environment.is_some())
        + usize::from(input.resource.is_some());
    if named != 1 {
        return Err(OneError::invalid(
            "name exactly one of `workspace`, `project`, `environment`, `resource`",
        ));
    }
    if let Some(name) = &input.environment_name
        && !valid_environment(name)
    {
        return Err(OneError::invalid(
            "`environment_name` is not an environment name",
        ));
    }
    let narrowed = input.environment_name.clone();
    if narrowed.is_some() && (input.environment.is_some() || input.resource.is_some()) {
        return Err(OneError::invalid(
            "`environment_name` narrows workspace and project variables only",
        ));
    }
    if input.workspace {
        return Ok(Place {
            scope: Scope::Workspace,
            project_id: None,
            environment_id: None,
            environment_name: narrowed,
            resource_id: None,
        });
    }
    if let Some(slug) = &input.project {
        let project = deps.projects.resolve(actor.workspace, slug).await?;
        return Ok(Place {
            scope: Scope::Project,
            project_id: Some(project.id),
            environment_id: None,
            environment_name: narrowed,
            resource_id: None,
        });
    }
    if let Some(id) = &input.environment {
        let env = deps
            .catalog
            .environment(actor.workspace, id)
            .await?
            .ok_or_else(|| OneError::not_found("no such environment"))?;
        return Ok(Place {
            scope: Scope::Environment,
            project_id: Some(env.project_id),
            environment_id: Some(env.id),
            environment_name: None,
            resource_id: None,
        });
    }
    let id = input.resource.as_deref().unwrap_or_default();
    let resource = deps
        .catalog
        .resource(actor.workspace, id)
        .await?
        .ok_or_else(|| OneError::not_found("no such resource"))?;
    Ok(Place {
        scope: Scope::Resource,
        project_id: Some(resource.project_id),
        environment_id: Some(resource.environment_id),
        environment_name: None,
        resource_id: Some(resource.id),
    })
}

/// A variable as every surface shows it: never a secret value (R80).
#[derive(Debug, Clone, Serialize)]
#[allow(
    clippy::struct_excessive_bools,
    reason = "the flags are the variable's own (decision 7)"
)]
pub(crate) struct View {
    pub(crate) id: String,
    pub(crate) scope: Scope,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) project_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) environment_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) environment_name: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) resource_id: Option<String>,
    pub(crate) name: String,
    pub(crate) kind: VariableKind,
    /// Whether the value is secret by kind (shown as `<set>`).
    pub(crate) secret: bool,
    /// The value of a plain or reference variable.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) value: Option<String>,
    /// Why a plain value looks like a secret ("make secret", decision 26).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) looks_secret: Option<&'static str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) backend: Option<String>,
    /// The version a secret's value has in its backend (what a release pins).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) value_version: Option<String>,
    /// Said of a secret, generated or secret-file variable whose backend gave its value no
    /// version ([`REPLACED_VALUE_NOT_HIDDEN`]; spec 082 / H61).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) replaced_value_not_hidden: Option<&'static str>,
    /// An external variable's key: `{binding, path, key}`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) external: Option<Value>,
    /// A generated variable's generator (never its value); on a sibling, whose it is.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) generator: Option<Value>,
    /// A file variable's mount.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) file: Option<Value>,
    pub(crate) phase: VariablePhase,
    pub(crate) inherit: bool,
    pub(crate) multiline: bool,
    pub(crate) literal: bool,
    pub(crate) required: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) description: Option<String>,
    pub(crate) position: i32,
    pub(crate) version: i64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) updated_by: Option<String>,
    #[serde(with = "time::serde::rfc3339")]
    pub(crate) updated_at: time::OffsetDateTime,
}

/// What a variable's answer says when a set or a rotation of it cannot hide the value it replaces
/// from runs already going (spec 082 / H61): its backend gave the value no version, so its row
/// pins none and the write that replaces it records nothing (see `vars::retire`). Names no
/// backend, address or path.
pub(crate) const REPLACED_VALUE_NOT_HIDDEN: &str = "a set or a rotation of this variable does not \
     hide the value it replaces from runs already going: where its value is kept, no version of \
     it is known, so a run that read it before the change may show it after";

/// `content`: whether a plain file's content is included (one variable was asked for; a listing
/// shows mounts only).
pub(crate) fn view(deps: &Deps, v: &Variable, content: bool) -> Result<View, OneError> {
    let secret = v.secret_by_kind();
    let value = if secret || (v.kind == VariableKind::File && !content) {
        None
    } else {
        v.plain_value(&deps.sealer)?
    };
    // The rows `vars::retire` records nothing for on a set or a rotation: hosted in a backend,
    // secret by kind (an external manager's key aside), and no version pinned.
    let replaced_value_not_hidden = (secret
        && v.kind != VariableKind::External
        && v.backend.is_some()
        && v.value_version.is_none())
    .then_some(REPLACED_VALUE_NOT_HIDDEN);
    let looks_secret = match (&value, v.kind) {
        (Some(text), VariableKind::Plain) => looks::secret_value(text)
            .or_else(|| looks::secret_name(&v.name).then_some("a secret-looking name")),
        _ => None,
    };
    Ok(View {
        id: v.id.clone(),
        scope: v.place.scope,
        project_id: v.place.project_id.clone(),
        environment_id: v.place.environment_id.clone(),
        environment_name: v.place.environment_name.clone(),
        resource_id: v.place.resource_id.clone(),
        name: v.name.clone(),
        kind: v.kind,
        secret,
        value,
        looks_secret,
        backend: v.backend.clone(),
        value_version: v.value_version.clone(),
        replaced_value_not_hidden,
        external: v.external.clone(),
        generator: v.generator.clone(),
        file: v.file.clone(),
        phase: v.phase,
        inherit: v.inherit,
        multiline: v.multiline,
        literal: v.literal,
        required: v.required,
        description: v.description.clone(),
        position: v.position,
        version: v.version,
        updated_by: v.updated_by.clone(),
        updated_at: v.updated_at,
    })
}

/// The variables of one place.
pub(crate) async fn list(
    deps: &Deps,
    actor: &Actor,
    input: &PlaceInput,
) -> Result<Vec<View>, OneError> {
    let place = place(deps, actor, input).await?;
    let mut conn = deps.pool.acquire().await.map_err(pg)?;
    let rows = if matches!(place.scope, Scope::Workspace | Scope::Project)
        && input.environment_name.is_none()
    {
        // A shared scope lists every narrowing too.
        vars::in_scope(
            &mut conn,
            actor.workspace,
            place.scope,
            place.project_id.as_deref(),
        )
        .await?
    } else {
        vars::at_place(&mut conn, actor.workspace, &place).await?
    };
    rows.iter().map(|v| view(deps, v, false)).collect()
}

/// One variable by id.
pub(crate) async fn get(deps: &Deps, actor: &Actor, id: &str) -> Result<View, OneError> {
    let mut conn = deps.pool.acquire().await.map_err(pg)?;
    let v = vars::by_id(&mut conn, actor.workspace, id, false)
        .await?
        .ok_or_else(|| OneError::not_found("no such variable"))?;
    view(deps, &v, true)
}

/// A variable to set.
#[derive(Debug, Clone, Default, Deserialize)]
pub(crate) struct SetInput {
    #[serde(flatten)]
    pub(crate) place: PlaceInput,
    pub(crate) name: String,
    #[serde(default)]
    pub(crate) kind: Option<VariableKind>,
    #[serde(default)]
    pub(crate) value: Option<String>,
    /// What makes a generated variable's value (decision 14).
    #[serde(default)]
    pub(crate) generator: Option<Value>,
    /// The key of a bound secret manager an external variable reads (decision 19):
    /// `{binding, path, key}`.
    #[serde(default)]
    pub(crate) external: Option<Value>,
    /// Where a file variable is mounted (decision 17); its content is `value`.
    #[serde(default)]
    pub(crate) file: Option<Value>,
    #[serde(default)]
    pub(crate) backend: Option<String>,
    #[serde(default)]
    pub(crate) phase: Option<VariablePhase>,
    #[serde(default)]
    pub(crate) inherit: Option<bool>,
    #[serde(default)]
    pub(crate) multiline: Option<bool>,
    #[serde(default)]
    pub(crate) literal: Option<bool>,
    #[serde(default)]
    pub(crate) required: Option<bool>,
    #[serde(default)]
    pub(crate) description: Option<String>,
    #[serde(default)]
    pub(crate) position: Option<i32>,
    /// Allows changing an existing variable's kind (`secret` → `plain` would otherwise reveal
    /// where a secret was; refused with 409 by default).
    #[serde(default)]
    pub(crate) replace: bool,
}

/// What a set did.
#[derive(Debug, Serialize)]
pub(crate) struct SetOutcome {
    pub(crate) variable: View,
    pub(crate) created: bool,
    /// Variables made with it (a key pair's public key, an htpasswd line's password).
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub(crate) also: Vec<View>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub(crate) warnings: Vec<String>,
}

fn changed_event(v: &Variable, change: &str) -> Value {
    json!({
        "ids": [v.id],
        "names": [v.name],
        "scope": v.place.scope.as_str(),
        "project_id": v.place.project_id,
        "environment_id": v.place.environment_id,
        "resource_id": v.place.resource_id,
        "change": change,
    })
}

/// Records a change: the audit entry and `variables.changed`, in the caller's transaction.
pub(crate) async fn record_change(
    tx: &mut PgConnection,
    actor: &Actor,
    action: &str,
    v: &Variable,
    change: &str,
) -> Result<(), OneError> {
    ever_one_audit::record(
        tx,
        &ever_one_audit::Entry::new(&actor.principal, action)
            .in_workspace(actor.workspace)
            .target(v.id.clone())
            .data(json!({
                "name": v.name, "scope": v.place.scope.as_str(), "kind": v.kind.as_str(),
                "project_id": v.place.project_id, "environment_id": v.place.environment_id,
                "environment_name": v.place.environment_name, "resource_id": v.place.resource_id,
                "phase": v.phase.as_str(),
            })),
    )
    .await
    .map_err(OneError::from)?;
    OutboxWriter::append(
        tx,
        &PendingEvent::new(
            config::topic(actor.workspace),
            config::VARIABLES_CHANGED,
            changed_event(v, change),
        ),
    )
    .await
    .map_err(OneError::from)?;
    vars::bump_generation(tx, actor.workspace).await
}

/// A value written to a backend for a variable being set: the backend, the slot, the name.
type Written = (
    std::sync::Arc<dyn ever_one_secrets_api::SecretsBackend>,
    SecretTarget,
    String,
);

/// Removes what a failed creation wrote (best effort: no row refers to it). An update's write
/// replaced the variable's previous value and stays.
async fn undo(written: Vec<Written>, created: bool) {
    if created {
        for (b, target, name) in written {
            let _ = b.delete(&target, SLOT_ENVIRONMENT, &name).await;
        }
    }
}

/// A variable made with a generated one, ready to insert.
struct Sibling {
    id: String,
    name: String,
    kind: VariableKind,
    sealed: Option<String>,
    backend: Option<String>,
    value_version: Option<String>,
    marker: Value,
}

/// The backend a hosting secret is written to (decision 18): the one asked for, else the
/// project's selection, else `ever` for workspace scope. It must be configured, readable and able
/// to hold a value at a slot. Naming a backend other than the selection is choosing where secrets
/// live, which needs `secrets:manage` (as selecting a project's backend does).
async fn secret_backend(
    deps: &Deps,
    actor: &Actor,
    place: &Place,
    asked: Option<&str>,
) -> Result<String, OneError> {
    let selected = match &place.project_id {
        Some(project_id) => {
            let project = deps.projects.by_id(project_id).await?;
            effective(&deps.pool, actor.workspace, Some(&project))
                .await?
                .backend
        }
        None => DEFAULT_BACKEND_FOR_WORKSPACE.to_owned(),
    };
    let id = match asked {
        Some(b) if b != selected => {
            deps.tenancy
                .authorize(&actor.principal, actor.workspace, "secrets:manage")
                .await?;
            b.to_owned()
        }
        _ => selected,
    };
    let backend = deps.backends.get(&id).ok_or_else(|| {
        OneError::invalid(format!(
            "backend-unsupported: the `{id}` secrets backend is not configured here"
        ))
    })?;
    if !backend.readable() || !backend.addresses_slots() {
        return Err(OneError::invalid(format!(
            "backend-unsupported: the `{id}` backend cannot hold hosting variables (the agent \
             must read values back at their own address); choose `backend: \"ever\"`, or bind it \
             as an external secret manager"
        )));
    }
    Ok(id)
}

pub(crate) fn backend_error(e: SecretsError) -> OneError {
    match e {
        SecretsError::Other(e) => e,
        other => OneError::invalid(other.to_string()),
    }
}

/// Sets (creates or replaces) a variable by name at its place.
#[allow(
    clippy::too_many_lines,
    reason = "validation, the backend write and the row are one operation"
)]
pub(crate) async fn set(
    deps: &Deps,
    actor: &Actor,
    input: SetInput,
) -> Result<SetOutcome, OneError> {
    if !valid_variable_name(&input.name) {
        return Err(OneError::invalid(
            "a variable name is `[A-Za-z_][A-Za-z0-9_]{0,127}`, not under `ONE_`, `EVER_ONE_` or `EVER_AUTH_`",
        ));
    }
    let place = place(deps, actor, &input.place).await?;
    // A pooled connection is never held across a call that takes one itself (the backend
    // selection below reads `p_secrets.selections` through the pool): under per-plugin roles
    // (spec 010) a domain's pool may hold a single connection, and the second acquire would wait
    // for the first until it timed out (502 "postgres is unavailable").
    let existing = {
        let mut conn = deps.pool.acquire().await.map_err(pg)?;
        vars::by_name(&mut conn, actor.workspace, &place, &input.name, false).await?
    };
    // Flags not given keep the existing variable's (an update changes what it names).
    let literal = input
        .literal
        .or(existing.as_ref().map(|e| e.literal))
        .unwrap_or(false);
    let value = input.value.clone();
    // Without a kind: a generator or a mount says it; an existing variable set without `value`
    // (or one that is not plain text) stays what it is; otherwise text with `${{` is a reference.
    let kind = match (input.kind, existing.as_ref().map(|e| e.kind)) {
        (Some(k), _) => k,
        (None, _) if input.generator.is_some() => VariableKind::Generated,
        (None, _) if input.external.is_some() => VariableKind::External,
        (None, _) if input.file.is_some() => VariableKind::File,
        (None, Some(k))
            if value.is_none() || !matches!(k, VariableKind::Plain | VariableKind::Reference) =>
        {
            k
        }
        (None, _) => match &value {
            Some(v) if !literal && v.contains("${{") => VariableKind::Reference,
            _ => VariableKind::Plain,
        },
    };
    // Decision 19: an external variable is a name for a key of a bound secret manager. Whether
    // the binding exists and is assigned is checked when a configuration is resolved, as for
    // every reference (decision 9).
    let external = if kind == VariableKind::External {
        if value.is_some() {
            return Err(OneError::invalid(
                "an external variable has no value of its own (leave `value` out)",
            ));
        }
        let stored = existing
            .as_ref()
            .filter(|e| e.kind == VariableKind::External)
            .and_then(|e| e.external.clone());
        let Some(asked) = input.external.clone().or(stored) else {
            return Err(OneError::invalid(
                "an external variable needs `external`: {\"binding\", \"path\", \"key\"}",
            ));
        };
        let text = |field: &str| asked.get(field).and_then(Value::as_str).unwrap_or_default();
        let (binding, path, key) = (text("binding"), text("path"), text("key"));
        let shape = asked.as_object().is_some_and(|o| {
            o.keys()
                .all(|k| matches!(k.as_str(), "binding" | "path" | "key"))
        });
        if !shape
            || !config::valid_binding_name(binding)
            || !config::valid_external_address(path, key)
        {
            return Err(OneError::invalid(
                "invalid-external: `external` is {\"binding\": a binding's label, \"path\": the path in the secret manager, \"key\": the key}",
            ));
        }
        Some(json!({ "binding": binding, "path": path, "key": key }))
    } else {
        if input.external.is_some() {
            return Err(OneError::invalid("`external` is for external variables"));
        }
        None
    };
    // A generated variable's value is made here, once: turning another variable into one makes
    // its value, which is not "keeping" anything.
    let makes = matches!(kind, VariableKind::Generated | VariableKind::External)
        && existing.as_ref().is_none_or(|e| e.kind != kind);
    // Without `value`, an existing variable keeps its value and kind: the set changes its flags
    // only (a secret cannot be sent again by someone who cannot read it).
    let kept = existing.as_ref().filter(|_| value.is_none() && !makes);
    if let Some(e) = kept
        && e.kind != kind
    {
        return Err(OneError::invalid(format!(
            "changing `{}` from {} to {} needs its `value`",
            input.name,
            e.kind.as_str(),
            kind.as_str()
        )));
    }

    // Decision 14: a generator, on creation only.
    let generator = if kind == VariableKind::Generated {
        if value.is_some() {
            return Err(OneError::invalid(
                "a generated variable's value is made, not given (leave `value` out)",
            ));
        }
        match (&input.generator, kept) {
            (Some(asked), Some(e)) => {
                // Made once: its generator does not change, and nothing regenerates it implicitly.
                let stored = e.generator.as_ref().map(Generator::parse).transpose()?;
                if stored.as_ref() != Some(&Generator::parse(asked)?) {
                    return Err(OneError::Conflict(format!(
                        "generated-exists: `{}` is already generated; rotate it with \
                         `variables.rotate`, or unset it and create it again",
                        input.name
                    )));
                }
                None
            }
            (None, Some(_)) => None,
            (Some(asked), None) => Some(Generator::parse(asked)?),
            (None, None) => {
                return Err(OneError::invalid(
                    "a generated variable needs its `generator` (for example `{\"type\": \"password\"}`)",
                ));
            }
        }
    } else {
        if input.generator.is_some() {
            return Err(OneError::invalid("`generator` is for generated variables"));
        }
        None
    };
    // Decision 17: a file's mount; its content is the value.
    let file = if kind == VariableKind::File {
        let stored = existing
            .as_ref()
            .filter(|e| e.kind == VariableKind::File)
            .and_then(|e| e.file.as_ref());
        let spec = match (&input.file, stored) {
            (Some(asked), _) => FileSpec::parse(asked)?,
            (None, Some(stored)) => FileSpec::parse(stored)?,
            (None, None) => {
                return Err(OneError::invalid(
                    "a file variable needs its `file` (at least `mount_path`)",
                ));
            }
        };
        if kept.is_some() && stored.is_some_and(|s| FileSpec::is_secret(s) != spec.secret) {
            return Err(OneError::invalid(
                "changing a file between plain and secret needs its content (`value`)",
            ));
        }
        if kept.is_none() && value.is_none() {
            return Err(OneError::invalid(
                "a file variable needs its content (`value`)",
            ));
        }
        Some(spec)
    } else {
        if input.file.is_some() {
            return Err(OneError::invalid("`file` is for file variables"));
        }
        None
    };
    let max = file.as_ref().map_or(MAX_VALUE_BYTES, FileSpec::max_bytes);
    if let Some(v) = &value
        && v.len() > max
    {
        return Err(OneError::invalid(if file.is_some() {
            "a file's content is at most 1 MiB (64 KiB when it is secret)"
        } else {
            "a value is at most 64 KiB"
        }));
    }
    let required = input
        .required
        .or(existing.as_ref().map(|e| e.required))
        .unwrap_or(false);
    let keeps_secret = kept.is_some_and(|e| e.backend.is_some());
    if kind == VariableKind::Secret
        && value.as_deref().is_none_or(str::is_empty)
        && !required
        && !keeps_secret
    {
        return Err(OneError::invalid("a secret needs a value"));
    }
    // Whether the value is kept in a backend rather than sealed in the row.
    let secretish = match kind {
        VariableKind::Secret | VariableKind::Generated => true,
        VariableKind::File => file.as_ref().is_some_and(|f| f.secret),
        _ => false,
    };
    if kind == VariableKind::Reference
        || (kind == VariableKind::Plain && !literal)
        || file.as_ref().is_some_and(|f| f.render)
    {
        // Syntax is checked now; names are resolved at release time (decision 9). A kept value is
        // checked again: `literal` or `render` may just have been switched.
        let text = match kept {
            Some(e) => e.plain_value(&deps.sealer)?,
            None => value.clone(),
        };
        config::parse(text.as_deref().unwrap_or_default())
            .map_err(|e| OneError::invalid(format!("invalid-expression: {e}")))?;
    }
    let mut warnings = Vec::new();
    if kind == VariableKind::Secret
        && let Some(v) = &value
        && Redactor::too_short(&SecretValue::new(v.clone()))
    {
        warnings.push(format!(
            "`{}` is shorter than 8 bytes: logs cannot hide it",
            input.name
        ));
    }

    if let Some(e) = &existing
        && e.kind != kind
        && !input.replace
    {
        return Err(OneError::Conflict(format!(
            "kind-mismatch: `{}` is a {} variable here; pass `replace: true` to make it {}",
            input.name,
            e.kind.as_str(),
            kind.as_str()
        )));
    }
    if existing.is_none() {
        let mut conn = deps.pool.acquire().await.map_err(pg)?;
        if vars::count_at(&mut conn, actor.workspace, &place).await?
            >= i64::try_from(MAX_VARIABLES_PER_SCOPE).unwrap_or(i64::MAX)
        {
            return Err(OneError::invalid(format!(
                "too-many-variables: a scope holds at most {MAX_VARIABLES_PER_SCOPE}"
            )));
        }
    }

    // The value a backend will hold: a secret's or a secret file's, or the one made now.
    let made = match &generator {
        Some(g) => Some(rotate::make(deps, actor, &place, g).await?),
        None => None,
    };
    let (made_value, made_sibling) = match made {
        Some(m) => (Some(m.value), m.sibling),
        None => (None, None),
    };
    let secret_value = made_value.or_else(|| {
        value
            .as_ref()
            .filter(|v| secretish && !v.is_empty())
            .map(|v| SecretValue::new(v.clone()))
    });
    let backend = if secret_value.is_some() {
        Some(secret_backend(deps, actor, &place, input.backend.as_deref()).await?)
    } else {
        if !secretish && input.backend.is_some() {
            return Err(OneError::invalid("`backend` is for secrets"));
        }
        // A required secret without a value yet: no backend holds anything for it.
        None
    };
    let id = existing
        .as_ref()
        .map_or_else(|| ids::new_id(VARIABLE), |e| e.id.clone());

    // Values go to their backend first, each at its variable's own slot (decision 4). What a
    // failed creation wrote is removed again; an update's write replaced the previous value.
    let mut written: Vec<Written> = Vec::new();
    // The version the write got (decision 20): the row records it, so a release pins what the
    // row says, and a set that loses its row leaves the previous version current for everyone.
    let mut written_version = None;
    if let (Some(backend_id), Some(v)) = (&backend, &secret_value) {
        let b = deps
            .backends
            .get(backend_id)
            .ok_or_else(|| OneError::internal("a backend vanished"))?;
        let target = rotate::slot(actor, &id);
        written_version = b
            .set_versioned(&target, SLOT_ENVIRONMENT, &input.name, v)
            .await
            .map_err(backend_error)?;
        written.push((b, target, input.name.clone()));
    }
    // What a generator makes besides its value (a public key, a password), as a variable of its
    // own next to it.
    let sibling = match made_sibling {
        None => None,
        Some((role, sibling_value)) => {
            let name = role.name(&input.name);
            if !valid_variable_name(&name) {
                undo(written, existing.is_none()).await;
                return Err(OneError::invalid(format!(
                    "`{name}` (made with `{}`) is not a variable name: shorten `{}`",
                    input.name, input.name
                )));
            }
            let sibling_id = ids::new_id(VARIABLE);
            let mut sibling_version = None;
            let (kind, sealed, sibling_backend) = match role {
                SiblingKind::Public => (
                    VariableKind::Plain,
                    Some(
                        deps.sealer
                            .seal_str(sibling_value.expose(), &vars::value_aad(&sibling_id))
                            .map_err(|e| {
                                OneError::Internal(format!("secrets: sealing a value: {e}"))
                            })?,
                    ),
                    None,
                ),
                SiblingKind::Password => {
                    if let Some(backend_id) = &backend {
                        let b = deps
                            .backends
                            .get(backend_id)
                            .ok_or_else(|| OneError::internal("a backend vanished"))?;
                        let target = rotate::slot(actor, &sibling_id);
                        match b
                            .set_versioned(&target, SLOT_ENVIRONMENT, &name, &sibling_value)
                            .await
                        {
                            Ok(version) => sibling_version = version,
                            Err(e) => {
                                undo(written, existing.is_none()).await;
                                return Err(backend_error(e));
                            }
                        }
                        written.push((b, target, name.clone()));
                    }
                    (VariableKind::Secret, None, backend.clone())
                }
            };
            Some(Sibling {
                marker: rotate::sibling_marker(&id, role),
                id: sibling_id,
                name,
                kind,
                sealed,
                backend: sibling_backend,
                value_version: sibling_version,
            })
        }
    };
    let sealed = match (kept, &value) {
        (Some(e), _) => e.value_sealed.clone(),
        (None, Some(v)) if !secretish => Some(
            deps.sealer
                .seal_str(v, &vars::value_aad(&id))
                .map_err(|e| OneError::Internal(format!("secrets: sealing a value: {e}")))?,
        ),
        _ => None,
    };
    // A set that writes no new value leaves the one in its backend in place.
    let backend = backend.or_else(|| {
        existing
            .as_ref()
            .filter(|e| e.kind == kind && secretish)
            .and_then(|e| e.backend.clone())
    });
    // A set that keeps the value keeps what made it: a generated variable's generator, and a
    // sibling's mark (so a rotation still remakes it). A new value makes the variable the
    // person's own.
    // A value left in place keeps the version the row had for it.
    let value_version = written_version.or_else(|| {
        existing
            .as_ref()
            .filter(|e| e.kind == kind && secretish && secret_value.is_none())
            .and_then(|e| e.value_version.clone())
    });
    let generator_json = match (&generator, kept) {
        (Some(g), _) => Some(serde_json::to_value(g).map_err(OneError::internal)?),
        (None, Some(e)) => e.generator.clone(),
        _ => None,
    };
    let file_json = file
        .as_ref()
        .map(|f| serde_json::to_value(f).map_err(OneError::internal))
        .transpose()?;
    let account = actor.account();
    let write = vars::Write {
        id: &id,
        workspace: actor.workspace,
        place: &place,
        name: &input.name,
        kind,
        value_sealed: sealed.as_deref(),
        backend: backend.as_deref(),
        value_version: value_version.as_deref(),
        external: external.as_ref(),
        generator: generator_json.as_ref(),
        file: file_json.as_ref(),
        phase: input
            .phase
            .or(existing.as_ref().map(|e| e.phase))
            .unwrap_or_default(),
        inherit: input
            .inherit
            .or(existing.as_ref().map(|e| e.inherit))
            .unwrap_or(false),
        multiline: input
            .multiline
            .or(existing.as_ref().map(|e| e.multiline))
            .unwrap_or(false),
        literal,
        required,
        description: input
            .description
            .as_deref()
            .or(existing.as_ref().and_then(|e| e.description.as_deref())),
        position: input
            .position
            .or(existing.as_ref().map(|e| e.position))
            .unwrap_or(0),
        actor: account.as_deref(),
    };
    let mut tx = deps.pool.begin().await.map_err(pg)?;
    let created = if let Some(e) = &existing {
        // Locked and compared: a set or an unset since the read above is a conflict, never a
        // silently lost update.
        let current = vars::by_id(&mut tx, actor.workspace, &id, true).await?;
        if current.as_ref().map(|c| c.version) != Some(e.version) {
            tx.rollback().await.map_err(pg)?;
            return Err(OneError::Conflict(format!(
                "changed-meanwhile: `{}` was changed or removed while this was being set; read \
                 it and set it again",
                input.name
            )));
        }
        vars::update(&mut tx, &write).await?;
        false
    } else if vars::insert(&mut tx, &write).await? {
        true
    } else {
        // Made meanwhile by someone else (the unique index): the caller retries or reads it.
        tx.rollback().await.map_err(pg)?;
        // The values written for ids no row will hold are removed again (best effort: nothing
        // refers to them).
        undo(written, true).await;
        return Err(OneError::Conflict(format!(
            "name-taken: `{}` was just created at this scope",
            input.name
        )));
    };
    let row = vars::by_id(&mut tx, actor.workspace, &id, false)
        .await?
        .ok_or_else(|| OneError::internal("the variable vanished"))?;
    record_change(
        &mut tx,
        actor,
        if created {
            "variable.created"
        } else {
            "variable.updated"
        },
        &row,
        if created { "created" } else { "updated" },
    )
    .await?;
    let mut also = Vec::new();
    if let Some(s) = &sibling {
        let description = format!("Made with `{}`.", input.name);
        let inserted = vars::insert(
            &mut tx,
            &vars::Write {
                id: &s.id,
                workspace: actor.workspace,
                place: &place,
                name: &s.name,
                kind: s.kind,
                value_sealed: s.sealed.as_deref(),
                backend: s.backend.as_deref(),
                value_version: s.value_version.as_deref(),
                external: None,
                generator: Some(&s.marker),
                file: None,
                phase: write.phase,
                inherit: write.inherit,
                // A public key is PEM or hex text, never an expression.
                multiline: s.kind == VariableKind::Plain,
                literal: true,
                required: false,
                description: Some(&description),
                position: write.position,
                actor: account.as_deref(),
            },
        )
        .await?;
        if !inserted {
            tx.rollback().await.map_err(pg)?;
            undo(written, existing.is_none()).await;
            return Err(OneError::Conflict(format!(
                "name-taken: `{}` (made with `{}`) already exists at this scope",
                s.name, input.name
            )));
        }
        let sibling_row = vars::by_id(&mut tx, actor.workspace, &s.id, false)
            .await?
            .ok_or_else(|| OneError::internal("the variable vanished"))?;
        record_change(&mut tx, actor, "variable.created", &sibling_row, "created").await?;
        also.push(view(deps, &sibling_row, false)?);
    }
    tx.commit().await.map_err(pg)?;
    Ok(SetOutcome {
        variable: view(deps, &row, false)?,
        created,
        also,
        warnings,
    })
}

/// Removes a variable.
pub(crate) async fn unset(deps: &Deps, actor: &Actor, id: &str) -> Result<Value, OneError> {
    let mut tx = deps.pool.begin().await.map_err(pg)?;
    let v = vars::by_id(&mut tx, actor.workspace, id, true)
        .await?
        .ok_or_else(|| OneError::not_found("no such variable"))?;
    let account = actor.account();
    vars::tombstone(&mut tx, actor.workspace, id, account.as_deref()).await?;
    record_change(&mut tx, actor, "variable.deleted", &v, "deleted").await?;
    tx.commit().await.map_err(pg)?;
    Ok(json!({ "id": v.id, "name": v.name, "deleted": true }))
}

/// A resolved variable as a person sees it: secret values as `<set>` (decision 28).
#[derive(Debug, Serialize)]
pub(crate) struct ResolvedView {
    pub(crate) name: String,
    pub(crate) value: String,
    pub(crate) secret: bool,
    pub(crate) source: config::Source,
}

/// What a resource receives (names, sources, plain values; `<set>` for secrets).
#[derive(Debug, Serialize)]
pub(crate) struct ConfigView {
    pub(crate) resource_id: String,
    pub(crate) phase: Phase,
    pub(crate) config_hash: String,
    pub(crate) env: Vec<ResolvedView>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub(crate) files: Vec<FileView>,
}

/// A resolved file as a person sees it: where it is mounted, never secret content.
#[derive(Debug, Serialize)]
pub(crate) struct FileView {
    pub(crate) name: String,
    pub(crate) mount_path: String,
    pub(crate) mode: u32,
    pub(crate) secret: bool,
    /// The content's size in bytes, when it is not secret.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) bytes: Option<usize>,
    pub(crate) source: config::Source,
}

pub(crate) fn config_view(resource_id: &str, phase: Phase, config: &ResolvedConfig) -> ConfigView {
    ConfigView {
        resource_id: resource_id.to_owned(),
        phase,
        config_hash: config.config_hash.clone(),
        env: config
            .env
            .iter()
            .map(|v| ResolvedView {
                name: v.name.clone(),
                value: if v.is_secret() {
                    "<set>".to_owned()
                } else {
                    v.value.clone().unwrap_or_default()
                },
                secret: v.is_secret(),
                source: v.source.clone(),
            })
            .collect(),
        files: config
            .files
            .iter()
            .map(|f| FileView {
                name: f.name.clone(),
                mount_path: f.mount_path.clone(),
                mode: f.mode,
                secret: f.is_secret(),
                bytes: f.content.as_ref().map(String::len),
                source: f.source.clone(),
            })
            .collect(),
    }
}

/// Resolves a resource's configuration as the caller (their `resources:read` governs references
/// to other projects, decision 11).
pub(crate) async fn resolve(
    deps: &Deps,
    actor: &Actor,
    resource_id: &str,
    phase: Phase,
) -> Result<ConfigView, OneError> {
    let config = deps
        .config
        .resolve(&ResolveRequest {
            workspace: actor.workspace,
            resource_id: resource_id.to_owned(),
            phase,
            process: None,
            principal: Some(actor.principal.clone()),
            release: config::ReleaseContext::default(),
        })
        .await?;
    Ok(config_view(resource_id, phase, &config))
}

/// A resource's settings (decisions 13, 23).
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct SettingsInput {
    pub(crate) resource: String,
    #[serde(default)]
    pub(crate) predefined: Option<bool>,
    #[serde(default)]
    pub(crate) config_change: Option<String>,
}

/// Reads or changes a resource's settings.
pub(crate) async fn settings(
    deps: &Deps,
    actor: &Actor,
    input: SettingsInput,
    write: bool,
) -> Result<Value, OneError> {
    let resource = deps
        .catalog
        .resource(actor.workspace, &input.resource)
        .await?
        .ok_or_else(|| OneError::not_found("no such resource"))?;
    if let Some(c) = &input.config_change
        && !matches!(c.as_str(), "notify" | "redeploy" | "restart")
    {
        return Err(OneError::invalid(
            "`config_change` is `notify`, `redeploy` or `restart`",
        ));
    }
    let mut tx = deps.pool.begin().await.map_err(pg)?;
    if write {
        // One writer at a time per resource, so two partial changes both land.
        vars::lock_settings(&mut tx, &resource.id).await?;
    }
    let mut current = vars::settings(&mut tx, &resource.id)
        .await?
        .unwrap_or_else(|| default_settings(&resource));
    if write {
        if let Some(p) = input.predefined {
            current.predefined = p;
        }
        if let Some(c) = input.config_change {
            current.config_change = c;
        }
        let account = actor.account();
        vars::save_settings(
            &mut tx,
            actor.workspace,
            &resource.id,
            &current,
            account.as_deref(),
        )
        .await?;
        // Decision 21: the audit entry and the event in the write's transaction. Settings change
        // what a resource receives, so they are a `variables.changed` of that resource.
        ever_one_audit::record(
            &mut tx,
            &ever_one_audit::Entry::new(&actor.principal, "variable.settings_changed")
                .in_workspace(actor.workspace)
                .target(resource.id.clone())
                .data(json!({
                    "resource_id": resource.id, "predefined": current.predefined,
                    "config_change": current.config_change,
                })),
        )
        .await
        .map_err(OneError::from)?;
        OutboxWriter::append(
            &mut tx,
            &PendingEvent::new(
                config::topic(actor.workspace),
                config::VARIABLES_CHANGED,
                json!({
                    "ids": [], "names": [], "scope": Scope::Resource.as_str(),
                    "project_id": resource.project_id,
                    "environment_id": resource.environment_id,
                    "resource_id": resource.id, "change": "settings",
                }),
            ),
        )
        .await
        .map_err(OneError::from)?;
        vars::bump_generation(&mut tx, actor.workspace).await?;
    }
    tx.commit().await.map_err(pg)?;
    Ok(
        json!({ "resource_id": resource.id, "predefined": current.predefined,
               "config_change": current.config_change }),
    )
}

/// A resource's settings before anyone set them: previews redeploy on a change (decision 23).
pub(crate) fn default_settings(resource: &ever_one_resources_api::slots::ResourceInfo) -> Settings {
    Settings {
        predefined: true,
        config_change: if resource.environment_kind
            == ever_one_resources_api::model::EnvironmentKind::Preview
        {
            "redeploy".into()
        } else {
            "notify".into()
        },
    }
}
