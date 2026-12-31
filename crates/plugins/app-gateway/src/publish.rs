//! Signing a gateway's next document and keeping it (T16, part 2).
//!
//! [`sign_next`] takes the gateway's next version (its row's `policy_version`, raised under the
//! row's lock, so two at once get two versions), writes the document of the apps in force with
//! [`crate::document`], signs it with the workspace's policy key ([`crate::keys`]) and keeps the
//! head's bytes, the signature and the parts. The last [`KEPT_VERSIONS`] versions are kept, and the
//! parts they name, each once.

use ever_one_core::{OneError, WorkspaceId};
use serde_json::Value;
use sqlx::PgConnection;
use time::OffsetDateTime;

use crate::document::{AppRow, Header, Signed, policy_of, sign};
use crate::keys;

/// How many versions of a gateway's document are kept.
pub const KEPT_VERSIONS: i64 = 50;

fn db_error(e: &sqlx::Error) -> OneError {
    OneError::internal(format!("app-gateway: the documents: {e}"))
}

/// The columns of an app that a document reads.
type AppColumns = (
    String,
    String,
    String,
    Value,
    Value,
    Value,
    Value,
    Value,
    Option<String>,
);

/// Signs the next version of `gateway`'s document, written by `owner` at `now`, and keeps it. Run
/// it in a transaction: what it reads and what it writes are one step. The workspace's key comes
/// from `signing` ([`keys::signing`]).
///
/// # Errors
/// No such gateway (or a removed one), a row that is not the contract's, the policy key's, or the
/// database's.
pub async fn sign_next(
    conn: &mut PgConnection,
    signing: &keys::Signing<'_>,
    gateway: &str,
    owner: &str,
    now: OffsetDateTime,
) -> Result<Signed, OneError> {
    let raised: Option<(i64, String, String)> = sqlx::query_as(
        "UPDATE p_app_gateway.gateways SET policy_version = policy_version + 1
         WHERE id = $1 AND removed_at IS NULL
         RETURNING policy_version, workspace_id, target_id",
    )
    .bind(gateway)
    .fetch_optional(&mut *conn)
    .await
    .map_err(|e| db_error(&e))?;
    let (version, workspace, target) =
        raised.ok_or_else(|| OneError::not_found(format!("the gateway {gateway}")))?;
    let workspace_id: WorkspaceId = workspace.parse().map_err(|_| {
        OneError::internal(format!(
            "app-gateway: the gateway {gateway} names no workspace"
        ))
    })?;
    let version = u64::try_from(version)
        .map_err(|_| OneError::internal("app-gateway: a version below zero"))?;
    let rows: Vec<AppColumns> = sqlx::query_as(
        "SELECT app_id, environment, host, route, access, sign_in, closed_paths, check_paths,
                told_state
         FROM p_app_gateway.apps
         WHERE gateway_id = $1 AND closed_at IS NULL",
    )
    .bind(gateway)
    .fetch_all(&mut *conn)
    .await
    .map_err(|e| db_error(&e))?;
    let apps = rows
        .into_iter()
        .map(
            |(app, environment, host, route, access, sign_in, closed_paths, check_paths, told)| {
                AppRow {
                    app,
                    environment,
                    host,
                    route,
                    access,
                    sign_in,
                    closed_paths,
                    check_paths,
                    told,
                }
                .entry()
            },
        )
        .collect::<Result<Vec<_>, _>>()?;
    let (key, key_signer) = keys::signing(conn, signing, workspace_id).await?;
    // Database keys use the core ULID. The policy must use the exact gateway
    // protocol identifier also pinned by the node and Kubernetes adapters.
    let wire_workspace = format!("wks_{workspace_id}");
    let header = Header {
        gateway,
        workspace: &wire_workspace,
        owner,
        version,
        issued_at: now,
    };
    let mut policy = policy_of(&header, apps);
    crate::control::changes::restrict(conn, &workspace, &target, &mut policy).await?;
    let signed = sign(&policy, &key_signer)?;
    keep(conn, gateway, &signed, &key.kid).await?;
    signing.note(gateway, version);
    Ok(signed)
}

