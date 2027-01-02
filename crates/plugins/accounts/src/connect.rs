//! Connect, verify and disconnect (spec 081 plan §5.1, §5.6).
//!
//! **Connect** checks the input, verifies the credential with the provider and probes one page of
//! each kind it lists (read calls only), all **before anything is saved**: a refused credential
//! writes nothing. Then a `pending` row (short transaction), the credential's fields to the
//! configured secrets backend at `<workspace>/<acc_…>/_/<field>`, and one transaction that turns
//! the row `ok` with its event and audit row (field names only). A crash between the two leaves a
//! `pending` row that `accounts.prune` removes with its addresses. Last, the first scan through
//! `discovery.scan`, as the person.
//!
//! No transaction is open across a provider or backend call, and the
//! credential exists only in this call's memory.

use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::{Duration, Instant};

use ever_one_account_api::{
    AccountCx, AccountError, AccountProvider, ConnectMethod, Credential, Method, SecretValue,
    Verified,
};
use ever_one_core::{OneError, Principal, WorkspaceId};
use ever_one_plugin_api::ActionContext;
use ever_one_secrets_api::{SLOT_ENVIRONMENT, SecretTarget, SecretsBackend, SecretsError};
use serde_json::{Value, json};

use crate::errors::{self, Reason};
use crate::store::{self, Connection, pg};
use crate::{Deps, ids};

/// The largest value of one field.
pub(crate) const MAX_FIELD_BYTES: usize = 16 * 1024;
/// The largest credential, all fields together.
pub(crate) const MAX_CREDENTIAL_BYTES: usize = 64 * 1024;
/// How long verification may take.
const VERIFY_TIMEOUT: Duration = Duration::from_secs(15);
/// How long the probes may take together.
const PROBES_TIMEOUT: Duration = Duration::from_secs(20);
/// Probes run at once.
const PROBES_AT_ONCE: usize = 4;
/// Connects per workspace per minute.
pub(crate) const CONNECTS_PER_MINUTE: i32 = 10;
/// The longest connection name.
const MAX_NAME: usize = 100;

/// Where a connection's field lives in the backend.
pub(crate) fn target(workspace: WorkspaceId, connection: &str) -> SecretTarget {
    SecretTarget {
        workspace,
        project: None,
        actor: None,
        slot: Some(connection.to_owned()),
    }
}

/// The backend a connection's credential lives in.
pub(crate) fn backend_of(deps: &Deps, id: &str) -> Result<Arc<dyn SecretsBackend>, OneError> {
    deps.backends.get(id).ok_or_else(|| {
        errors::refuse(
            Reason::BackendFailed,
            &format!("the `{id}` secrets backend is not configured here"),
        )
    })
}

/// Opens the stored credential of `connection` (in memory, for one call).
///
/// # Errors
/// [`Reason::BackendFailed`] when the backend cannot answer or a field is missing.
pub(crate) async fn open(deps: &Deps, connection: &Connection) -> Result<Credential, OneError> {
    let backend = backend_of(deps, &connection.credential_backend)?;
    let workspace = connection.workspace()?;
    let values = backend
        .resolve(
            &target(workspace, &connection.id),
            SLOT_ENVIRONMENT,
            &connection.credential_fields,
        )
        .await
        .map_err(|e| {
            tracing::warn!(connection = %connection.id, code = e.code(),
                "accounts: the backend could not open a credential");
            errors::refuse(Reason::BackendFailed, "the credential could not be read")
        })?;
    let mut credential = Credential::new();
    for field in &connection.credential_fields {
        let value = values.get(field).cloned().ok_or_else(|| {
            errors::refuse(
                Reason::BackendFailed,
                &format!("the credential's field `{field}` is missing from its backend"),
            )
        })?;
        credential.insert(field, value);
    }
    credential.bind_external_id(&connection.external_id);
    Ok(credential)
}

