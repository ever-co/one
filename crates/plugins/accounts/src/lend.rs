//! Lending a connection's credential to another plugin (spec 081 plan D2): what this
//! plugin installs into the [`ever_one_account_api::CredentialLender`] slot.
//!
//! The slot has checked that the borrower is the plugin the purpose names. A lend answers the
//! platform itself and a principal that may read the workspace's connected accounts only. The
//! platform is whoever the borrower says it is: [`Principal::System`] is not checked, and the
//! contract tells borrowers to pass it only for the platform's own work, never for a person's
//! action or a job a person started.
//!
//! A lend finds the connection in the borrower's workspace (another workspace's, a pending one or
//! a disconnected one is not found), lends only one of the family the purpose needs that is `ok`
//! or `degraded`, and opens its credential from its backend in memory. Then, in one transaction,
//! it reads the connection again under a share lock, checks it is still lendable, and writes one
//! `accounts.lend` audit row (the borrower, the purpose, the provider and the field names, never a
//! value). The credential is handed over only once that row is committed: a refused or failed lend
//! writes no row, a disconnect or a revocation that commits first stops it, and one that comes
//! later waits for the row. A refused lend writes one `info` line; a failed
//! one, a warning.

use async_trait::async_trait;
use ever_one_account_api::{Lend, LendError, LendPurpose, Lent, Unusable};
use ever_one_core::{Authorizer, OneError, Principal, WorkspaceId};
use serde_json::json;

use crate::store::{self, Connection, pg};
use crate::{Deps, connect};

/// What the plugin installs into `CredentialLender`.
pub(crate) struct Lender(pub(crate) Deps);

#[async_trait]
impl Lend for Lender {
    async fn lend(
        &self,
        borrower: &'static str,
        principal: &Principal,
        workspace: WorkspaceId,
        connection: &str,
        purpose: LendPurpose,
    ) -> Result<Lent, LendError> {
        lend(&self.0, borrower, principal, workspace, connection, purpose).await
    }
}

/// Whether `principal` may borrow in `workspace`: the platform itself, or a
/// principal that may read the workspace's connected accounts (`accounts:read`). For anyone else
/// (a stranger to the workspace, a key or a run without the permission, nobody signed in, a
/// person the workspace's sign-in policy stops until they sign in with its method or a second
/// factor) the connection is not found, as another workspace's is.
///
/// # Errors
/// [`LendError::NotFound`] as above; [`LendError::Internal`] when the check itself failed.
async fn may_borrow(
    authorizer: &dyn Authorizer,
    principal: &Principal,
    workspace: WorkspaceId,
    id: &str,
) -> Result<(), LendError> {
    if matches!(principal, Principal::System) {
        return Ok(());
    }
    if !principal.is_signed_in() {
        return Err(LendError::NotFound);
    }
    match authorizer
        .authorize(principal, workspace, "accounts:read")
        .await
    {
        Ok(()) => Ok(()),
        // A sign-in policy refusal is a refusal, not a failure.
        Err(
            OneError::NotFound(_)
            | OneError::Forbidden(_)
            | OneError::SsoRequired(_)
            | OneError::SecondFactorRequired,
        ) => Err(LendError::NotFound),
        Err(e) => Err(internal(id, &e)),
    }
}

/// Whether `connection` can be lent for `purpose` now. The family is checked before the state:
/// connecting a connection of another family again would not help.
///
/// # Errors
/// [`LendError::NotFound`] (pending or disconnected), [`LendError::Refused`] (a provider of
/// another family than the purpose needs), [`LendError::Unavailable`] (`revoked`),
/// [`LendError::Internal`] (a state the table does not allow).
fn lendable(connection: &Connection, purpose: LendPurpose) -> Result<(), LendError> {
    if matches!(connection.state.as_str(), "pending" | "disconnected")
        || connection.disconnected_at.is_some()
    {
        return Err(LendError::NotFound);
    }
    if connection.family != purpose.family().as_str() {
        return Err(LendError::Refused(purpose.as_str()));
    }
    match connection.state.as_str() {
        "ok" | "degraded" => Ok(()),
        "revoked" => Err(LendError::Unavailable(Unusable::Revoked)),
        other => Err(internal(
            &connection.id,
            &OneError::internal(format!("a connection in the state `{other}`")),
        )),
    }
}

