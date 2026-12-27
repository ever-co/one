//! Making and rotating generated values (spec 030 / H09 decision 14). A value is made once, when
//! its variable is created; `variables.rotate` (the variable's name typed to confirm) makes a
//! new one, which then counts as a configuration change like any other.

use std::sync::Arc;

use ever_one_core::OneError;
use ever_one_secrets_api::config::VariableKind;
use ever_one_secrets_api::{SLOT_ENVIRONMENT, SecretTarget, SecretValue, SecretsBackend};
use serde_json::{Value, json};

use crate::Deps;
use crate::generate::{Generated, Generator, SiblingKind};
use crate::ops::{self, Actor, SetOutcome};
use crate::vars::{self, Place, Variable, pg};

/// What a sibling row's `generator` column holds: whose sibling it is.
pub(crate) fn sibling_marker(of: &str, kind: SiblingKind) -> Value {
    json!({ "sibling_of": of, "role": match kind {
        SiblingKind::Public => "public",
        SiblingKind::Password => "password",
    } })
}

/// Whether `row` is the sibling `of` made (a person may have replaced it since: then it is theirs
/// and a rotation leaves it alone).
fn is_sibling_of(row: &Variable, of: &str) -> bool {
    row.generator
        .as_ref()
        .and_then(|g| g.get("sibling_of"))
        .and_then(Value::as_str)
        == Some(of)
}

/// The address a variable's own value lives at.
pub(crate) fn slot(actor: &Actor, id: &str) -> SecretTarget {
    SecretTarget {
        workspace: actor.workspace,
        project: None,
        actor: actor.principal.account(),
        slot: Some(id.to_owned()),
    }
}

fn backend_of(deps: &Deps, id: &str) -> Result<Arc<dyn SecretsBackend>, OneError> {
    deps.backends.get(id).ok_or_else(|| {
        OneError::NotConfigured(format!("the `{id}` secrets backend is not configured here"))
    })
}

/// Makes a generator's value. A token is signed with the current value of the variable its
/// generator names, which must be a secret or generated variable at the same place.
pub(crate) async fn make(
    deps: &Deps,
    actor: &Actor,
    place: &Place,
    generator: &Generator,
) -> Result<Generated, OneError> {
    let signing = match generator.signing_secret() {
        None => None,
        Some(name) => Some(signing_value(deps, actor, place, name).await?),
    };
    // Key generation and bcrypt take from milliseconds to seconds of processor time: off the
    // request's worker.
    let generator = generator.clone();
    tokio::task::spawn_blocking(move || {
        generator.generate(signing.as_ref(), time::OffsetDateTime::now_utc())
    })
    .await
    .map_err(|e| OneError::Internal(format!("secrets: generating a value: {e}")))?
}

async fn signing_value(
    deps: &Deps,
    actor: &Actor,
    place: &Place,
    name: &str,
) -> Result<SecretValue, OneError> {
    let refused = || {
        OneError::invalid(format!(
            "invalid-generator: `{name}` must be a secret or generated variable with a value at \
             the same place"
        ))
    };
    let key = {
        let mut conn = deps.pool.acquire().await.map_err(pg)?;
        vars::by_name(&mut conn, actor.workspace, place, name, false).await?
    }
    .filter(|v| matches!(v.kind, VariableKind::Secret | VariableKind::Generated))
    .ok_or_else(refused)?;
    let backend = backend_of(deps, key.backend.as_deref().ok_or_else(refused)?)?;
    backend
        .resolve(
            &slot(actor, &key.id),
            SLOT_ENVIRONMENT,
            std::slice::from_ref(&key.name),
        )
        .await
        .map_err(ops::backend_error)?
        .remove(&key.name)
        .ok_or_else(refused)
}

