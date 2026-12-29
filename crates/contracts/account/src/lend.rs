//! Lending a connection's credential to another plugin (spec 081 plan D2).
//!
//! The `accounts` plugin owns every provider credential (plan D2): one credential per account, kept
//! in its secrets backend, never copied. Another plugin that needs it for one piece of work borrows
//! it through the [`CredentialLender`] slot, which `accounts` fills. H27's `compute` is meant to be
//! the first: a cloud account that names a connection (`account: acc_…`) opens its credential here
//! for each operation (a create, a read, a removal) instead of sealing a copy. Until H27 lands,
//! nothing borrows.
//!
//! A lend is for one [`LendPurpose`], by the plugin the purpose names, in one workspace.
//!
//! The slot:
//! - lends only through the copy the server bound to the purpose's plugin
//!   ([`LendPurpose::borrower`]); another plugin's copy, or the root's, is
//!   [`LendError::NotTheBorrower`], so the borrower the audit row names is the plugin that asked;
//! - installs the lender through the copy bound to the plugin that provides it (`accounts`), or
//!   the root's, only: every copy shares the lender, so any other plugin's would replace it for
//!   every borrower.
//!
//! The lender:
//! - answers the platform itself ([`Principal::System`]) and a principal that may read the
//!   workspace's connected accounts (`accounts:read`) only; for anyone else (a principal the
//!   workspace's sign-in policy stops included) the connection is [`LendError::NotFound`];
//! - looks the connection up in that workspace (another workspace's, a pending or a disconnected
//!   one is [`LendError::NotFound`]);
//! - lends only for a purpose its provider's family serves (a cloud account needs a cloud
//!   provider's connection): another family is [`LendError::Refused`], whether it is `ok`,
//!   `degraded` or `revoked`;
//! - lends only a connection that is `ok` or `degraded`: a `revoked` one is
//!   [`LendError::Unavailable`] with [`Unusable::Revoked`];
//! - writes one audit row per lend, before the credential leaves it.
//!
//! # What every lender does
//!
//! An implementor of [`Lend`] commits exactly one audit row before it returns `Ok`, naming the
//! borrower, the purpose and the principal, and never a value. A refused or failed lend writes
//! none. A disconnect or a revocation that commits before that row stops the lend.
//!
//! [`Lend`] has one implementor, the `accounts` plugin's, and changes together with it: a new
//! parameter of [`Lend::lend`] is a change to both. A borrower builds no [`Lent`]: a test's lender
//! uses [`Lent::new`], so a new field breaks no borrower.
//!
//! # What every borrower does
//!
//! The lender can check only that the connection is the given workspace's and that the principal
//! may read that workspace's connected accounts. The rest is the borrower's:
//! - pass the workspace of the action or job it serves, never one read from a row the caller
//!   chose: a cloud account is looked up in the action's workspace first, and only its connection
//!   id is passed on;
//! - authorize its own action for the principal before it borrows;
//! - pass the principal that asked: the person, their API key, the assistant or the workflow run. A
//!   job or a retry that a person's action started carries that person's principal to the lend.
//!   [`Principal::System`] borrows only for work the platform started itself (a reconcile, a
//!   scheduled job, a retry of the platform's own work), never on a person's behalf: any plugin can
//!   build it, and the lender does not check it;
//! - borrow once per operation and keep the [`Lent`] credential in memory for that operation
//!   only: never cache it, and store it nowhere (not in a table, an event, an audit row, a log
//!   line, an error or an answer). A revocation or a disconnect that commits after the lend does
//!   not recall what was lent; the next operation's lend is refused.

use std::sync::{Arc, PoisonError, RwLock};

use async_trait::async_trait;
use ever_one_core::{OneError, Principal, SlotBinding, WorkspaceId};

use crate::{Credential, Family};