/// What stopped a lend whose credential could not be opened, when the connection read again
/// (`now`, `None` when it is gone) is no longer lendable: a disconnect that committed meanwhile
/// empties the backend, and the lend then answers as for the disconnect.
/// `None` when it is still lendable: the backend failed.
fn stopped(now: Option<&Connection>, purpose: LendPurpose) -> Option<LendError> {
    match now {
        None => Some(LendError::NotFound),
        Some(now) => lendable(now, purpose).err(),
    }
}

/// The outcome a refused lend's `info` line names; `None` for a failure (which warns where it
/// happens).
fn refusal(e: &LendError) -> Option<&'static str> {
    match e {
        LendError::NotFound => Some("not_found"),
        LendError::Unavailable(_) => Some("unavailable"),
        LendError::Refused(_) => Some("refused"),
        _ => None,
    }
}

/// A storage or backend failure: logged with the connection and what failed (never a value), and
/// answered as [`LendError::Internal`].
fn internal(connection: &str, e: &OneError) -> LendError {
    tracing::warn!(connection, error = %e, "accounts: a credential could not be lent");
    LendError::Internal
}

/// Lends the credential of `id` of `workspace` for `purpose` to `borrower` (see the module). A
/// refused lend writes one `info` line with the outcome, the connection, the workspace, the
/// purpose and the borrower, never a value: a borrower that probes ids is
/// seen.
///
/// # Errors
/// See [`may_borrow`], then [`lendable`], checked when the connection is read and again under the
/// share lock; [`LendError::Internal`] on a storage or backend failure.
pub(crate) async fn lend(
    deps: &Deps,
    borrower: &'static str,
    principal: &Principal,
    workspace: WorkspaceId,
    id: &str,
    purpose: LendPurpose,
) -> Result<Lent, LendError> {
    let lent = attempt(deps, borrower, principal, workspace, id, purpose).await;
    if let Some(outcome) = lent.as_ref().err().and_then(refusal) {
        tracing::info!(
            outcome = %outcome,
            // Quoted and escaped: the id is the borrower's, unchecked.
            connection = ?id,
            workspace = %workspace,
            purpose = %purpose.as_str(),
            borrower = %borrower,
            "accounts: a lend was refused"
        );
    }
    lent
}

/// The connection `id` of `workspace`, read without a lock.
async fn read(
    deps: &Deps,
    workspace: WorkspaceId,
    id: &str,
) -> Result<Option<Connection>, OneError> {
    let mut conn = deps.pool.acquire().await.map_err(pg)?;
    store::connection(&mut conn, workspace, id).await
}

/// [`lend`], without its line.
async fn attempt(
    deps: &Deps,
    borrower: &'static str,
    principal: &Principal,
    workspace: WorkspaceId,
    id: &str,
    purpose: LendPurpose,
) -> Result<Lent, LendError> {
    may_borrow(&deps.tenancy, principal, workspace, id).await?;
    let found = read(deps, workspace, id)
        .await
        .map_err(|e| internal(id, &e))?
        .ok_or(LendError::NotFound)?;
    lendable(&found, purpose)?;
    // In memory, for the borrower's work only. When it cannot be opened, the connection is read
    // again: a disconnect may have emptied its backend meanwhile.
    let credential = match connect::open(deps, &found).await {
        Ok(credential) => credential,
        Err(e) => {
            return Err(match read(deps, workspace, id).await {
                Ok(now) => stopped(now.as_ref(), purpose).unwrap_or_else(|| internal(id, &e)),
                Err(_) => internal(id, &e),
            });
        }
    };

    let mut tx = deps.pool.begin().await.map_err(|e| internal(id, &pg(e)))?;
    let now = store::connection_shared(&mut tx, workspace, id)
        .await
        .map_err(|e| internal(id, &e))?
        .ok_or(LendError::NotFound)?;
    // A connection's credential never changes (connecting again makes a new connection), so only
    // its state can have moved since it was read.
    lendable(&now, purpose)?;
    store::audit(
        &mut tx,
        principal,
        workspace,
        "accounts.lend",
        id,
        json!({
            "borrower": borrower,
            "purpose": purpose.as_str(),
            "provider": now.provider,
            "fields": now.credential_fields,
        }),
    )
    .await
    .map_err(|e| internal(id, &e))?;
    tx.commit().await.map_err(|e| internal(id, &pg(e)))?;
    Ok(Lent::new(now.provider, now.external_id, credential))
}