/// Removes every field of a connection's credential from its backend, versions included. Answers
/// whether every field is gone.
///
/// A backend that answers `Unsupported` (it cannot remove the versions it keeps; the boot check
/// refuses such a `credential_backend`, but an older connection may name another backend) has the
/// field's current value deleted, so nothing reads it any more, and the field still counts as
/// **not** erased: the connection is never said to be rid of its credential while versions of it
/// remain, and the prune job keeps trying (and logging).
pub(crate) async fn erase(deps: &Deps, connection: &Connection) -> bool {
    let Ok(backend) = backend_of(deps, &connection.credential_backend) else {
        tracing::warn!(connection = %connection.id, backend = %connection.credential_backend,
            "accounts: the credential's backend is gone; its addresses stay until it is back");
        return false;
    };
    let Ok(workspace) = connection.workspace() else {
        return false;
    };
    let address = target(workspace, &connection.id);
    let mut all = true;
    for field in &connection.credential_fields {
        match backend.erase(&address, SLOT_ENVIRONMENT, field).await {
            Ok(_) => {}
            Err(SecretsError::Unsupported(_)) => {
                let deleted = backend.delete(&address, SLOT_ENVIRONMENT, field).await;
                tracing::warn!(connection = %connection.id, field = %field,
                    backend = %connection.credential_backend,
                    current_value_deleted = deleted.is_ok(),
                    "accounts: the backend cannot erase every version of a credential field; \
                     the connection is not marked erased");
                all = false;
            }
            Err(e) => {
                tracing::warn!(connection = %connection.id, field = %field, code = e.code(),
                    "accounts: a credential field could not be erased; the prune job retries");
                all = false;
            }
        }
    }
    all
}

/// Undoes a connect that failed after its `pending` row: the credential's addresses are erased,
/// and the row is deleted only when they are gone. Otherwise the row stays `pending`, so
/// `accounts.prune` finds the addresses again and retries (a row deleted first would leave a
/// credential nothing points at). Tested end to end with a backend that refuses erases
/// (`a_failed_connect_keeps_its_row_until_its_credential_is_erased`).
pub(crate) async fn undo_pending(deps: &Deps, workspace: WorkspaceId, id: &str) {
    let Ok(mut conn) = deps.pool.acquire().await else {
        tracing::warn!(connection = %id, "accounts: a failed connect is left for the prune job");
        return;
    };
    let Ok(Some(pending)) = store::connection(&mut conn, workspace, id).await else {
        return;
    };
    drop(conn);
    if pending.state != "pending" {
        return;
    }
    if erase(deps, &pending).await {
        let _ =
            sqlx::query("DELETE FROM p_accounts.connections WHERE id = $1 AND state = 'pending'")
                .bind(id)
                .execute(&deps.pool)
                .await;
    } else {
        tracing::warn!(connection = %id,
            "accounts: a failed connect's credential could not be erased; the prune job retries");
    }
}

/// The context of one provider call.
pub(crate) fn cx<'a>(
    workspace: WorkspaceId,
    connection: &'a str,
    credential: &'a Credential,
    within: Duration,
) -> AccountCx<'a> {
    AccountCx {
        workspace,
        connection,
        credential,
        deadline: Instant::now() + within,
    }
}

/// `accounts.providers`: the installed providers, how each connects and what it lists.
pub(crate) fn providers(deps: &Deps) -> Value {
    let all: Vec<Value> = deps
        .providers
        .all()
        .iter()
        .map(|p| {
            json!({
                "id": p.id(),
                "title": p.title(),
                "family": p.family().as_str(),
                "source_kind": p.source_kind(),
                "methods": p.connect_methods(),
                "kinds": p.capabilities(),
                "rate_budget": p.rate_budget(),
            })
        })
        .collect();
    let previews: Vec<_> = deps
        .previews
        .all()
        .iter()
        .map(|p| json!({"id": p.id(), "title": p.title()}))
        .collect();
    json!({ "providers": all, "previews": previews })
}

/// What the probes found: the kinds the credential reads, the ones it may not, and the kinds
/// whose probe failed in another way (readable, noted).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct Probed {
    pub(crate) readable: Vec<String>,
    pub(crate) missing: Vec<String>,
    pub(crate) failed: Vec<String>,
    pub(crate) calls: i32,
}