/// What a credential is lent for. Each purpose names the plugin that borrows and the use; a new
/// one is a new variant (the contract grows additively).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum LendPurpose {
    /// `compute`'s cloud account that names a connection (H27 decision 6): the provider calls
    /// that create, read and remove its machines.
    ComputeCloudAccount,
    /// An edge target's per-operation session (spec 087, decision 21).
    EdgeCloud,
}

impl LendPurpose {
    /// The name on the wire and in the audit row.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::ComputeCloudAccount => "compute.cloud_account",
            Self::EdgeCloud => "edge-cloud.target",
        }
    }

    /// The family of provider whose connections may be lent for it.
    #[must_use]
    pub const fn family(self) -> Family {
        match self {
            Self::ComputeCloudAccount | Self::EdgeCloud => Family::Cloud,
        }
    }

    /// The plugin that borrows for it: only that plugin's copy of the slot lends for it.
    #[must_use]
    pub const fn borrower(self) -> &'static str {
        match self {
            Self::ComputeCloudAccount => "compute",
            Self::EdgeCloud => "edge-cloud",
        }
    }
}

/// A lent credential, with what the borrower needs to check it is the account it expects. `Debug`
/// prints the credential's field names only. A new field is additive: it is built with
/// [`Lent::new`].
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct Lent {
    /// The provider the connection is of (`digitalocean`, `fake`).
    pub provider: String,
    /// The account's id at the provider, as verified when it was connected.
    pub external_id: String,
    /// The credential, for this work only.
    pub credential: Credential,
}

impl Lent {
    /// A lent credential of the connection to `provider`'s account `external_id`.
    #[must_use]
    pub fn new(
        provider: impl Into<String>,
        external_id: impl Into<String>,
        credential: Credential,
    ) -> Self {
        Self {
            provider: provider.into(),
            external_id: external_id.into(),
            credential,
        }
    }
}

/// Why a connection cannot be lent now ([`LendError::Unavailable`]): a reason the platform names,
/// never text a lender wrote. A new reason is a new variant.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, thiserror::Error)]
#[non_exhaustive]
pub enum Unusable {
    /// The provider refused the credential (the connection is `revoked`).
    #[error("the provider refused its credential; connect the account again")]
    Revoked,
}

/// Why a credential was not lent. No variant carries a value or a lender's free text. A new reason
/// is a new variant, so a borrower matches with a wildcard arm.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[non_exhaustive]
pub enum LendError {
    /// No lender is installed (the `accounts` plugin is off).
    #[error("connected accounts are off")]
    Off,
    /// The plugin asking is not the one the purpose names (the purpose's name).
    #[error("this plugin cannot borrow for {0}")]
    NotTheBorrower(&'static str),
    /// No such connection in this workspace (another workspace's, a pending or disconnected one,
    /// none), or the principal may not read the workspace's connected accounts.
    #[error("no such connected account in this workspace")]
    NotFound,
    /// The connection cannot be lent now, for the reason given.
    #[error("the connected account cannot be used now: {0}")]
    Unavailable(Unusable),
    /// The connection is not of a provider this purpose needs.
    #[error("the connected account cannot be lent for {0}")]
    Refused(&'static str),
    /// The lender could not read its own state or the credential's backend.
    #[error("the connected account's credential could not be read")]
    Internal,
}

/// What the `accounts` plugin installs. See the module for what every lender does.
#[async_trait]
pub trait Lend: Send + Sync {
    /// Lends the credential of the connection `connection` of `workspace` for `purpose`, to the
    /// plugin `borrower`, on behalf of `principal`. `borrower` is the plugin the calling copy of
    /// the slot is bound to, never a value the caller chose ([`CredentialLender::lend`] takes
    /// none), and the slot has checked it is the purpose's. Before it returns `Ok`, it commits one
    /// audit row that names the borrower, the purpose and the principal; a refused or failed lend
    /// writes none.
    ///
    /// # Errors
    /// [`LendError::NotFound`], [`LendError::Unavailable`], [`LendError::Refused`],
    /// [`LendError::Internal`] (see the module).
    async fn lend(
        &self,
        borrower: &'static str,
        principal: &Principal,
        workspace: WorkspaceId,
        connection: &str,
        purpose: LendPurpose,
    ) -> Result<Lent, LendError>;
}

/// The slot the `accounts` plugin installs its lender into. Cloning shares the slot. The server
/// binds each plugin's copy ([`CredentialLender::bound_to`]): a copy lends only for the purposes of
/// the plugin it is bound to, and only the root's copy and the providing plugin's install the
/// lender.
#[derive(Clone, Default)]
pub struct CredentialLender {
    inner: Arc<RwLock<Option<Arc<dyn Lend>>>>,
    binding: SlotBinding,
}

impl std::fmt::Debug for CredentialLender {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("CredentialLender")
            .field("installed", &self.installed())
            .field("bound_to", &self.binding.caller())
            .finish_non_exhaustive()
    }
}

impl CredentialLender {
    /// An empty slot (the root's copy).
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// A copy of this slot (the same lender, installed or not) bound to `plugin`, which does not
    /// provide it: it lends for `plugin`'s purposes only, and its `install` is refused. The
    /// server binds each plugin's copy from the root's.
    ///
    /// # Errors
    /// `not-the-root` (forbidden) when this copy is bound already.
    pub fn bound_to(&self, plugin: &'static str) -> Result<Self, OneError> {
        Ok(Self {
            inner: Arc::clone(&self.inner),
            binding: self.binding.bind("credential lender", plugin, false)?,
        })
    }

