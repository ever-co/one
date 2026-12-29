//! The workspace's policy key (plan section 1, As built). It signs the documents of every gateway
//! of the workspace (ES256). Its public half and id (the thumbprint) are a row of `policy_keys`;
//! its private half, a PKCS#8 document in base64url, is in the workspace's secrets backend (H09):
//! the backend [`DEFAULT_BACKEND`], the slot `agw_policy.<kid>`, the name [`PRIVATE_KEY`]. It is
//! made the first time a document of the workspace is signed.
//!
//! A signing runs inside the caller's transaction, and the only call it makes outside the
//! database is the backend's `set` of a workspace's first key. The private half of a key that
//! exists is read before the transaction ([`Keys::ready`]), once per copy of One, and kept in
//! memory by its id; a key that is not the one read before (two copies made one at once) makes
//! the change run again, and the private half that lost is removed after its rollback.

use std::collections::{BTreeMap, HashMap};
use std::sync::{Arc, Mutex, PoisonError};

use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use ever_one_core::{OneError, WorkspaceId};
use ever_one_crypto::es256::Es256Signer;
use ever_one_secrets_api::{
    DEFAULT_BACKEND, SLOT_ENVIRONMENT, SecretTarget, SecretValue, SecretsBackend, SecretsBackends,
};
use serde_json::{Map, Value};
use sqlx::PgConnection;
use zeroize::Zeroizing;

/// How the slot of a policy key's private half starts; the key's id follows.
pub const SLOT_PREFIX: &str = "agw_policy.";

/// The name of the private half in its slot.
pub const PRIVATE_KEY: &str = "PRIVATE_KEY";

/// The public half of a policy key, as the gateways pin it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PolicyKey {
    /// Its id: the thumbprint of the public half (RFC 7638).
    pub kid: String,
    /// The public half, a JWK.
    pub public: Map<String, Value>,
}

/// Where the private half of the key `kid` of `workspace` lives in the backend.
#[must_use]
pub fn target(workspace: WorkspaceId, kid: &str) -> SecretTarget {
    SecretTarget {
        workspace,
        project: None,
        actor: None,
        slot: Some(format!("{SLOT_PREFIX}{kid}")),
    }
}

/// The backend that keeps the private halves: [`DEFAULT_BACKEND`], where the `databases` plugin
/// keeps its credentials too.
///
/// # Errors
/// No such backend is installed.
pub fn backend(backends: &SecretsBackends) -> Result<Arc<dyn SecretsBackend>, OneError> {
    backends.get(DEFAULT_BACKEND).ok_or_else(|| {
        OneError::internal(format!(
            "app-gateway: the policy keys' secrets backend `{DEFAULT_BACKEND}` is not installed"
        ))
    })
}

fn backend_error(e: impl std::fmt::Display) -> OneError {
    OneError::internal(format!("app-gateway: the secrets backend: {e}"))
}

fn db_error(e: &sqlx::Error) -> OneError {
    OneError::internal(format!("app-gateway: the policy keys: {e}"))
}

/// A workspace's signing key with its private half, read before a transaction.
#[derive(Debug, Clone)]
pub struct Ready {
    /// The public half and its id.
    pub key: PolicyKey,
    /// The private half.
    pub signer: Arc<Es256Signer>,
}

/// The private halves this copy of One has read, by key id.
#[derive(Debug, Default)]
pub struct Keys(Mutex<HashMap<String, Arc<Es256Signer>>>);

impl Keys {
    /// The key that signs for `workspace`, its private half read from `backend` once per copy of
    /// One; none when the workspace has none yet. Called before the transaction that signs, on a
    /// connection of its own.
    ///
    /// # Errors
    /// The database's, the backend's, or a private half that is missing or not the public one's.
    pub async fn ready(
        &self,
        conn: &mut PgConnection,
        backend: &dyn SecretsBackend,
        workspace: WorkspaceId,
    ) -> Result<Option<Ready>, OneError> {
        let Some(key) = signing_row(conn, workspace).await? else {
            return Ok(None);
        };
        let known = self
            .0
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .get(&key.kid)
            .cloned();
        if let Some(signer) = known {
            return Ok(Some(Ready { key, signer }));
        }
        let signer = Arc::new(private_half(backend, workspace, &key).await?);
        self.0
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .insert(key.kid.clone(), Arc::clone(&signer));
        Ok(Some(Ready { key, signer }))
    }
}