/// Verifies `credential` (15 s), then probes one page of each kind the provider lists (by four,
/// 20 s in all). Keep the request count on failures too, including a refused token.
pub(crate) async fn check(
    provider: &Arc<dyn AccountProvider>,
    workspace: WorkspaceId,
    connection: &str,
    credential: &mut Credential,
) -> Result<(Verified, Probed), (AccountError, String, i32)> {
    let read_cost = store::read_cost(provider.as_ref());
    let clean = |credential: &Credential, e: AccountError, calls: i32| {
        let text = credential.redact(&e.to_string());
        (e, text, calls)
    };
    let verified = match tokio::time::timeout(
        VERIFY_TIMEOUT,
        provider.verify(&cx(workspace, connection, credential, VERIFY_TIMEOUT)),
    )
    .await
    {
        Ok(Ok(verified)) => verified,
        Ok(Err(e)) => return Err(clean(credential, e, read_cost)),
        Err(_) => {
            return Err(clean(
                credential,
                AccountError::Transient("the provider did not answer in time".into()),
                read_cost,
            ));
        }
    };
    // Pin first probes too. A saved binding takes precedence. Providers with a stable
    // identity on every response can check it, even when a token has been rotated.
    credential.bind_external_id(&verified.external_id);
    let credential = &*credential;
    let kinds = provider.capabilities();
    let started = Instant::now();
    let mut probed = Probed {
        calls: read_cost,
        ..Probed::default()
    };
    for batch in kinds.chunks(PROBES_AT_ONCE) {
        let left = PROBES_TIMEOUT.saturating_sub(started.elapsed());
        let answers = futures_util::future::join_all(batch.iter().map(|kind| {
            let provider = provider.clone();
            async move {
                let answer = tokio::time::timeout(
                    left,
                    provider.list(&cx(workspace, connection, credential, left), kind, None),
                )
                .await;
                (*kind, answer)
            }
        }))
        .await;
        // join_all already started every probe in this batch. A refusal in the
        // first response must not hide requests made for the remaining kinds.
        for (kind, answer) in &answers {
            let reserved = store::inventory_read_cost(provider.as_ref(), kind, None);
            let used = match answer {
                Ok(Ok(page)) => i32::try_from(page.calls).unwrap_or(i32::MAX).max(reserved),
                _ => reserved,
            };
            probed.calls = probed.calls.saturating_add(used);
        }
        for (kind, answer) in answers {
            match answer {
                Ok(Ok(_)) => probed.readable.push(kind.to_owned()),
                Ok(Err(AccountError::Unauthorized(why))) => {
                    return Err(clean(
                        credential,
                        AccountError::Unauthorized(why),
                        probed.calls,
                    ));
                }
                Ok(Err(AccountError::Forbidden { .. } | AccountError::Unsupported(_))) => {
                    probed.missing.push(kind.to_owned());
                }
                Ok(Err(_)) | Err(_) => {
                    probed.readable.push(kind.to_owned());
                    probed.failed.push(kind.to_owned());
                }
            }
        }
    }
    Ok((verified, probed))
}

/// What `accounts.connect` takes. Not `Debug`: its fields hold secrets.
#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct ConnectInput {
    pub(crate) provider: String,
    #[serde(default)]
    pub(crate) name: Option<String>,
    #[serde(default)]
    pub(crate) method: Option<String>,
    pub(crate) fields: BTreeMap<String, String>,
}

/// The method `input` names (or the provider's first), checked against the fields given: every
/// declared field present and not empty, none undeclared, each within the size limits.
fn credential_of(
    provider: &dyn AccountProvider,
    input: ConnectInput,
) -> Result<(ConnectMethod, Credential, Option<String>), OneError> {
    let methods = provider.connect_methods();
    let method = match input.method.as_deref() {
        None => methods.first().copied(),
        Some(name) => {
            Method::parse(name).and_then(|m| methods.iter().find(|c| c.method == m).copied())
        }
    }
    .ok_or_else(|| {
        errors::invalid(&format!(
            "`{}` connects with {}",
            provider.id(),
            methods
                .iter()
                .map(|m| m.method.as_str())
                .collect::<Vec<_>>()
                .join(", ")
        ))
    })?;
    let mut total = 0;
    for (name, value) in &input.fields {
        if !method.fields.iter().any(|f| f.name == name) {
            return Err(errors::invalid(&format!(
                "`{name}` is not a field of the {} method",
                method.method.as_str()
            )));
        }
        if value.len() > MAX_FIELD_BYTES {
            return Err(errors::invalid(&format!("`{name}` is larger than 16 KiB")));
        }
        total += value.len();
    }
    if total > MAX_CREDENTIAL_BYTES {
        return Err(errors::invalid("the credential is larger than 64 KiB"));
    }
    let mut credential = Credential::new();
    for field in method.fields {
        let value = input
            .fields
            .get(field.name)
            .filter(|v| !v.trim().is_empty())
            .ok_or_else(|| errors::invalid(&format!("`{}` is required", field.name)))?;
        credential.insert(field.name, SecretValue::new(value.clone()));
    }
    let name = input
        .name
        .map(|n| n.trim().to_owned())
        .filter(|n| !n.is_empty());
    if let Some(name) = &name
        && (name.chars().count() > MAX_NAME || name.chars().any(char::is_control))
    {
        return Err(errors::invalid("`name` is 1 to 100 printable characters"));
    }
    Ok((method, credential, name))
}

