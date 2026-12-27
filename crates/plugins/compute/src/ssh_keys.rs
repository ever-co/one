//! A server's SSH access as One keeps it (spec 025 / H04 decisions 5, 5a): where to connect,
//! the pinned host key, and the private key sealed in two slots (`ssh_key_sealed` and, during a
//! rotation, `ssh_key_next_sealed`; both declared `sealed_columns`). A key is opened only by the
//! program step that uses it and is never in a program's state, an event or a view.

use ever_one_core::OneError;
use ever_one_node_proto::doctor::Report;
use serde_json::Value;
use sqlx::Row as _;

use crate::ssh::{Key, Target};
use crate::{Deps, pg};

/// The additional data both slots are sealed with.
fn aad(server: &str) -> String {
    format!("compute:ssh:{server}")
}

/// A fresh Ed25519 private key from 32 random bytes of the workspace's generator.
pub(crate) fn ed25519(comment: &str) -> russh::keys::PrivateKey {
    use rand::RngCore as _;
    let mut seed = zeroize::Zeroizing::new([0u8; 32]);
    rand::rng().fill_bytes(seed.as_mut());
    let pair = russh::keys::ssh_key::private::Ed25519Keypair::from_seed(&seed);
    let mut key = russh::keys::PrivateKey::from(pair);
    key.set_comment(comment);
    key
}

/// A new Ed25519 key pair: (private key in OpenSSH format, public key line).
///
/// # Errors
/// When the key cannot be encoded.
pub(crate) fn generate(comment: &str) -> Result<(zeroize::Zeroizing<String>, String), OneError> {
    let key = ed25519(comment);
    let private = key
        .to_openssh(russh::keys::ssh_key::LineEnding::LF)
        .map_err(|e| OneError::internal(e.to_string()))?;
    let public = key
        .public_key()
        .to_openssh()
        .map_err(|e| OneError::internal(e.to_string()))?;
    Ok((zeroize::Zeroizing::new(private.to_string()), public))
}

/// The public key line of an uploaded private key; refuses one that cannot be used.
///
/// # Errors
/// [`OneError::Invalid`] for a malformed key, one protected by a passphrase (Q-H04-3), or an
/// algorithm this client does not speak (RSA: spec 025).
pub(crate) fn public_of(openssh: &str) -> Result<String, OneError> {
    let key = russh::keys::PrivateKey::from_openssh(openssh.as_bytes())
        .map_err(|_| OneError::invalid("not an OpenSSH private key"))?;
    if key.is_encrypted() {
        return Err(OneError::invalid(
            "keys protected by a passphrase are not supported: upload a key without one",
        ));
    }
    match key.algorithm() {
        russh::keys::Algorithm::Ed25519 | russh::keys::Algorithm::Ecdsa { .. } => {}
        other => {
            return Err(OneError::invalid(format!(
                "{} keys are not supported: use an Ed25519 or ECDSA key",
                other.as_str()
            )));
        }
    }
    key.public_key()
        .to_openssh()
        .map_err(|e| OneError::internal(e.to_string()))
}

/// Stores a key in the server's active slot.
pub(crate) async fn store(
    deps: &Deps,
    server: &str,
    private: &str,
    public: &str,
    generated: bool,
) -> Result<(), OneError> {
    let sealed = deps
        .sealer
        .seal_str(private, &aad(server))
        .map_err(|e| OneError::internal(e.to_string()))?;
    sqlx::query(
        "UPDATE p_compute.servers
            SET ssh_key_sealed = $2, ssh_key_public = $3, ssh_key_generated = $4,
                ssh_key_next_sealed = NULL, ssh_key_next_public = NULL
          WHERE id = $1 AND deleted_at IS NULL",
    )
    .bind(server)
    .bind(sealed)
    .bind(public)
    .bind(generated)
    .execute(&deps.pool)
    .await
    .map_err(pg)?;
    Ok(())
}