    /// [`Self::bound_to`] for the plugin that provides the lender (`accounts`): its copy may also
    /// install it.
    ///
    /// # Errors
    /// `not-the-root` (forbidden) when this copy is bound already.
    pub fn bound_as_provider(&self, plugin: &'static str) -> Result<Self, OneError> {
        Ok(Self {
            inner: Arc::clone(&self.inner),
            binding: self.binding.bind("credential lender", plugin, true)?,
        })
    }

    /// Installs the lender, through the root's copy or the providing plugin's only (a later
    /// install there replaces it).
    ///
    /// # Errors
    /// `not-the-provider` (forbidden) through another plugin's copy; the lender is unchanged.
    pub fn install(&self, lender: Arc<dyn Lend>) -> Result<(), OneError> {
        self.binding.may_install("credential lender")?;
        *self.inner.write().unwrap_or_else(PoisonError::into_inner) = Some(lender);
        Ok(())
    }

    /// Whether a lender is installed (the `accounts` plugin is on).
    #[must_use]
    pub fn installed(&self) -> bool {
        self.current().is_some()
    }

    /// Lends through the installed lender ([`Lend::lend`]), to the plugin this copy is bound to.
    ///
    /// # Errors
    /// [`LendError::NotTheBorrower`] through a copy that is not bound to the purpose's plugin
    /// (the root's included), before the lender is asked; [`LendError::Off`] when none is
    /// installed; otherwise the lender's.
    pub async fn lend(
        &self,
        principal: &Principal,
        workspace: WorkspaceId,
        connection: &str,
        purpose: LendPurpose,
    ) -> Result<Lent, LendError> {
        let Some(borrower) = self
            .binding
            .caller()
            .filter(|caller| *caller == purpose.borrower())
        else {
            return Err(LendError::NotTheBorrower(purpose.as_str()));
        };
        match self.current() {
            Some(lender) => {
                lender
                    .lend(borrower, principal, workspace, connection, purpose)
                    .await
            }
            None => Err(LendError::Off),
        }
    }

    fn current(&self) -> Option<Arc<dyn Lend>> {
        self.inner
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }
}

#[cfg(test)]
mod tests {
    use std::sync::{Arc, Mutex};

    use async_trait::async_trait;
    use ever_one_core::{Principal, WorkspaceId};

    use super::{CredentialLender, Lend, LendError, LendPurpose, Lent, Unusable};
    use crate::{Credential, Family};