/// What a signing found that its transaction cannot settle: the transaction is rolled back and
/// run again with the key read anew.
#[derive(Debug, Default)]
struct Left {
    /// The workspace's key is not the one read before the transaction.
    stale: bool,
    /// The private half of a key made here that another copy's key beat, removed after the
    /// rollback.
    orphan: Option<SecretTarget>,
}

/// The signing of one change: where its transaction takes the workspace's key from (the key read
/// before it, or the one it made), and the documents it signed. The backend is called in it only
/// to keep a new key (`set`); a key another copy of One made meanwhile makes the change
/// [`stale`](Self::stale), to be run again.
pub struct Signing<'a> {
    backend: &'a dyn SecretsBackend,
    ready: Option<Ready>,
    made: Mutex<Option<Ready>>,
    left: Mutex<Left>,
    signed: Mutex<BTreeMap<String, u64>>,
}

impl<'a> Signing<'a> {
    /// Signing with `ready`, the workspace's key read before the transaction ([`Keys::ready`]),
    /// keeping a new one in `backend`.
    #[must_use]
    pub fn new(backend: &'a dyn SecretsBackend, ready: Option<Ready>) -> Self {
        Self {
            backend,
            ready,
            made: Mutex::default(),
            left: Mutex::default(),
            signed: Mutex::default(),
        }
    }

    /// The gateways this change signed a document for, each with its newest version.
    #[must_use]
    pub fn signed(&self) -> Vec<(String, u64)> {
        self.signed
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .iter()
            .map(|(gateway, version)| (gateway.clone(), *version))
            .collect()
    }

    /// `gateway`'s document `version` is signed and kept.
    pub fn note(&self, gateway: &str, version: u64) {
        let mut signed = self.signed.lock().unwrap_or_else(PoisonError::into_inner);
        let newest = signed.entry(gateway.to_owned()).or_default();
        *newest = (*newest).max(version);
    }

    /// Whether the change failed because the workspace's key is another than the one read
    /// before: roll it back, [`tidy`](Self::tidy), and run it again with the key read anew.
    #[must_use]
    pub fn stale(&self) -> bool {
        self.left
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .stale
    }

    /// After the rollback: removes the private half of a key made here and not kept.
    pub async fn tidy(&self) {
        let orphan = self
            .left
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .orphan
            .take();
        if let Some(at) = orphan
            && let Err(error) = self
                .backend
                .delete(&at, SLOT_ENVIRONMENT, PRIVATE_KEY)
                .await
        {
            tracing::warn!(%error, "app-gateway: a policy key not kept stays in the backend");
        }
    }

    /// The key `kid` with its private half, if it is the one read before or the one made here.
    fn known(&self, kid: &str) -> Option<Ready> {
        let mine = |ready: &Ready| ready.key.kid == kid;
        self.ready.clone().filter(mine).or_else(|| {
            self.made
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .clone()
                .filter(mine)
        })
    }

    /// The change must run again (and `orphan`, a private half not kept, goes after its rollback).
    fn went_stale(&self, orphan: Option<SecretTarget>) -> OneError {
        let mut left = self.left.lock().unwrap_or_else(PoisonError::into_inner);
        left.stale = true;
        left.orphan = orphan;
        OneError::conflict("app-gateway: the workspace's policy key changed meanwhile; try again")
    }
}