/// The active key, opened.
pub(crate) async fn open(deps: &Deps, server: &str) -> Result<Option<Key>, OneError> {
    let sealed: Option<String> = sqlx::query_scalar(
        "SELECT ssh_key_sealed FROM p_compute.servers WHERE id = $1 AND deleted_at IS NULL",
    )
    .bind(server)
    .fetch_optional(&deps.pool)
    .await
    .map_err(pg)?
    .flatten();
    sealed
        .map(|s| {
            deps.sealer
                .open_str(&s, &aad(server))
                .map(|openssh| Key {
                    openssh: zeroize::Zeroizing::new(openssh),
                })
                .map_err(|e| OneError::internal(e.to_string()))
        })
        .transpose()
}

/// The active key's public line.
pub(crate) async fn public(deps: &Deps, server: &str) -> Result<Option<String>, OneError> {
    sqlx::query_scalar("SELECT ssh_key_public FROM p_compute.servers WHERE id = $1")
        .bind(server)
        .fetch_optional(&deps.pool)
        .await
        .map(Option::flatten)
        .map_err(pg)
}

/// Drops both slots (the generated key after enrolment, or a person deleting the key).
pub(crate) async fn forget(deps: &Deps, server: &str) -> Result<(), OneError> {
    let mut conn = deps.pool.acquire().await.map_err(pg)?;
    forget_in(&mut conn, server).await
}

/// [`forget`] on the caller's connection (in its transaction).
pub(crate) async fn forget_in(conn: &mut sqlx::PgConnection, server: &str) -> Result<(), OneError> {
    sqlx::query(
        "UPDATE p_compute.servers
            SET ssh_key_sealed = NULL, ssh_key_public = NULL, ssh_key_generated = false,
                ssh_key_next_sealed = NULL, ssh_key_next_public = NULL
          WHERE id = $1",
    )
    .bind(server)
    .execute(&mut *conn)
    .await
    .map_err(pg)?;
    Ok(())
}

/// Pins the host key a first connect saw.
pub(crate) async fn pin(deps: &Deps, server: &str, fingerprint: &str) -> Result<(), OneError> {
    sqlx::query(
        "UPDATE p_compute.servers
            SET ssh = jsonb_set(COALESCE(ssh, '{}'::jsonb), '{host_key}', to_jsonb($2::text))
          WHERE id = $1",
    )
    .bind(server)
    .bind(fingerprint)
    .execute(&deps.pool)
    .await
    .map_err(pg)?;
    Ok(())
}

/// Records the last validation report on the server (the console shows it).
pub(crate) async fn record_report(
    deps: &Deps,
    server: &str,
    report: &Report,
) -> Result<(), OneError> {
    sqlx::query("UPDATE p_compute.servers SET ssh_report = $2 WHERE id = $1")
        .bind(server)
        .bind(serde_json::to_value(report).unwrap_or(Value::Null))
        .execute(&deps.pool)
        .await
        .map_err(pg)?;
    Ok(())
}

/// Issues a single-use enrolment token for the server's agent (the existing mechanism: stored
/// as its hash, good for an hour, exchanged on the agent's first connect).
pub(crate) async fn issue_enrollment(
    deps: &Deps,
    server: &str,
) -> Result<ever_one_deploy_api::workload_target::SingleUseToken, OneError> {
    let token = crate::servers::new_enrolment_token();
    let updated = sqlx::query(
        "UPDATE p_compute.servers
            SET enroll_hash = $2, enroll_expires_at = now() + interval '1 hour'
          WHERE id = $1 AND deleted_at IS NULL",
    )
    .bind(server)
    .bind(ever_one_auth::tokens::hash(&token))
    .execute(&deps.pool)
    .await
    .map_err(pg)?;
    if updated.rows_affected() == 0 {
        return Err(OneError::not_found(format!("server {server}")));
    }
    Ok(ever_one_deploy_api::workload_target::SingleUseToken::new(
        token,
    ))
}