#[cfg(test)]
mod tests {
    use async_trait::async_trait;
    use ever_one_account_api::{LendError, LendPurpose, Unusable};
    use ever_one_core::{AccountId, Authorizer, OneError, Principal, SessionId, WorkspaceId};
    use time::OffsetDateTime;

    use super::{lendable, may_borrow, refusal, stopped};
    use crate::store::Connection;

    fn connection(state: &str, family: &str) -> Connection {
        let now = OffsetDateTime::now_utc();
        Connection {
            id: "acc_1".into(),
            workspace_id: "ws".into(),
            provider: "fake".into(),
            family: family.into(),
            name: "Small".into(),
            method: "token".into(),
            credential_backend: "ever".into(),
            credential_fields: vec!["account".into(), "token".into()],
            credential_erased_at: None,
            external_id: "acct-1".into(),
            external_name: "Small".into(),
            kinds_readable: Vec::new(),
            kinds_missing: Vec::new(),
            state: state.into(),
            last_error: None,
            verified_at: Some(now),
            scan_period_minutes: 60,
            not_before: None,
            created_by: None,
            created_at: now,
            updated_at: now,
            disconnected_by: None,
            disconnected_at: None,
            erase_failures: 0,
        }
    }

    /// Only an `ok` or `degraded` connection of the purpose's family is lent; a
    /// pending or disconnected one is not found, a revoked one is unavailable (for a reason the
    /// contract names), and another family is refused, revoked or not (connecting it again would
    /// not help). A state the table does not allow is internal.
    #[test]
    fn only_a_usable_connection_of_the_purposes_family_is_lent() {
        let purpose = LendPurpose::ComputeCloudAccount;
        for state in ["ok", "degraded"] {
            assert_eq!(
                lendable(&connection(state, "cloud"), purpose),
                Ok(()),
                "{state}"
            );
        }
        for state in ["pending", "disconnected"] {
            assert_eq!(
                lendable(&connection(state, "cloud"), purpose),
                Err(LendError::NotFound),
                "{state}"
            );
        }
        let mut gone = connection("ok", "cloud");
        gone.disconnected_at = Some(OffsetDateTime::now_utc());
        assert_eq!(lendable(&gone, purpose), Err(LendError::NotFound));
        assert_eq!(
            lendable(&connection("revoked", "cloud"), purpose),
            Err(LendError::Unavailable(Unusable::Revoked)),
        );
        for family in ["platform", "dns"] {
            for state in ["ok", "degraded", "revoked"] {
                assert_eq!(
                    lendable(&connection(state, family), purpose),
                    Err(LendError::Refused("compute.cloud_account")),
                    "{state} {family}"
                );
            }
            assert_eq!(
                lendable(&connection("pending", family), purpose),
                Err(LendError::NotFound),
                "pending {family}: not found, as any pending one"
            );
        }
        assert_eq!(
            lendable(&connection("paused", "cloud"), purpose),
            Err(LendError::Internal)
        );
    }

