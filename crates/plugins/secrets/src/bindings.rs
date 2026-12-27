//! External secret managers bound to a workspace (spec 030 / H09 decision 19): a manager's
//! address and settings, its credential (sealed with the key ring, bound to the row), and the
//! projects and environments whose resources may read keys through it.
//!
//! A binding names a manager (`openbao`, `doppler`, …) from the [`ExternalManagers`] registry. Its
//! keys are never stored here: a variable names one (`${{ ext:<label>/<path>#<key> }}`, or
//! `kind: external`), a release pins its version, and the value is read from the manager only
//! where it is delivered. Members see labels and key **names**; nobody is shown a credential or a
//! value.

use ever_one_core::{OneError, PendingEvent, WorkspaceId};
use ever_one_db::OutboxWriter;
use ever_one_resources_api::ids;
use ever_one_secrets_api::config::valid_binding_name;
use ever_one_secrets_api::{ExternalBinding, SecretValue, SecretsBackend, SecretsError};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sqlx::postgres::PgRow;
use sqlx::{PgConnection, Row};
use std::sync::Arc;

use crate::Deps;
use crate::ops::{Actor, backend_error};
use crate::vars::pg;

/// The id prefix of bindings.
pub(crate) const BINDING: &str = "sbd";

/// The most bindings a workspace holds.
const MAX_BINDINGS: i64 = 50;

/// The most a binding's settings and its credential may weigh.
const MAX_CONFIG_BYTES: usize = 8 * 1024;
const MAX_CREDENTIAL_BYTES: usize = 16 * 1024;

/// The associated data a credential is sealed under (also `sealed_columns()`).
pub(crate) fn credential_aad(id: &str) -> String {
    format!("secrets-bindings:{id}")
}

/// Where a binding may be used: one project, in the environments listed (none listed: every
/// environment of the project).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct Assignment {
    pub(crate) project_id: String,
    #[serde(default)]
    pub(crate) environment_ids: Vec<String>,
}

/// One binding row.
#[derive(Debug, Clone)]
pub(crate) struct Binding {
    pub(crate) id: String,
    pub(crate) workspace: WorkspaceId,
    pub(crate) backend: String,
    pub(crate) label: String,
    pub(crate) config: Value,
    pub(crate) credential_sealed: Option<String>,
    pub(crate) assignments: Vec<Assignment>,
    pub(crate) updated_at: time::OffsetDateTime,
}

impl Binding {
    /// Whether a resource of this project and environment may read keys through the binding.
    pub(crate) fn allows(&self, project_id: &str, environment_id: &str) -> bool {
        self.assignments.iter().any(|a| {
            a.project_id == project_id
                && (a.environment_ids.is_empty()
                    || a.environment_ids.iter().any(|e| e == environment_id))
        })
    }

    /// The binding as its manager sees it, the credential opened for this call.
    ///
    /// # Errors
    /// A credential sealed under a key the ring no longer holds.
    pub(crate) fn external(&self, deps: &Deps) -> Result<ExternalBinding, OneError> {
        let credential = self
            .credential_sealed
            .as_deref()
            .map(|sealed| {
                deps.sealer
                    .open_str(sealed, &credential_aad(&self.id))
                    .map(SecretValue::new)
                    .map_err(|e| {
                        OneError::Internal(format!("secrets: a binding's credential: {e}"))
                    })
            })
            .transpose()?;
        Ok(ExternalBinding {
            id: self.id.clone(),
            workspace: self.workspace,
            backend: self.backend.clone(),
            config: self.config.clone(),
            credential,
        })
    }
}

const COLUMNS: &str =
    "id, workspace_id, backend, label, config, credential_sealed, assignments, updated_at";