/// Whether the server's agent has enrolled and linked.
pub(crate) async fn enrolled(deps: &Deps, server: &str) -> Result<bool, OneError> {
    let row = sqlx::query(
        "SELECT enroll_hash IS NULL AND link_mode IS NOT NULL AS linked
           FROM p_compute.servers WHERE id = $1",
    )
    .bind(server)
    .fetch_optional(&deps.pool)
    .await
    .map_err(pg)?;
    Ok(row.is_some_and(|r| r.try_get::<bool, _>("linked").unwrap_or(false)))
}

/// Where the server is reached.
pub(crate) async fn target(
    deps: &Deps,
    server: &str,
) -> Result<Option<(Target, Option<String>)>, OneError> {
    let ssh: Option<Value> = sqlx::query_scalar("SELECT ssh FROM p_compute.servers WHERE id = $1")
        .bind(server)
        .fetch_optional(&deps.pool)
        .await
        .map_err(pg)?
        .flatten();
    Ok(ssh.and_then(|v| {
        let host_key = v.get("host_key").and_then(Value::as_str).map(str::to_owned);
        serde_json::from_value::<Target>(v)
            .ok()
            .map(|t| (t, host_key))
    }))
}

// ── the second slot (rotation, decision 5a) ─────────────────────────────────────────────────

/// Stores a key in the second slot; the active key stays until the new one has logged in.
pub(crate) async fn store_next(
    deps: &Deps,
    server: &str,
    private: &str,
    public: &str,
) -> Result<(), OneError> {
    let sealed = deps
        .sealer
        .seal_str(private, &aad(server))
        .map_err(|e| OneError::internal(e.to_string()))?;
    sqlx::query(
        "UPDATE p_compute.servers SET ssh_key_next_sealed = $2, ssh_key_next_public = $3
          WHERE id = $1 AND deleted_at IS NULL",
    )
    .bind(server)
    .bind(sealed)
    .bind(public)
    .execute(&deps.pool)
    .await
    .map_err(pg)?;
    Ok(())
}

/// The second slot's key, opened, with its public line.
pub(crate) async fn open_next(
    deps: &Deps,
    server: &str,
) -> Result<Option<(Key, String)>, OneError> {
    let row = sqlx::query(
        "SELECT ssh_key_next_sealed, ssh_key_next_public FROM p_compute.servers WHERE id = $1",
    )
    .bind(server)
    .fetch_optional(&deps.pool)
    .await
    .map_err(pg)?;
    let Some(row) = row else {
        return Ok(None);
    };
    let sealed: Option<String> = row.try_get("ssh_key_next_sealed").map_err(pg)?;
    let public: Option<String> = row.try_get("ssh_key_next_public").map_err(pg)?;
    match (sealed, public) {
        (Some(sealed), Some(public)) => {
            let openssh = deps
                .sealer
                .open_str(&sealed, &aad(server))
                .map_err(|e| OneError::internal(e.to_string()))?;
            Ok(Some((
                Key {
                    openssh: zeroize::Zeroizing::new(openssh),
                },
                public,
            )))
        }
        _ => Ok(None),
    }
}

/// The second slot becomes the active key (the rotation succeeded).
pub(crate) async fn promote_next(deps: &Deps, server: &str) -> Result<(), OneError> {
    sqlx::query(
        "UPDATE p_compute.servers
            SET ssh_key_sealed = ssh_key_next_sealed, ssh_key_public = ssh_key_next_public,
                ssh_key_next_sealed = NULL, ssh_key_next_public = NULL
          WHERE id = $1 AND ssh_key_next_sealed IS NOT NULL",
    )
    .bind(server)
    .execute(&deps.pool)
    .await
    .map_err(pg)?;
    Ok(())
}

/// The second slot is dropped (the rotation failed: the active key keeps working).
pub(crate) async fn discard_next(deps: &Deps, server: &str) -> Result<(), OneError> {
    sqlx::query(
        "UPDATE p_compute.servers SET ssh_key_next_sealed = NULL, ssh_key_next_public = NULL
          WHERE id = $1",
    )
    .bind(server)
    .execute(&deps.pool)
    .await
    .map_err(pg)?;
    Ok(())
}