/// Keeps `signed`, and of the versions before only the last [`KEPT_VERSIONS`], with their parts.
async fn keep(
    conn: &mut PgConnection,
    gateway: &str,
    signed: &Signed,
    kid: &str,
) -> Result<(), OneError> {
    let version = i64::try_from(signed.version)
        .map_err(|_| OneError::internal("app-gateway: a version beyond the database's"))?;
    sqlx::query(
        "INSERT INTO p_app_gateway.policies (gateway_id, version, head, signature, kid)
         VALUES ($1, $2, $3, $4, $5)",
    )
    .bind(gateway)
    .bind(version)
    .bind(&signed.head)
    .bind(&signed.signature)
    .bind(kid)
    .execute(&mut *conn)
    .await
    .map_err(|e| db_error(&e))?;
    for part in &signed.parts {
        sqlx::query(
            "INSERT INTO p_app_gateway.policy_parts (gateway_id, digest, bytes)
             VALUES ($1, $2, $3)
             ON CONFLICT DO NOTHING",
        )
        .bind(gateway)
        .bind(&part.digest)
        .bind(&part.bytes)
        .execute(&mut *conn)
        .await
        .map_err(|e| db_error(&e))?;
    }
    sqlx::query("DELETE FROM p_app_gateway.policies WHERE gateway_id = $1 AND version <= $2")
        .bind(gateway)
        .bind(version - KEPT_VERSIONS)
        .execute(&mut *conn)
        .await
        .map_err(|e| db_error(&e))?;
    // The parts that a kept head names stay; the others go.
    let heads: Vec<Vec<u8>> =
        sqlx::query_scalar("SELECT head FROM p_app_gateway.policies WHERE gateway_id = $1")
            .bind(gateway)
            .fetch_all(&mut *conn)
            .await
            .map_err(|e| db_error(&e))?;
    let mut named = Vec::new();
    for head in heads {
        named.extend(parts_named(&head)?);
    }
    sqlx::query(
        "DELETE FROM p_app_gateway.policy_parts WHERE gateway_id = $1 AND digest <> ALL($2)",
    )
    .bind(gateway)
    .bind(&named)
    .execute(&mut *conn)
    .await
    .map_err(|e| db_error(&e))?;
    Ok(())
}

/// The digests a kept head names.
pub(crate) fn parts_named(head: &[u8]) -> Result<Vec<String>, OneError> {
    let unreadable = || OneError::internal("app-gateway: a kept head cannot be read");
    let head: Value = serde_json::from_slice(head).map_err(|_| unreadable())?;
    let parts = head
        .get("parts")
        .and_then(Value::as_array)
        .ok_or_else(unreadable)?;
    parts
        .iter()
        .map(|part| part.as_str().map(str::to_owned).ok_or_else(unreadable))
        .collect()
}

#[cfg(test)]
mod tests {
    use ever_one_core::WorkspaceId;
    use ever_one_secrets_api::SLOT_ENVIRONMENT;
    use serde_json::{Value, json};
    use sqlx::{Connection as _, PgConnection};
    use time::OffsetDateTime;

    use super::{KEPT_VERSIONS, sign_next};
    use crate::keys::Signing;
    use crate::keys::{PRIVATE_KEY, SLOT_PREFIX, target};
    use crate::testing::Memory;

    /// The tables (made in the transaction when the database has none), and a gateway of a new
    /// workspace with two apps in force and one withdrawn.
    async fn a_gateway(conn: &mut PgConnection) -> (WorkspaceId, String) {
        crate::testing::tables(conn).await;
        let workspace = WorkspaceId::new();
        let gateway = crate::testing::gateway_of(conn, workspace, "tgt_1").await;
        for (app, closed) in [("app_a", false), ("app_b", false), ("app_gone", true)] {
            sqlx::query(
                "INSERT INTO p_app_gateway.apps
                     (gateway_id, app_id, environment, host, route, access, sign_in, closed_at)
                 VALUES ($1, $2, 'prod', $3, $4, '{}', '{}', CASE WHEN $5 THEN now() END)",
            )
            .bind(&gateway)
            .bind(app)
            .bind(format!("{}.apps.example.com", app.replace('_', "-")))
            .bind(json!({ "port": 3000 }))
            .bind(closed)
            .execute(&mut *conn)
            .await
            .unwrap();
        }
        (workspace, gateway)
    }

    fn verify_wire_identity(
        first: &super::Signed,
        workspace: WorkspaceId,
        gateway: &str,
        public: &Value,
    ) {
        let wire_workspace = format!("wks_{workspace}");
        let head = ever_app_policy::SignedHead {
            head: &first.head,
            signature: &first.signature,
            next_signature: None,
        };
        let expected = ever_app_policy::PolicyExpected {
            gateway,
            workspace: &wire_workspace,
            owner: "cp_1",
            key: public.as_object().unwrap(),
            newer_than: 0,
        };
        let read = ever_app_policy::read_policy(
            head,
            |digest| {
                first
                    .parts
                    .iter()
                    .find(|p| p.digest == digest)
                    .map(|p| p.bytes.clone())
            },
            expected,
            |key, signature, text| {
                ever_one_crypto::es256::Es256PublicKey::from_jwk(&Value::Object(key.clone()))
                    .is_some_and(|key| key.verifies(text, signature))
            },
            None,
        )
        .unwrap();
        assert_eq!(read.policy.document().workspace, wire_workspace);
    }