/// The person's account id, for `created_by`.
fn account_of(principal: &Principal) -> Option<String> {
    principal.account().map(|a| a.to_string())
}

/// The same request limit covers both persistent and ephemeral credential checks.
pub(crate) async fn check_limit(deps: &Deps, workspace: WorkspaceId) -> Result<(), OneError> {
    let mut conn = deps.pool.acquire().await.map_err(pg)?;
    let within = ever_one_auth::rate::hit(
        &mut conn,
        &format!("accounts:connect:{workspace}"),
        60,
        CONNECTS_PER_MINUTE,
        time::OffsetDateTime::now_utc(),
    )
    .await
    .map_err(OneError::from)?;
    if !within {
        return Err(errors::refuse(
            Reason::ConnectRateLimited,
            "at most 10 connects or previews a minute per workspace. Try again in a minute",
        ));
    }
    Ok(())
}

/// `accounts.connect` (plan §5.1 steps 1–7).
#[allow(
    clippy::too_many_lines,
    reason = "the seven steps of a connect, read top to bottom"
)]
pub(crate) async fn connect(
    deps: &Deps,
    cx_action: &ActionContext,
    input: ConnectInput,
) -> Result<Value, OneError> {
    let workspace = cx_action.workspace;
    let provider = deps
        .providers
        .get(&input.provider)
        .ok_or_else(|| errors::invalid(&format!("no account provider `{}`", input.provider)))?;
    let (method, mut credential, name) = credential_of(provider.as_ref(), input)?;

    check_limit(deps, workspace).await?;

    // 2–3. Verify and probe, nothing written yet.
    let id = ids::connection();
    let (verified, probed) = check(&provider, workspace, &id, &mut credential)
        .await
        .map_err(|(e, clean, _)| errors::from_provider(&e, &clean))?;
    if probed.readable.is_empty() {
        return Err(errors::refuse(
            Reason::NothingReadable,
            "the credential may read none of what this provider lists; see the scopes it needs",
        ));
    }
    let name = name.unwrap_or_else(|| {
        if verified.external_name.is_empty() {
            provider.title().to_owned()
        } else {
            verified.external_name.chars().take(MAX_NAME).collect()
        }
    });
    // Already connected here: refused before anything is written.
    let taken: Option<String> = sqlx::query_scalar(
        "SELECT id FROM p_accounts.connections
          WHERE workspace_id = $1 AND provider = $2 AND external_id = $3
            AND disconnected_at IS NULL AND state <> 'pending'",
    )
    .bind(workspace.to_string())
    .bind(provider.id())
    .bind(&verified.external_id)
    .fetch_optional(&deps.pool)
    .await
    .map_err(pg)?;
    if let Some(taken) = taken {
        return Err(errors::refuse(
            Reason::AlreadyConnected,
            &format!("this account is connected already as `{taken}`"),
        ));
    }

    // 4. The pending row (the backend is checked first, so a missing one leaves no row).
    let backend = backend_of(deps, &deps.settings.credential_backend)?;
    let fields: Vec<String> = credential.names().into_iter().map(str::to_owned).collect();
    sqlx::query(
        "INSERT INTO p_accounts.connections
            (id, workspace_id, provider, family, name, method, credential_backend,
             credential_fields, external_id, external_name, created_by)
         VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11)",
    )
    .bind(&id)
    .bind(workspace.to_string())
    .bind(provider.id())
    .bind(provider.family().as_str())
    .bind(&name)
    .bind(method.method.as_str())
    .bind(&deps.settings.credential_backend)
    .bind(&fields)
    .bind(verified.external_id.chars().take(200).collect::<String>())
    .bind(verified.external_name.chars().take(200).collect::<String>())
    .bind(account_of(&cx_action.principal))
    .execute(&deps.pool)
    .await
    .map_err(pg)?;

    // 5. The credential, field by field, at the connection's own address.
    let address = target(workspace, &id);
    for (field, value) in credential.fields() {
        if let Err(e) = backend.set(&address, SLOT_ENVIRONMENT, field, value).await {
            tracing::warn!(connection = %id, field, code = e.code(),
                "accounts: the backend refused a credential field");
            undo_pending(deps, workspace, &id).await;
            return Err(errors::refuse(
                Reason::BackendFailed,
                "the secrets backend did not take the credential",
            ));
        }
    }

    // 6. `ok`, its event and its audit row, in one transaction.
    let mut tx = deps.pool.begin().await.map_err(pg)?;
    let updated = sqlx::query(sqlx::AssertSqlSafe(format!(
        "UPDATE p_accounts.connections
            SET state = 'ok', verified_at = now(), updated_at = now(),
                kinds_readable = $3, kinds_missing = $4,
                last_error = CASE WHEN cardinality($5::text[]) > 0
                                  THEN 'probe_failed: ' || array_to_string($5, ', ') END
          WHERE workspace_id = $1 AND id = $2 AND state = 'pending'
         RETURNING {}",
        store::COLUMNS
    )))
    .bind(workspace.to_string())
    .bind(&id)
    .bind(&probed.readable)
    .bind(&probed.missing)
    .bind(&probed.failed)
    .fetch_one(&mut *tx)
    .await;
    let row = match updated {
        Ok(row) => row,
        Err(e) => {
            drop(tx);
            // Another connect of the same account won the race: undo this one.
            undo_pending(deps, workspace, &id).await;
            if let sqlx::Error::Database(db) = &e
                && db.code().as_deref() == Some("23505")
            {
                return Err(errors::refuse(
                    Reason::AlreadyConnected,
                    "this account was connected at the same moment",
                ));
            }
            return Err(pg(e));
        }
    };
    let connection = Connection::from_row(&row).map_err(pg)?;
    store::announce(&mut tx, workspace, "accounts.connected", &connection).await?;
    store::audit(
        &mut tx,
        &cx_action.principal,
        workspace,
        "accounts.connect",
        &connection.id,
        json!({
            "provider": connection.provider,
            "method": connection.method,
            "fields": connection.credential_fields,
            "backend": connection.credential_backend,
            "kinds_readable": connection.kinds_readable,
            "kinds_missing": connection.kinds_missing,
        }),
    )
    .await?;
    tx.commit().await.map_err(pg)?;
    store::count(&deps.pool, &connection.id, probed.calls).await?;
    tracing::info!(connection = %connection.id, provider = %connection.provider,
        fields = ?connection.credential_fields, "accounts: connected");

    // 7. The first scan, as the person (H59's `first_scan`).
    let first_scan = crate::scan::ask_discovery(deps, cx_action, &connection).await;
    let mut view = connection.view();
    view["first_scan"] = first_scan;
    Ok(view)
}