    /// When the credential cannot be opened, the connection read again says
    /// why: gone or disconnected is not found, revoked is unavailable; still lendable, the
    /// backend failed (`None`, internal). Only refusals write the `info` line.
    #[test]
    fn a_credential_that_cannot_be_opened_answers_as_the_connection_now_is() {
        let purpose = LendPurpose::ComputeCloudAccount;
        assert_eq!(stopped(None, purpose), Some(LendError::NotFound));
        assert_eq!(
            stopped(Some(&connection("disconnected", "cloud")), purpose),
            Some(LendError::NotFound)
        );
        assert_eq!(
            stopped(Some(&connection("revoked", "cloud")), purpose),
            Some(LendError::Unavailable(Unusable::Revoked))
        );
        for state in ["ok", "degraded"] {
            assert_eq!(
                stopped(Some(&connection(state, "cloud")), purpose),
                None,
                "{state}"
            );
        }
        for (e, outcome) in [
            (LendError::NotFound, Some("not_found")),
            (
                LendError::Unavailable(Unusable::Revoked),
                Some("unavailable"),
            ),
            (LendError::Refused("compute.cloud_account"), Some("refused")),
            (LendError::Internal, None),
        ] {
            assert_eq!(refusal(&e), outcome, "{e}");
        }
    }

    /// An authorizer that answers every check with one answer, and counts the checks.
    struct Answers(
        fn() -> ever_one_core::Result<()>,
        std::sync::atomic::AtomicUsize,
    );

    #[async_trait]
    impl Authorizer for Answers {
        async fn authorize(
            &self,
            _principal: &Principal,
            _workspace: WorkspaceId,
            permission: &str,
        ) -> ever_one_core::Result<()> {
            assert_eq!(permission, "accounts:read");
            self.1.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            (self.0)()
        }
    }

    /// The platform itself borrows without a check; a person borrows only
    /// with `accounts:read` in the workspace. A stranger to the workspace (not found there), a
    /// principal without the permission (forbidden), a person the workspace's sign-in policy
    /// stops (a sign-in method or a second factor required) and nobody signed
    /// in all find nothing, as for another workspace's connection; a failed check is internal.
    #[tokio::test]
    async fn only_the_platform_and_a_reader_of_the_workspaces_accounts_borrow() {
        let ws = WorkspaceId::new();
        let person = Principal::Account {
            account: AccountId::new(),
            session: SessionId::new(),
        };
        let allowed = || Ok(());
        let stranger = || Err(OneError::not_found("workspace"));
        let forbidden = || Err(OneError::forbidden("no accounts:read"));
        let sso = || {
            Err(OneError::SsoRequired(
                "sign in with the team's provider".into(),
            ))
        };
        let second_factor = || Err(OneError::SecondFactorRequired);
        let broken = || {
            Err(OneError::Upstream {
                service: "tenancy".into(),
                message: "down".into(),
            })
        };

        let refuses_all = Answers(stranger, 0.into());
        assert_eq!(
            may_borrow(&refuses_all, &Principal::System, ws, "acc_1").await,
            Ok(()),
            "the platform"
        );
        assert_eq!(
            may_borrow(&refuses_all, &Principal::Anonymous, ws, "acc_1").await,
            Err(LendError::NotFound),
            "nobody signed in"
        );
        assert_eq!(
            refuses_all.1.load(std::sync::atomic::Ordering::SeqCst),
            0,
            "neither is checked"
        );
        for (answer, expected) in [
            (allowed as fn() -> _, Ok(())),
            (stranger, Err(LendError::NotFound)),
            (forbidden, Err(LendError::NotFound)),
            (sso, Err(LendError::NotFound)),
            (second_factor, Err(LendError::NotFound)),
            (broken, Err(LendError::Internal)),
        ] {
            let authorizer = Answers(answer, 0.into());
            assert_eq!(
                may_borrow(&authorizer, &person, ws, "acc_1").await,
                expected
            );
            assert_eq!(
                authorizer.1.load(std::sync::atomic::Ordering::SeqCst),
                1,
                "a person is checked"
            );
        }
    }
}