    /// What a recording lender was asked: the borrower, the workspace, the connection and the
    /// purpose.
    type Asked = (&'static str, WorkspaceId, String, &'static str);

    /// A lender that records what it was asked and lends one fixed credential.
    #[derive(Default)]
    struct Recording(Mutex<Vec<Asked>>);

    #[async_trait]
    impl Lend for Recording {
        async fn lend(
            &self,
            borrower: &'static str,
            _principal: &Principal,
            workspace: WorkspaceId,
            connection: &str,
            purpose: LendPurpose,
        ) -> Result<Lent, LendError> {
            self.0.lock().unwrap().push((
                borrower,
                workspace,
                connection.to_owned(),
                purpose.as_str(),
            ));
            Ok(Lent::new(
                "fake",
                "acct-1",
                Credential::new().with("token", "lent-value-not-printed"),
            ))
        }
    }

    /// Spec 081: the slot answers `Off` until `accounts` installs its lender; then a lend goes to
    /// it with the borrower, the workspace, the connection and the purpose. A lent credential's
    /// `Debug` names its fields, never a value, and no error carries one.
    #[tokio::test]
    async fn the_slot_lends_only_once_accounts_installs_its_lender() {
        let root = CredentialLender::new();
        let accounts = root.bound_as_provider("accounts").unwrap();
        let compute = root.bound_to("compute").unwrap();
        let ws = WorkspaceId::new();
        assert!(!compute.installed());
        assert_eq!(
            compute
                .lend(
                    &Principal::System,
                    ws,
                    "acc_1",
                    LendPurpose::ComputeCloudAccount
                )
                .await,
            Err(LendError::Off)
        );

        // Control: an installed lender answers, for this borrower, workspace, connection and
        // purpose.
        let recording = Arc::new(Recording::default());
        accounts.install(recording.clone()).unwrap();
        assert!(compute.installed(), "the copies share the slot");
        let lent = compute
            .lend(
                &Principal::System,
                ws,
                "acc_1",
                LendPurpose::ComputeCloudAccount,
            )
            .await
            .unwrap();
        assert_eq!(lent.provider, "fake");
        assert!(
            lent.credential
                .get("token")
                .is_some_and(|v| v.expose() == "lent-value-not-printed"),
            "the lent token is not the lender's"
        );
        assert_eq!(
            *recording.0.lock().unwrap(),
            vec![("compute", ws, "acc_1".to_owned(), "compute.cloud_account")]
        );
        let printed = format!("{lent:?} {compute:?}");
        assert!(!printed.contains("lent-value-not-printed"), "{printed}");
        assert!(printed.contains("token"), "control: {printed}");
    }