fn binding(r: &PgRow) -> Result<Binding, OneError> {
    let workspace: String = r.try_get("workspace_id").map_err(pg)?;
    let assignments: Value = r.try_get("assignments").map_err(pg)?;
    Ok(Binding {
        id: r.try_get("id").map_err(pg)?,
        workspace: workspace
            .parse()
            .map_err(|_| OneError::internal("a binding's workspace id"))?,
        backend: r.try_get("backend").map_err(pg)?,
        label: r.try_get("label").map_err(pg)?,
        config: r.try_get("config").map_err(pg)?,
        credential_sealed: r.try_get("credential_sealed").map_err(pg)?,
        assignments: serde_json::from_value(assignments).unwrap_or_default(),
        updated_at: r.try_get("updated_at").map_err(pg)?,
    })
}

/// A workspace's live bindings, by label.
pub(crate) async fn all(
    conn: &mut PgConnection,
    workspace: WorkspaceId,
) -> Result<Vec<Binding>, OneError> {
    let rows = sqlx::query(sqlx::AssertSqlSafe(format!(
        "SELECT {COLUMNS} FROM p_secrets.bindings
          WHERE workspace_id = $1 AND deleted_at IS NULL ORDER BY label"
    )))
    .bind(workspace.to_string())
    .fetch_all(&mut *conn)
    .await
    .map_err(pg)?;
    rows.iter().map(binding).collect()
}

/// One live binding of the workspace, by its label or its id.
pub(crate) async fn find(
    conn: &mut PgConnection,
    workspace: WorkspaceId,
    label_or_id: &str,
    lock: bool,
) -> Result<Option<Binding>, OneError> {
    let lock = if lock { " FOR UPDATE" } else { "" };
    sqlx::query(sqlx::AssertSqlSafe(format!(
        "SELECT {COLUMNS} FROM p_secrets.bindings
          WHERE workspace_id = $1 AND deleted_at IS NULL AND (label = $2 OR id = $2){lock}"
    )))
    .bind(workspace.to_string())
    .bind(label_or_id)
    .fetch_optional(&mut *conn)
    .await
    .map_err(pg)?
    .as_ref()
    .map(binding)
    .transpose()
}

/// A binding as anyone with `secrets:read` sees it: never its credential.
#[derive(Debug, Serialize)]
pub(crate) struct BindingView {
    pub(crate) id: String,
    pub(crate) backend: String,
    pub(crate) label: String,
    pub(crate) config: Value,
    /// Whether a credential is stored (it is never shown).
    pub(crate) credential: bool,
    pub(crate) assignments: Vec<Assignment>,
    #[serde(with = "time::serde::rfc3339")]
    pub(crate) updated_at: time::OffsetDateTime,
}

fn view(b: &Binding) -> BindingView {
    BindingView {
        id: b.id.clone(),
        backend: b.backend.clone(),
        label: b.label.clone(),
        config: b.config.clone(),
        credential: b.credential_sealed.is_some(),
        assignments: b.assignments.clone(),
        updated_at: b.updated_at,
    }
}

/// The workspace's bindings and the managers this installation can bind.
pub(crate) async fn list(deps: &Deps, actor: &Actor) -> Result<Value, OneError> {
    let rows = {
        let mut conn = deps.pool.acquire().await.map_err(pg)?;
        all(&mut conn, actor.workspace).await?
    };
    let bindings: Vec<BindingView> = rows.iter().map(view).collect();
    let mut managers = deps.externals.ids();
    managers.sort();
    Ok(json!({ "bindings": bindings, "managers": managers }))
}

/// Where an assignment is asked for: a project by slug, and environments by id.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct AssignmentInput {
    pub(crate) project: String,
    #[serde(default)]
    pub(crate) environments: Vec<String>,
}