    /// Signing a gateway's documents one after another (in one transaction that is rolled back,
    /// the tables too): each a version above the last, all with the workspace's one key, whose
    /// private half is in the backend at `agw_policy.<kid>` and nowhere in the tables; the last
    /// 50 versions kept, with the parts they name and no other.
    #[tokio::test]
    #[expect(clippy::print_stderr, reason = "a skipped test says so")]
    async fn each_document_is_a_version_above_signed_with_the_workspaces_key() {
        let Ok(url) = std::env::var("DATABASE_URL") else {
            eprintln!("DATABASE_URL not set; skipping");
            return;
        };
        let mut conn = PgConnection::connect(&url).await.unwrap();
        let mut tx = conn.begin().await.unwrap();
        let (workspace, gateway) = a_gateway(&mut tx).await;
        let backend = Memory::default();
        let signing = Signing::new(&backend, None);
        let now = OffsetDateTime::from_unix_timestamp(1_797_811_200).unwrap();

        let first = sign_next(&mut tx, &signing, &gateway, "cp_1", now)
            .await
            .unwrap();
        assert_eq!(first.version, 1);
        let (kid, public): (String, Value) = sqlx::query_as(
            "SELECT kid, public_jwk FROM p_app_gateway.policy_keys
             WHERE workspace_id = $1 AND state = 'signing'",
        )
        .bind(workspace.to_string())
        .fetch_one(&mut *tx)
        .await
        .unwrap();
        assert!(public.get("d").is_none(), "{public}");
        verify_wire_identity(&first, workspace, &gateway, &public);
        let at = target(workspace, &kid).address(SLOT_ENVIRONMENT, PRIVATE_KEY);
        assert_eq!(backend.names(), std::slice::from_ref(&at));
        assert!(at.contains(&format!("{SLOT_PREFIX}{kid}")), "{at}");
        // The document names the apps in force, and not the withdrawn one.
        let text: Vec<u8> = first.parts.iter().flat_map(|p| p.bytes.clone()).collect();
        let text = String::from_utf8(text).unwrap();
        assert!(text.contains("app_a") && text.contains("app_b"), "{text}");
        assert!(!text.contains("app_gone"), "{text}");

        // The next ones: one key, versions one above another, the last 50 kept.
        let mut last = first;
        for _ in 0..KEPT_VERSIONS + 2 {
            last = sign_next(&mut tx, &signing, &gateway, "cp_1", now)
                .await
                .unwrap();
        }
        assert_eq!(last.version, 53);
        let keys: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM p_app_gateway.policy_keys WHERE workspace_id = $1",
        )
        .bind(workspace.to_string())
        .fetch_one(&mut *tx)
        .await
        .unwrap();
        assert_eq!(keys, 1);
        assert_eq!(backend.names().len(), 1);
        let (count, lowest, newest): (i64, i64, i64) = sqlx::query_as(
            "SELECT count(*), min(version), max(version) FROM p_app_gateway.policies
             WHERE gateway_id = $1",
        )
        .bind(&gateway)
        .fetch_one(&mut *tx)
        .await
        .unwrap();
        assert_eq!((count, lowest, newest), (KEPT_VERSIONS, 4, 53));
        let (version, head, signature, signed_by): (i64, Vec<u8>, Vec<u8>, String) =
            sqlx::query_as(
                "SELECT version, head, signature, kid FROM p_app_gateway.policies
                 WHERE gateway_id = $1 ORDER BY version DESC LIMIT 1",
            )
            .bind(&gateway)
            .fetch_one(&mut *tx)
            .await
            .unwrap();
        assert_eq!(
            (version, &head, &signature),
            (53, &last.head, &last.signature)
        );
        assert_eq!(signed_by, kid);
        // Each version's document differs (its version is in it): one part each, the kept ones'.
        let parts: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM p_app_gateway.policy_parts WHERE gateway_id = $1",
        )
        .bind(&gateway)
        .fetch_one(&mut *tx)
        .await
        .unwrap();
        assert_eq!(parts, KEPT_VERSIONS);
        let gateway_version: i64 =
            sqlx::query_scalar("SELECT policy_version FROM p_app_gateway.gateways WHERE id = $1")
                .bind(&gateway)
                .fetch_one(&mut *tx)
                .await
                .unwrap();
        assert_eq!(gateway_version, 53);

        // A gateway that is not there has no next document.
        let none = sign_next(&mut tx, &signing, "gtw_none", "cp_1", now).await;
        assert!(none.is_err());
        tx.rollback().await.unwrap();
    }
}