/// The connection `id` of the action's workspace, or 404.
pub(crate) async fn found(
    deps: &Deps,
    workspace: WorkspaceId,
    id: &str,
) -> Result<Connection, OneError> {
    if !ids::valid(id, ids::CONNECTION) {
        return Err(OneError::not_found(format!("connection `{id}`")));
    }
    let mut conn = deps.pool.acquire().await.map_err(pg)?;
    store::connection(&mut conn, workspace, id)
        .await?
        .filter(|c| c.state != "pending")
        .ok_or_else(|| OneError::not_found(format!("connection `{id}`")))
}

/// The outcome of checking a stored credential again.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Outcome {
    /// It works and reads what it read before (or more).
    Ok,
    /// It works and lost a kind.
    Degraded,
    /// The provider refused it.
    Revoked,
    /// The provider or the backend could not answer; nothing changes.
    Unavailable(String),
}

/// How a verification's calls reach the connection's hourly count.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Calls {
    /// Counted once made (`accounts.verify`, a person's).
    CountAfter,
    /// Taken from the budget before the verification ran (the nightly run): not counted again.
    Reserved,
}

/// Verifies a stored connection again (plan §5.1: `accounts.verify` and the nightly
/// `accounts.verify_all`) and records the outcome; `principal` is who asked.
pub(crate) async fn reverify(
    deps: &Deps,
    principal: &Principal,
    connection: &Connection,
    calls: Calls,
) -> Result<(Outcome, Connection), OneError> {
    let workspace = connection.workspace()?;
    let provider = deps.providers.get(&connection.provider).ok_or_else(|| {
        errors::refuse(
            Reason::ProviderUnavailable,
            &format!("the `{}` provider is not installed", connection.provider),
        )
    })?;
    let mut credential = open(deps, connection).await?;
    let checked = check(&provider, workspace, &connection.id, &mut credential).await;
    let counted = if calls == Calls::CountAfter {
        let attempted = match &checked {
            Ok((_, probes)) => probes.calls,
            Err((_, _, attempted)) => *attempted,
        };
        store::count(&deps.pool, &connection.id, attempted).await
    } else {
        Ok(())
    };
    let outcome = match checked {
        Ok((_, probed)) => {
            counted?;
            let lost = connection
                .kinds_readable
                .iter()
                .any(|k| !probed.readable.contains(k));
            let state = if lost || probed.readable.is_empty() {
                "degraded"
            } else {
                "ok"
            };
            let mut tx = deps.pool.begin().await.map_err(pg)?;
            let row = sqlx::query(sqlx::AssertSqlSafe(format!(
                "UPDATE p_accounts.connections
                    SET state = $3, verified_at = now(), updated_at = now(),
                        kinds_readable = $4, kinds_missing = $5, last_error = NULL
                  WHERE workspace_id = $1 AND id = $2 AND state <> 'disconnected'
                 RETURNING {}",
                store::COLUMNS
            )))
            .bind(workspace.to_string())
            .bind(&connection.id)
            .bind(state)
            .bind(&probed.readable)
            .bind(&probed.missing)
            .fetch_optional(&mut *tx)
            .await
            .map_err(pg)?;
            let Some(row) = row else {
                return Err(errors::refuse(
                    Reason::Disconnected,
                    "the connection was disconnected",
                ));
            };
            let updated = Connection::from_row(&row).map_err(pg)?;
            let event = if state == "ok" {
                "accounts.verified"
            } else {
                "accounts.degraded"
            };
            store::announce(&mut tx, workspace, event, &updated).await?;
            store::audit(
                &mut tx,
                principal,
                workspace,
                "accounts.verify",
                &updated.id,
                json!({ "state": state, "kinds_readable": updated.kinds_readable,
                        "kinds_missing": updated.kinds_missing }),
            )
            .await?;
            tx.commit().await.map_err(pg)?;
            return Ok((
                if state == "ok" {
                    Outcome::Ok
                } else {
                    Outcome::Degraded
                },
                updated,
            ));
        }
        Err((AccountError::Unauthorized(_), _, _)) => Outcome::Revoked,
        Err((_, clean, _)) => Outcome::Unavailable(clean),
    };
    // A failed budget write must not leave a refused credential usable.
    let updated = if matches!(outcome, Outcome::Revoked) {
        revoke(deps, principal, connection).await?
    } else {
        connection.clone()
    };
    counted?;
    Ok((outcome, updated))
}