/// A binding to create (by a new label) or change (by an existing one).
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct BindInput {
    pub(crate) label: String,
    /// Required for a new binding; an existing one keeps its manager.
    #[serde(default)]
    pub(crate) backend: Option<String>,
    /// The manager's own settings (an address, a mount, a project; never a credential). An
    /// existing binding keeps its settings when this is left out.
    #[serde(default)]
    pub(crate) config: Option<Value>,
    /// The credential (a token). Never shown again; an existing binding keeps its own when this
    /// is left out.
    #[serde(default)]
    pub(crate) credential: Option<String>,
    /// Replaces the assignments when given.
    #[serde(default)]
    pub(crate) assignments: Option<Vec<AssignmentInput>>,
}

fn manager(deps: &Deps, id: &str) -> Result<Arc<dyn SecretsBackend>, OneError> {
    deps.externals.get(id).ok_or_else(|| {
        let mut known = deps.externals.ids();
        known.sort();
        OneError::invalid(format!(
            "backend-unsupported: `{id}` cannot be bound here (managers: {})",
            if known.is_empty() {
                "none".to_owned()
            } else {
                known.join(", ")
            }
        ))
    })
}

/// The assignments an input names, each project and environment checked against the workspace.
async fn assignments(
    deps: &Deps,
    actor: &Actor,
    input: &[AssignmentInput],
) -> Result<Vec<Assignment>, OneError> {
    if input.len() > 200 {
        return Err(OneError::invalid("a binding has at most 200 assignments"));
    }
    let mut out: Vec<Assignment> = Vec::with_capacity(input.len());
    for a in input {
        let project = deps.projects.resolve(actor.workspace, &a.project).await?;
        if out.iter().any(|o| o.project_id == project.id) {
            return Err(OneError::invalid(format!(
                "project `{}` is assigned twice",
                a.project
            )));
        }
        if a.environments.len() > 100 {
            return Err(OneError::invalid(
                "an assignment names at most 100 environments",
            ));
        }
        let mut environment_ids = Vec::with_capacity(a.environments.len());
        for id in &a.environments {
            let environment = deps
                .catalog
                .environment(actor.workspace, id)
                .await?
                .filter(|e| e.project_id == project.id)
                .ok_or_else(|| {
                    OneError::invalid(format!(
                        "`{id}` is not an environment of project `{}`",
                        a.project
                    ))
                })?;
            environment_ids.push(environment.id);
        }
        environment_ids.sort();
        environment_ids.dedup();
        out.push(Assignment {
            project_id: project.id,
            environment_ids,
        });
    }
    Ok(out)
}

async fn record(
    tx: &mut PgConnection,
    actor: &Actor,
    action: &str,
    b: &Binding,
    change: &str,
) -> Result<(), OneError> {
    // Names and places, never the settings (an address is the customer's) or the credential.
    ever_one_audit::record(
        tx,
        &ever_one_audit::Entry::new(&actor.principal, action)
            .in_workspace(actor.workspace)
            .target(b.id.clone())
            .data(json!({
                "label": b.label, "backend": b.backend,
                "projects": b.assignments.iter().map(|a| a.project_id.as_str()).collect::<Vec<_>>(),
            })),
    )
    .await
    .map_err(OneError::from)?;
    OutboxWriter::append(
        tx,
        &PendingEvent::new(
            ever_one_secrets_api::config::topic(actor.workspace),
            ever_one_secrets_api::config::BINDINGS_CHANGED,
            json!({ "id": b.id, "label": b.label, "backend": b.backend, "change": change }),
        ),
    )
    .await
    .map_err(OneError::from)?;
    crate::vars::bump_generation(tx, actor.workspace).await
}