    /// Only the copy bound to the purpose's plugin borrows for it (not another plugin's, not the
    /// providing plugin's, not the root's), and only the providing plugin's copy (or the root's)
    /// installs the lender: another plugin's install is refused and the lender stays. The borrower
    /// the lender is told is the copy's binding: a copy bound to `dns` has no way to name `compute`
    /// (the slot's `lend` takes no borrower, the copy is never bound again, and a slot of its own
    /// bound to `compute` shares no lender).
    #[tokio::test]
    async fn only_the_purposes_plugin_borrows_and_only_accounts_installs() {
        let root = CredentialLender::new();
        let accounts = root.bound_as_provider("accounts").unwrap();
        let compute = root.bound_to("compute").unwrap();
        let dns = root.bound_to("dns").unwrap();
        let recording = Arc::new(Recording::default());
        accounts.install(recording.clone()).unwrap();
        let ws = WorkspaceId::new();
        let purpose = LendPurpose::ComputeCloudAccount;

        for (who, copy) in [("dns", &dns), ("accounts", &accounts), ("the root", &root)] {
            assert_eq!(
                copy.lend(&Principal::System, ws, "acc_1", purpose).await,
                Err(LendError::NotTheBorrower("compute.cloud_account")),
                "{who} borrows for compute"
            );
        }
        assert!(
            recording.0.lock().unwrap().is_empty(),
            "the lender is not asked for another plugin"
        );

        // Another plugin's copy cannot replace the lender: the next lend still goes to it.
        for copy in [&dns, &compute] {
            let refused = copy
                .install(Arc::new(Recording::default()))
                .unwrap_err()
                .to_string();
            assert!(refused.contains("not-the-provider"), "{refused}");
        }
        compute
            .lend(&Principal::System, ws, "acc_1", purpose)
            .await
            .expect("compute borrows");
        assert_eq!(
            *recording.0.lock().unwrap(),
            vec![("compute", ws, "acc_1".to_owned(), "compute.cloud_account")],
            "the installed lender is still the one asked, told compute's binding"
        );

        // A bound copy is never bound again: not as the borrower, not as the provider. So the
        // dns copy cannot become compute's to name it.
        for copy in [&dns, &accounts] {
            let again = copy.bound_to("compute").unwrap_err().to_string();
            assert!(again.contains("not-the-root"), "{again}");
            let again = copy.bound_as_provider("accounts").unwrap_err().to_string();
            assert!(again.contains("not-the-root"), "{again}");
        }
        // A slot of its own, bound to compute, is empty: it shares no lender with the server's.
        let own = CredentialLender::new().bound_to("compute").unwrap();
        assert_eq!(
            own.lend(&Principal::System, ws, "acc_1", purpose).await,
            Err(LendError::Off),
            "a slot of its own shares no lender"
        );
        assert_eq!(
            recording.0.lock().unwrap().len(),
            1,
            "nothing more was lent"
        );
    }

    #[tokio::test]
    async fn only_the_edge_session_can_borrow_for_a_target() {
        let purpose = LendPurpose::EdgeCloud;
        assert_eq!(purpose.family(), Family::Cloud);
        let root = CredentialLender::new();
        let recording = Arc::new(Recording::default());
        root.install(recording.clone()).unwrap();
        let ws = WorkspaceId::new();
        for id in ["edge-cloudflare", "target-edge", "compute"] {
            let copy = root.bound_to(id).unwrap();
            assert_eq!(
                copy.lend(&Principal::System, ws, "acc_1", purpose).await,
                Err(LendError::NotTheBorrower("edge-cloud.target"))
            );
        }
        let edge = root.bound_to("edge-cloud").unwrap();
        edge.lend(&Principal::System, ws, "acc_1", purpose)
            .await
            .unwrap();
        assert_eq!(
            *recording.0.lock().unwrap(),
            vec![("edge-cloud", ws, "acc_1".to_owned(), "edge-cloud.target")]
        );
    }

    #[test]
    fn a_cloud_account_borrows_only_a_cloud_providers_credential() {
        assert_eq!(LendPurpose::ComputeCloudAccount.family(), Family::Cloud);
        assert_eq!(LendPurpose::ComputeCloudAccount.borrower(), "compute");
        assert_eq!(
            LendPurpose::ComputeCloudAccount.as_str(),
            "compute.cloud_account"
        );
        assert_eq!(
            LendError::Refused(LendPurpose::ComputeCloudAccount.as_str()).to_string(),
            "the connected account cannot be lent for compute.cloud_account"
        );
        assert_eq!(
            LendError::NotTheBorrower(LendPurpose::ComputeCloudAccount.as_str()).to_string(),
            "this plugin cannot borrow for compute.cloud_account"
        );
    }

    /// Why a connection is unavailable is a reason the contract names, so a borrower matches it and
    /// its words are the platform's, never a lender's.
    #[test]
    fn an_unavailable_connection_says_why_in_the_contracts_words() {
        let revoked = LendError::Unavailable(Unusable::Revoked);
        assert!(matches!(revoked, LendError::Unavailable(Unusable::Revoked)));
        assert_eq!(
            revoked.to_string(),
            "the connected account cannot be used now: the provider refused its credential; \
             connect the account again"
        );
    }
}