/// [`revoke`]'s `UPDATE`, without its `RETURNING` (`$1` the workspace, `$2` the connection).
/// The lend's race e2e runs this statement as it is, so the row lock it
/// holds is the one a revocation takes.
pub(crate) const REVOKE: &str = "UPDATE p_accounts.connections
    SET state = 'revoked', updated_at = now(),
        last_error = 'credential_refused: the provider refused the credential'
  WHERE workspace_id = $1 AND id = $2 AND state IN ('ok', 'degraded', 'revoked')";

/// [`disconnect`]'s `UPDATE`, without its `RETURNING` (`$1` the workspace, `$2` the connection,
/// `$3` the account that disconnects it). The lend's e2e runs it as it is, as [`REVOKE`].
pub(crate) const DISCONNECT: &str = "UPDATE p_accounts.connections
    SET state = 'disconnected', updated_at = now(), disconnected_at = now(),
        disconnected_by = $3
  WHERE workspace_id = $1 AND id = $2 AND state <> 'disconnected'";

/// Marks a connection `revoked` (the provider refused its credential) with its event, an audit
/// row and a notification to the person who connected it; scans stop.
pub(crate) async fn revoke(
    deps: &Deps,
    principal: &Principal,
    connection: &Connection,
) -> Result<Connection, OneError> {
    let workspace = connection.workspace()?;
    let mut tx = deps.pool.begin().await.map_err(pg)?;
    let row = sqlx::query(sqlx::AssertSqlSafe(format!(
        "{REVOKE} RETURNING {}",
        store::COLUMNS
    )))
    .bind(workspace.to_string())
    .bind(&connection.id)
    .fetch_optional(&mut *tx)
    .await
    .map_err(pg)?;
    let Some(row) = row else {
        return Ok(connection.clone());
    };
    let updated = Connection::from_row(&row).map_err(pg)?;
    // Told once: only when it was not revoked already.
    if connection.state != "revoked" {
        store::announce(&mut tx, workspace, "accounts.revoked", &updated).await?;
        store::audit(
            &mut tx,
            principal,
            workspace,
            "accounts.revoked",
            &updated.id,
            json!({ "provider": updated.provider }),
        )
        .await?;
        if let Some(creator) = &updated.created_by {
            store::notify(
                &mut tx,
                workspace,
                creator,
                &format!("{} stopped working", updated.name),
                "The provider refused its credential. Connect it again with a new credential.",
                &format!("/accounts/{}", updated.id),
            )
            .await?;
        }
    }
    tx.commit().await.map_err(pg)?;
    Ok(updated)
}