/// The key that signs the documents of `workspace`, with its private half; made when the
/// workspace has none. The private half of a key that exists comes from `from`, never from the
/// backend: another key than the one read before (two copies of One made one at once, or one was
/// made since) leaves the change [`Signing::stale`].
///
/// # Errors
/// The database's, the backend's, or `conflict` when the change is stale.
pub async fn signing(
    conn: &mut PgConnection,
    from: &Signing<'_>,
    workspace: WorkspaceId,
) -> Result<(PolicyKey, Arc<Es256Signer>), OneError> {
    if let Some(key) = signing_row(conn, workspace).await? {
        return from
            .known(&key.kid)
            .map(|ready| (key, ready.signer))
            .ok_or_else(|| from.went_stale(None));
    }
    let (document, signer) = Es256Signer::generate()
        .map_err(|e| OneError::internal(format!("app-gateway: a policy key: {e}")))?;
    let document = Zeroizing::new(document);
    let kid = signer.public().thumbprint();
    let Value::Object(public) = signer.public().jwk(&kid) else {
        return Err(OneError::internal(
            "app-gateway: a public key that is no JWK",
        ));
    };
    let key = PolicyKey { kid, public };
    // The private half first: a row without it would sign nothing.
    let text = SecretValue::new(URL_SAFE_NO_PAD.encode(&*document));
    let at = target(workspace, &key.kid);
    from.backend
        .set(&at, SLOT_ENVIRONMENT, PRIVATE_KEY, &text)
        .await
        .map_err(backend_error)?;
    let kept: Option<String> = sqlx::query_scalar(
        "INSERT INTO p_app_gateway.policy_keys (workspace_id, kid, public_jwk, state)
         VALUES ($1, $2, $3, 'signing')
         ON CONFLICT DO NOTHING
         RETURNING kid",
    )
    .bind(workspace.to_string())
    .bind(&key.kid)
    .bind(Value::Object(key.public.clone()))
    .fetch_optional(&mut *conn)
    .await
    .map_err(|e| db_error(&e))?;
    if kept.is_none() {
        // Another copy made the workspace's key meanwhile: that one signs, and this one goes.
        return Err(from.went_stale(Some(at)));
    }
    let signer = Arc::new(signer);
    *from.made.lock().unwrap_or_else(PoisonError::into_inner) = Some(Ready {
        key: key.clone(),
        signer: Arc::clone(&signer),
    });
    Ok((key, signer))
}

/// The row of the key that signs for `workspace`, if it has one.
async fn signing_row(
    conn: &mut PgConnection,
    workspace: WorkspaceId,
) -> Result<Option<PolicyKey>, OneError> {
    let row: Option<(String, Value)> = sqlx::query_as(
        "SELECT kid, public_jwk FROM p_app_gateway.policy_keys
         WHERE workspace_id = $1 AND state = 'signing'",
    )
    .bind(workspace.to_string())
    .fetch_optional(&mut *conn)
    .await
    .map_err(|e| db_error(&e))?;
    let Some((kid, public)) = row else {
        return Ok(None);
    };
    let Value::Object(public) = public else {
        return Err(OneError::internal(format!(
            "app-gateway: the policy key {kid} has no JWK"
        )));
    };
    Ok(Some(PolicyKey { kid, public }))
}

/// The private half of `key`, read from the backend; it must be the public half's.
async fn private_half(
    backend: &dyn SecretsBackend,
    workspace: WorkspaceId,
    key: &PolicyKey,
) -> Result<Es256Signer, OneError> {
    let at = target(workspace, &key.kid);
    let mut found = backend
        .resolve(&at, SLOT_ENVIRONMENT, &[PRIVATE_KEY.to_owned()])
        .await
        .map_err(backend_error)?;
    let text = found.remove(PRIVATE_KEY).ok_or_else(|| {
        OneError::internal(format!(
            "app-gateway: the private half of the policy key {} is missing",
            key.kid
        ))
    })?;
    let unreadable = || {
        OneError::internal(format!(
            "app-gateway: the private half of the policy key {} cannot be read",
            key.kid
        ))
    };
    let document = Zeroizing::new(
        URL_SAFE_NO_PAD
            .decode(text.expose())
            .map_err(|_| unreadable())?,
    );
    let signer = Es256Signer::from_pkcs8(&document).map_err(|_| unreadable())?;
    if signer.public().thumbprint() != key.kid {
        return Err(OneError::internal(format!(
            "app-gateway: the private half at the policy key {} is another key's",
            key.kid
        )));
    }
    Ok(signer)
}

#[cfg(test)]
mod tests {
    use base64::Engine as _;
    use base64::engine::general_purpose::URL_SAFE_NO_PAD;
    use ever_one_core::WorkspaceId;
    use ever_one_crypto::es256::Es256Signer;
    use ever_one_secrets_api::{
        SLOT_ENVIRONMENT, SecretValue, SecretsBackend as _, SecretsBackends,
    };
    use serde_json::Value;

    use std::sync::Arc;

    use super::{Keys, PRIVATE_KEY, PolicyKey, Signing, backend, private_half, signing, target};
    use crate::testing::{Memory, database, tables};

    fn key_of(signer: &Es256Signer) -> PolicyKey {
        let kid = signer.public().thumbprint();
        let Value::Object(public) = signer.public().jwk(&kid) else {
            panic!("a JWK is an object")
        };
        PolicyKey { kid, public }
    }