/// Creates a binding, or changes the one with this label.
///
/// # Errors
/// [`OneError::Invalid`] for a label, a manager, settings or an assignment that do not hold.
#[allow(
    clippy::too_many_lines,
    reason = "what a binding keeps, checked and written in one place"
)]
pub(crate) async fn bind(deps: &Deps, actor: &Actor, input: BindInput) -> Result<Value, OneError> {
    // A label is never shaped like a binding's id: `unbind`, `keys` and `ext:` take either.
    if !valid_binding_name(&input.label) || input.label.starts_with("sbd_") {
        return Err(OneError::invalid(
            "a binding's label is letters, digits, `-` and `_`, at most 64 (it is written in `${{ ext:<label>/… }}`)",
        ));
    }
    let (existing, count) = {
        let mut conn = deps.pool.acquire().await.map_err(pg)?;
        let existing = find(&mut conn, actor.workspace, &input.label, false)
            .await?
            // `find` also matches an id: a label that is another binding's id is not this one.
            .filter(|b| b.label == input.label);
        let count: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM p_secrets.bindings WHERE workspace_id = $1 AND deleted_at IS NULL",
        )
        .bind(actor.workspace.to_string())
        .fetch_one(&mut *conn)
        .await
        .map_err(pg)?;
        (existing, count)
    };
    let backend = match (&existing, &input.backend) {
        (Some(e), Some(asked)) if &e.backend != asked => {
            return Err(OneError::Conflict(format!(
                "backend-mismatch: `{}` is bound to `{}`; unbind it to bind another manager under this label",
                input.label, e.backend
            )));
        }
        (Some(e), _) => e.backend.clone(),
        (None, Some(asked)) => asked.clone(),
        (None, None) => {
            return Err(OneError::invalid(
                "a new binding needs its `backend` (the secret manager)",
            ));
        }
    };
    if existing.is_none() && count >= MAX_BINDINGS {
        return Err(OneError::invalid(format!(
            "too-many-bindings: a workspace holds at most {MAX_BINDINGS}"
        )));
    }
    let manager = manager(deps, &backend)?;
    let config = match (&input.config, &existing) {
        (Some(config), _) => config.clone(),
        (None, Some(e)) => e.config.clone(),
        (None, None) => json!({}),
    };
    if !config.is_object() || config.to_string().len() > MAX_CONFIG_BYTES {
        return Err(OneError::invalid(
            "invalid-binding: `config` is an object of at most 8 KiB",
        ));
    }
    manager.check_binding(&config).map_err(backend_error)?;
    if input
        .credential
        .as_ref()
        .is_some_and(|c| c.is_empty() || c.len() > MAX_CREDENTIAL_BYTES)
    {
        return Err(OneError::invalid(
            "invalid-binding: `credential` is 1 byte to 16 KiB",
        ));
    }
    let assigned = match &input.assignments {
        Some(list) => assignments(deps, actor, list).await?,
        None => existing
            .as_ref()
            .map(|e| e.assignments.clone())
            .unwrap_or_default(),
    };
    let id = existing
        .as_ref()
        .map_or_else(|| ids::new_id(BINDING), |e| e.id.clone());
    let sealed = match (&input.credential, &existing) {
        (Some(credential), _) => Some(
            deps.sealer
                .seal_str(credential, &credential_aad(&id))
                .map_err(|e| OneError::Internal(format!("secrets: sealing a credential: {e}")))?,
        ),
        (None, Some(e)) => e.credential_sealed.clone(),
        (None, None) => None,
    };
    let assigned_json = serde_json::to_value(&assigned).map_err(OneError::internal)?;

    let mut tx = deps.pool.begin().await.map_err(pg)?;
    let created = existing.is_none();
    if created {
        let done = sqlx::query(
            "INSERT INTO p_secrets.bindings
                 (id, workspace_id, backend, label, config, credential_sealed, assignments,
                  created_by)
             VALUES ($1, $2, $3, $4, $5, $6, $7, $8)
             ON CONFLICT DO NOTHING",
        )
        .bind(&id)
        .bind(actor.workspace.to_string())
        .bind(&backend)
        .bind(&input.label)
        .bind(&config)
        .bind(&sealed)
        .bind(&assigned_json)
        .bind(actor.account())
        .execute(&mut *tx)
        .await
        .map_err(pg)?;
        if done.rows_affected() != 1 {
            tx.rollback().await.map_err(pg)?;
            return Err(OneError::Conflict(format!(
                "label-taken: `{}` was just bound",
                input.label
            )));
        }
    } else {
        sqlx::query(
            "UPDATE p_secrets.bindings
                SET config = $3, credential_sealed = $4, assignments = $5, updated_at = now()
              WHERE workspace_id = $1 AND id = $2 AND deleted_at IS NULL",
        )
        .bind(actor.workspace.to_string())
        .bind(&id)
        .bind(&config)
        .bind(&sealed)
        .bind(&assigned_json)
        .execute(&mut *tx)
        .await
        .map_err(pg)?;
    }
    let row = find(&mut tx, actor.workspace, &id, false)
        .await?
        .ok_or_else(|| OneError::internal("the binding vanished"))?;
    record(
        &mut tx,
        actor,
        if created {
            "secrets.binding_created"
        } else {
            "secrets.binding_updated"
        },
        &row,
        if created { "created" } else { "updated" },
    )
    .await?;
    tx.commit().await.map_err(pg)?;
    Ok(json!({ "binding": view(&row), "created": created }))
}