/// `accounts.disconnect` (plan §5.6): the connection is `disconnected` (event, audit) in one
/// transaction, then each field is erased from the backend, versions included. Items, adopted
/// servers and imports stay.
pub(crate) async fn disconnect(
    deps: &Deps,
    cx_action: &ActionContext,
    id: &str,
) -> Result<Value, OneError> {
    let workspace = cx_action.workspace;
    let connection = found(deps, workspace, id).await?;
    if connection.state == "disconnected" {
        return Err(errors::refuse(
            Reason::Disconnected,
            "the connection was disconnected already",
        ));
    }
    let mut tx = deps.pool.begin().await.map_err(pg)?;
    let row = sqlx::query(sqlx::AssertSqlSafe(format!(
        "{DISCONNECT} RETURNING {}",
        store::COLUMNS
    )))
    .bind(workspace.to_string())
    .bind(id)
    .bind(account_of(&cx_action.principal))
    .fetch_optional(&mut *tx)
    .await
    .map_err(pg)?;
    let Some(row) = row else {
        return Err(errors::refuse(
            Reason::Disconnected,
            "the connection was disconnected already",
        ));
    };
    let updated = Connection::from_row(&row).map_err(pg)?;
    store::announce(&mut tx, workspace, "accounts.disconnected", &updated).await?;
    store::audit(
        &mut tx,
        &cx_action.principal,
        workspace,
        "accounts.disconnect",
        &updated.id,
        json!({ "provider": updated.provider, "fields": updated.credential_fields }),
    )
    .await?;
    tx.commit().await.map_err(pg)?;
    let erased = mark_erased(deps, &updated).await?;
    tracing::info!(connection = %updated.id, erased, "accounts: disconnected");
    let mut view = store::connection(&mut *deps.pool.acquire().await.map_err(pg)?, workspace, id)
        .await?
        .map_or_else(|| updated.view(), |c| c.view());
    view["credential_erased"] = Value::Bool(erased);
    Ok(view)
}