    /// H09's place: the backend `ever` (the databases' default), the slot `agw_policy.<kid>`.
    #[test]
    fn the_private_half_has_its_place_in_the_default_backend() {
        let workspace = WorkspaceId::new();
        assert_eq!(
            target(workspace, "k1").slot.as_deref(),
            Some("agw_policy.k1")
        );
        assert!(target(workspace, "k1").project.is_none());
        let backends = SecretsBackends::new();
        assert!(backend(&backends).is_err(), "none installed");
        backends
            .register(std::sync::Arc::new(Memory::default()))
            .unwrap();
        assert_eq!(backend(&backends).unwrap().id(), "ever");
    }

    /// The private half is read back as the key it was; one that is missing, unreadable or
    /// another key's signs nothing.
    #[tokio::test]
    async fn the_private_half_is_the_public_ones_or_nothing() {
        let workspace = WorkspaceId::new();
        let memory = Memory::default();
        let (document, signer) = Es256Signer::generate().unwrap();
        let key = key_of(&signer);
        assert!(
            private_half(&memory, workspace, &key).await.is_err(),
            "missing"
        );
        let at = target(workspace, &key.kid);
        let put = |text: String| {
            let memory = &memory;
            let at = at.clone();
            async move {
                memory
                    .set(&at, SLOT_ENVIRONMENT, PRIVATE_KEY, &SecretValue::new(text))
                    .await
                    .unwrap();
            }
        };
        put("not base64!".to_owned()).await;
        assert!(
            private_half(&memory, workspace, &key).await.is_err(),
            "unreadable"
        );
        let (other, _) = Es256Signer::generate().unwrap();
        put(URL_SAFE_NO_PAD.encode(&other)).await;
        assert!(
            private_half(&memory, workspace, &key).await.is_err(),
            "another key's"
        );
        put(URL_SAFE_NO_PAD.encode(&document)).await;
        let read = private_half(&memory, workspace, &key).await.unwrap();
        assert_eq!(read.public().thumbprint(), key.kid);
    }

    /// A transaction that signs calls the backend only to keep a new key: a key that exists is
    /// read before it, once per copy of One, and a signing with another key than that one fails
    /// stale (to be run again) without reading the backend.
    #[tokio::test]
    async fn a_key_read_before_the_transaction_is_not_read_in_it() {
        use sqlx::Connection as _;
        let Some(mut conn) = database().await else {
            return;
        };
        let mut tx = conn.begin().await.unwrap();
        tables(&mut tx).await;
        let workspace = WorkspaceId::new();
        let backend = Memory::default();
        let keys = Keys::default();
        assert!(
            keys.ready(&mut tx, &backend, workspace)
                .await
                .unwrap()
                .is_none()
        );
        // The first signing makes the key and keeps it; signing again in that change reads nothing.
        let first = Signing::new(&backend, None);
        let (made, signer) = signing(&mut tx, &first, workspace).await.unwrap();
        let (again, same) = signing(&mut tx, &first, workspace).await.unwrap();
        assert_eq!(again.kid, made.kid);
        assert!(Arc::ptr_eq(&signer, &same));
        assert_eq!(backend.names().len(), 1);
        assert_eq!(backend.reads(), 0);
        // Read before a transaction, once per copy of One.
        let ready = keys
            .ready(&mut tx, &backend, workspace)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(ready.key.kid, made.kid);
        assert_eq!(backend.reads(), 1);
        let kept = keys
            .ready(&mut tx, &backend, workspace)
            .await
            .unwrap()
            .unwrap();
        assert!(Arc::ptr_eq(&kept.signer, &ready.signer), "kept in memory");
        assert_eq!(backend.reads(), 1);
        // A signing with it reads nothing.
        let next = Signing::new(&backend, Some(kept));
        let (key, with) = signing(&mut tx, &next, workspace).await.unwrap();
        assert_eq!(key.kid, made.kid);
        assert!(Arc::ptr_eq(&with, &ready.signer));
        assert!(!next.stale());
        // One that did not read the key the workspace has is stale, and still reads nothing.
        let late = Signing::new(&backend, None);
        let stale = signing(&mut tx, &late, workspace).await;
        assert!(stale.is_err());
        assert!(late.stale());
        late.tidy().await;
        assert_eq!(backend.reads(), 1);
        assert_eq!(backend.names().len(), 1, "no key of its own to remove");
        tx.rollback().await.unwrap();
    }
}