/// Removes a binding. Variables that name it stop resolving, and say so.
///
/// # Errors
/// [`OneError::NotFound`] for an unknown binding.
pub(crate) async fn unbind(
    deps: &Deps,
    actor: &Actor,
    label_or_id: &str,
) -> Result<Value, OneError> {
    let mut tx = deps.pool.begin().await.map_err(pg)?;
    let Some(b) = find(&mut tx, actor.workspace, label_or_id, true).await? else {
        tx.rollback().await.map_err(pg)?;
        return Err(OneError::not_found("no such binding"));
    };
    // The credential goes with the binding: a removed binding keeps nothing that opens a door.
    sqlx::query(
        "UPDATE p_secrets.bindings
            SET deleted_at = now(), updated_at = now(), credential_sealed = NULL
          WHERE workspace_id = $1 AND id = $2",
    )
    .bind(actor.workspace.to_string())
    .bind(&b.id)
    .execute(&mut *tx)
    .await
    .map_err(pg)?;
    sqlx::query("DELETE FROM p_secrets.external_versions WHERE binding_id = $1")
        .bind(&b.id)
        .execute(&mut *tx)
        .await
        .map_err(pg)?;
    record(&mut tx, actor, "secrets.binding_removed", &b, "removed").await?;
    tx.commit().await.map_err(pg)?;
    Ok(json!({ "id": b.id, "label": b.label, "removed": true }))
}

/// The key names under a path of a bound manager (names only, for autocomplete).
///
/// # Errors
/// [`OneError::NotFound`] for an unknown binding; the manager's refusal.
pub(crate) async fn keys(
    deps: &Deps,
    actor: &Actor,
    label_or_id: &str,
    path: &str,
) -> Result<Value, OneError> {
    if !ever_one_secrets_api::config::valid_external_address(path, "k") {
        return Err(OneError::invalid("that is not a path in a secret manager"));
    }
    let b = {
        let mut conn = deps.pool.acquire().await.map_err(pg)?;
        find(&mut conn, actor.workspace, label_or_id, false).await?
    }
    .ok_or_else(|| OneError::not_found("no such binding"))?;
    let manager = manager(deps, &b.backend)?;
    let keys = manager
        .list_keys(&b.external(deps)?, path)
        .await
        .map_err(external_error)?;
    Ok(json!({ "binding": b.label, "path": path, "keys": keys }))
}

/// A manager's refusal as the person sees it: what is wrong with the reference, never the
/// manager's own words (they may quote an address or a policy).
pub(crate) fn external_error(e: SecretsError) -> OneError {
    match e {
        SecretsError::TokenUnavailable(why) => {
            OneError::invalid(format!("backend-token-unavailable: {why}"))
        }
        SecretsError::Unsupported(why) => OneError::invalid(format!("backend-unsupported: {why}")),
        SecretsError::Other(e) => e,
    }
}
