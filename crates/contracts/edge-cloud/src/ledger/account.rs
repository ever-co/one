//! An installation's account and database are resolved by the host. A release
//! can neither choose the database nor supply an executable statement.
use super::{CustomerLedger, LedgerCall, LedgerStatement, Reading};
use crate::{EdgeCloudProvider, ProviderError as Error};
use async_trait::async_trait;
use ever_one_account_api::{Credential, CredentialLender, LendError, LendPurpose};
use ever_one_core::WorkspaceId;
use std::sync::Arc;

/// The deployment host constructs this from a verified installation record.
pub struct LedgerAccount {
    /// Owning workspace.
    pub workspace: WorkspaceId,
    /// Connected cloud account in this workspace.
    pub connection: String,
    /// Provider account id of that connection.
    pub account: String,
    /// Installation to which the ledger belongs.
    pub target: String,
    /// Physical database id. Never inferred from the app's settings.
    pub database: String,
}

/// A named ledger with no alternate credential source or storage fallback.
pub struct AccountLedger {
    scope: LedgerAccount,
    provider: Arc<dyn EdgeCloudProvider>,
    lender: CredentialLender,
}

impl AccountLedger {
    /// Bind one installation. Pass only the edge controller's scoped lender.
    #[must_use]
    pub fn new(
        scope: LedgerAccount,
        provider: Arc<dyn EdgeCloudProvider>,
        lender: CredentialLender,
    ) -> Self {
        Self {
            scope,
            provider,
            lender,
        }
    }
}

/// A short-lived provider request, constructed only after a checked account loan.
pub struct LedgerRequest<'a> {
    scope: &'a LedgerAccount,
    credential: &'a Credential,
    statement: LedgerStatement,
    args: &'a [String],
}

impl LedgerRequest<'_> {
    /// Approved target, account and database.
    #[must_use]
    pub const fn scope(&self) -> &LedgerAccount {
        self.scope
    }
    /// Secret fields for the duration of this call only.
    #[must_use]
    pub const fn credential(&self) -> &Credential {
        self.credential
    }
    /// One fixed statement from the account ledger contract.
    #[must_use]
    pub const fn statement(&self) -> LedgerStatement {
        self.statement
    }
    /// Supply these as bound text parameters only.
    #[must_use]
    pub const fn params(&self) -> &[String] {
        self.args
    }
}

#[async_trait]
impl CustomerLedger for AccountLedger {
    async fn execute(&self, call: LedgerCall<'_>) -> Result<Option<Reading>, Error> {
        let scope = &self.scope;
        if scope.workspace != call.workspace
            || self.provider.id() != call.provider
            || scope.account != call.account
            || scope.connection != call.connection
            || scope.target != call.target
            || scope.database.is_empty()
            || call.args.len() != call.statement.arity()
            || call.args.get(1) != Some(&scope.target)
            || call
                .args
                .iter()
                .any(|a| a.is_empty() || a.len() > 4096 || a.chars().any(char::is_control))
        {
            return Err(Error::Conflict("ledger scope or parameters changed"));
        }
        let lent = self
            .lender
            .lend(
                call.actor,
                scope.workspace,
                &scope.connection,
                LendPurpose::EdgeCloud,
            )
            .await
            .map_err(|e| match e {
                LendError::Off | LendError::Internal => Error::Unavailable,
                _ => Error::Unauthorized,
            })?;
        if lent.provider != call.provider || lent.external_id != scope.account {
            return Err(Error::Conflict("connected ledger account changed"));
        }
        let request = LedgerRequest {
            scope,
            credential: &lent.credential,
            statement: call.statement,
            args: &call.args,
        };
        self.provider.query_ledger(&request).await
    }
}
