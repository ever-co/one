//! An installation's account and database are resolved by the host. A release
//! can neither choose the database nor supply an executable statement.
use super::{CustomerLedger, LedgerCall, LedgerStatement, Reading};
use crate::{
    EdgeCloudProvider, Invocation, InvocationRequest, InvocationSource, ProviderError as Error,
    UploadPlan,
};
use async_trait::async_trait;
use ever_one_account_api::{Credential, CredentialLender, LendError, LendPurpose};
use ever_one_core::{Principal, WorkspaceId};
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
        let credential = self.credential(call.actor).await?;
        let request = LedgerRequest {
            scope,
            credential: &credential,
            statement: call.statement,
            args: &call.args,
        };
        self.provider.query_ledger(&request).await
    }
}

impl AccountLedger {
    async fn credential(&self, actor: &Principal) -> Result<Credential, Error> {
        let scope = &self.scope;
        let lent = self
            .lender
            .lend(
                actor,
                scope.workspace,
                &scope.connection,
                LendPurpose::EdgeCloud,
            )
            .await
            .map_err(|e| match e {
                LendError::Off | LendError::Internal => Error::Unavailable,
                _ => Error::Unauthorized,
            })?;
        if lent.provider != self.provider.id() || lent.external_id != scope.account {
            return Err(Error::Conflict("connected ledger account changed"));
        }
        Ok(lent.credential)
    }
}

#[async_trait]
impl InvocationSource for AccountLedger {
    async fn observed_version(
        &self,
        actor: &Principal,
        plan: &UploadPlan,
        invocation: &Invocation,
    ) -> Result<Option<String>, Error> {
        let scope = &self.scope;
        plan.hash()?;
        if plan.rollout.is_none()
            || scope.workspace != plan.workspace
            || self.provider.id() != plan.provider
            || scope.account != plan.account
            || scope.connection != plan.connection
            || scope.target != plan.target
            || scope.database.is_empty()
            || plan.created <= 0
            || !(0..86_400).contains(&invocation.issued_at.saturating_sub(plan.created))
            || !(200..300).contains(&invocation.status)
        {
            return Err(Error::Conflict("invocation outside the approved scope"));
        }
        let credential = self.credential(actor).await?;
        self.provider
            .invocation_version(&InvocationRequest {
                account: &scope.account,
                script: &plan.script,
                invocation,
                credential: &credential,
            })
            .await
    }
}