/// Rotates a generated variable: a new value in its backend, the row's version bumped, its
/// sibling (a key pair's public key, an htpasswd line's password) remade with it.
///
/// # Errors
/// [`OneError::Invalid`] unless `confirm` is the variable's name, or for a variable that is not
/// generated; [`OneError::Conflict`] when the variable changed meanwhile.
#[allow(
    clippy::too_many_lines,
    reason = "the backend writes and the rows' transaction are one operation"
)]
pub(crate) async fn rotate(
    deps: &Deps,
    actor: &Actor,
    id: &str,
    confirm: &str,
) -> Result<SetOutcome, OneError> {
    let v = {
        let mut conn = deps.pool.acquire().await.map_err(pg)?;
        vars::by_id(&mut conn, actor.workspace, id, false).await?
    }
    .ok_or_else(|| OneError::not_found("no such variable"))?;
    if v.kind != VariableKind::Generated {
        return Err(OneError::invalid(format!(
            "not-generated: `{}` is a {} variable; only generated values rotate (set a secret's \
             new value with `variables.set`)",
            v.name,
            v.kind.as_str()
        )));
    }
    if confirm != v.name {
        return Err(OneError::invalid(format!(
            "confirm-mismatch: type the variable's name (`{}`) to rotate it",
            v.name
        )));
    }
    let generator = Generator::parse(
        v.generator
            .as_ref()
            .ok_or_else(|| OneError::internal("a generated variable without its generator"))?,
    )?;
    let backend_id = v
        .backend
        .clone()
        .ok_or_else(|| OneError::internal("a generated variable without a backend"))?;
    let backend = backend_of(deps, &backend_id)?;
    let made = make(deps, actor, &v.place, &generator).await?;

    // The sibling this variable made, if it is still its own.
    let sibling = match &made.sibling {
        None => None,
        Some((kind, value)) => {
            let mut conn = deps.pool.acquire().await.map_err(pg)?;
            vars::by_name(
                &mut conn,
                actor.workspace,
                &v.place,
                &kind.name(&v.name),
                false,
            )
            .await?
            .filter(|row| is_sibling_of(row, &v.id))
            .map(|row| (row, *kind, value))
        }
    };

    // Values go to the backend first (no transaction is held across a backend call).
    let version = backend
        .set_versioned(&slot(actor, &v.id), SLOT_ENVIRONMENT, &v.name, &made.value)
        .await
        .map_err(ops::backend_error)?;
    let mut resealed = None;
    let mut sibling_version = None;
    if let Some((row, kind, value)) = &sibling {
        match kind {
            SiblingKind::Password => {
                let b = backend_of(deps, row.backend.as_deref().unwrap_or(&backend_id))?;
                sibling_version = b
                    .set_versioned(&slot(actor, &row.id), SLOT_ENVIRONMENT, &row.name, value)
                    .await
                    .map_err(ops::backend_error)?;
            }
            SiblingKind::Public => {
                resealed = Some(
                    deps.sealer
                        .seal_str(value.expose(), &vars::value_aad(&row.id))
                        .map_err(|e| {
                            OneError::Internal(format!("secrets: sealing a value: {e}"))
                        })?,
                );
            }
        }
    }

    let account = actor.account();
    let mut tx = deps.pool.begin().await.map_err(pg)?;
    let current = vars::by_id(&mut tx, actor.workspace, &v.id, true).await?;
    if current.as_ref().map(|c| c.version) != Some(v.version) {
        tx.rollback().await.map_err(pg)?;
        return Err(OneError::Conflict(format!(
            "changed-meanwhile: `{}` was changed or removed while it was being rotated; read it \
             and rotate it again",
            v.name
        )));
    }
    vars::touch(
        &mut tx,
        actor.workspace,
        &v.id,
        None,
        version.as_deref(),
        account.as_deref(),
    )
    .await?;
    let row = vars::by_id(&mut tx, actor.workspace, &v.id, false)
        .await?
        .ok_or_else(|| OneError::internal("the variable vanished"))?;
    ops::record_change(&mut tx, actor, "variable.rotated", &row, "rotated").await?;
    if let Some((sibling_row, _, _)) = &sibling {
        vars::touch(
            &mut tx,
            actor.workspace,
            &sibling_row.id,
            resealed.as_deref(),
            sibling_version.as_deref(),
            account.as_deref(),
        )
        .await?;
        if let Some(after) = vars::by_id(&mut tx, actor.workspace, &sibling_row.id, false).await? {
            ops::record_change(&mut tx, actor, "variable.updated", &after, "updated").await?;
        }
    }
    tx.commit().await.map_err(pg)?;
    Ok(SetOutcome {
        variable: ops::view(deps, &row, true)?,
        created: false,
        also: Vec::new(),
        warnings: Vec::new(),
    })
}