/// Erases a disconnected connection's credential and records when; answers whether every field
/// is gone (the prune job retries the others).
pub(crate) async fn mark_erased(deps: &Deps, connection: &Connection) -> Result<bool, OneError> {
    let erased = erase(deps, connection).await;
    if erased {
        sqlx::query(
            "UPDATE p_accounts.connections SET credential_erased_at = now()
              WHERE id = $1 AND credential_erased_at IS NULL",
        )
        .bind(&connection.id)
        .execute(&deps.pool)
        .await
        .map_err(pg)?;
    }
    Ok(erased)
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;
    use std::sync::Arc;

    use ever_one_account_api::{
        AccountCx, AccountError, AccountProvider, ConnectMethod, Credential, Described, Family,
        Field, ListPage, Method, RateBudget, Verified,
    };

    use super::{ConnectInput, WorkspaceId, check, credential_of};

    struct Two;

    const TOKEN: &[Field] = &[Field {
        name: "token",
        label: "Token",
        secret: true,
        multiline: false,
        help: "",
    }];
    const PAIR: &[Field] = &[
        Field {
            name: "key_id",
            label: "Key id",
            secret: false,
            multiline: false,
            help: "",
        },
        Field {
            name: "secret",
            label: "Secret",
            secret: true,
            multiline: false,
            help: "",
        },
    ];

    #[async_trait::async_trait]
    impl AccountProvider for Two {
        fn id(&self) -> &'static str {
            "two"
        }
        fn source_kind(&self) -> &'static str {
            "account.two"
        }
        fn title(&self) -> &'static str {
            "Two"
        }
        fn family(&self) -> Family {
            Family::Cloud
        }
        fn connect_methods(&self) -> Vec<ConnectMethod> {
            vec![
                ConnectMethod {
                    method: Method::Token,
                    fields: TOKEN,
                    scopes: "",
                },
                ConnectMethod {
                    method: Method::KeyPair,
                    fields: PAIR,
                    scopes: "",
                },
            ]
        }
        fn capabilities(&self) -> Vec<&'static str> {
            vec!["cloud.server"]
        }
        fn read_cost(&self) -> u32 {
            2
        }
        fn inventory_read_cost(&self, kind: &str, page: Option<&str>) -> u32 {
            assert!(page.is_none());
            assert_eq!(kind, "cloud.server");
            3
        }
        fn rate_budget(&self) -> RateBudget {
            RateBudget {
                per_hour: 10,
                burst: 1,
            }
        }
        async fn verify(&self, cx: &AccountCx<'_>) -> Result<Verified, AccountError> {
            if cx.credential.get("token").is_none() {
                return Err(AccountError::Unauthorized("missing fixture token".into()));
            }
            Ok(Verified {
                external_id: "fixture-one".into(),
                ..Verified::default()
            })
        }
        async fn list(
            &self,
            cx: &AccountCx<'_>,
            _kind: &str,
            _page: Option<&str>,
        ) -> Result<ListPage, AccountError> {
            assert!(cx.credential.external_id().is_some());
            if cx.credential.get("denied").is_some() {
                return Err(AccountError::Unauthorized("refused probe".into()));
            }
            Ok(ListPage::default())
        }
        async fn describe(
            &self,
            _cx: &AccountCx<'_>,
            _kind: &str,
            _native_id: &str,
            _values: bool,
        ) -> Result<Described, AccountError> {
            Err(AccountError::NotFound)
        }
    }

    fn input(method: Option<&str>, fields: &[(&str, &str)]) -> ConnectInput {
        ConnectInput {
            provider: "two".into(),
            name: None,
            method: method.map(str::to_owned),
            fields: fields
                .iter()
                .map(|(k, v)| ((*k).to_owned(), (*v).to_owned()))
                .collect::<BTreeMap<_, _>>(),
        }
    }

    #[test]
    fn fields_are_checked_against_the_method() {
        let (method, credential, _) = credential_of(&Two, input(None, &[("token", "t")])).unwrap();
        assert_eq!(method.method, Method::Token, "the first method by default");
        assert_eq!(credential.names(), vec!["token"]);
        assert!(credential_of(&Two, input(Some("key_pair"), &[("key_id", "k")])).is_err());
        assert!(
            credential_of(
                &Two,
                input(Some("key_pair"), &[("key_id", "k"), ("secret", "s")])
            )
            .is_ok()
        );
        // An undeclared field, an empty one, a method the provider does not have, a huge value.
        assert!(credential_of(&Two, input(None, &[("token", "t"), ("extra", "x")])).is_err());
        assert!(credential_of(&Two, input(None, &[("token", "  ")])).is_err());
        assert!(credential_of(&Two, input(Some("oauth"), &[("token", "t")])).is_err());
        let big = "x".repeat(super::MAX_FIELD_BYTES + 1);
        assert!(credential_of(&Two, input(None, &[("token", &big)])).is_err());
    }

    #[tokio::test]
    async fn refused_checks_count_only_the_attempted_provider_reads() {
        let provider: Arc<dyn AccountProvider> = Arc::new(Two);
        for (mut credential, expected) in [
            (Credential::new(), 2),
            (
                Credential::new()
                    .with("token", "fixture")
                    .with("denied", "yes"),
                5,
            ),
        ] {
            let Err((AccountError::Unauthorized(_), _, calls)) =
                check(&provider, WorkspaceId::new(), "acc_local", &mut credential).await
            else {
                panic!("fixture should refuse the check")
            };
            assert_eq!(calls, expected);
        }
    }

    #[tokio::test]
    async fn probes_bind_verified_identity_without_replacing_legacy_bindings() {
        let provider: Arc<dyn AccountProvider> = Arc::new(Two);
        let workspace = WorkspaceId::new();
        let mut credential = Credential::new().with("token", "fixture-token");
        credential.bind_external_id("");
        for _ in 0..2 {
            let (_, probed) = check(&provider, workspace, "acc_local", &mut credential)
                .await
                .unwrap();
            assert_eq!(
                probed.calls, 5,
                "two requests for verify, three for the probe"
            );
            assert_eq!(credential.external_id(), Some("fixture-one"));
        }
        let mut legacy = Credential::new().with("token", "fixture-token");
        legacy.bind_external_id("legacy-placeholder");
        check(&provider, workspace, "acc_local", &mut legacy)
            .await
            .unwrap();
        assert_eq!(legacy.external_id(), Some("legacy-placeholder"));
    }
}
