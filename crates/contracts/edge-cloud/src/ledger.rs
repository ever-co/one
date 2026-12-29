//! Customer-owned account ledger, separate from the control plane's copy.

use super::ProviderError;
use async_trait::async_trait;

/// A statement chosen by the controller. No SQL originates in the caller's
/// request or in a release. Argument numbers start at one.
pub struct LedgerCall<'a> {
    /// Original actor for the account-scoped session.
    pub actor: &'a ever_one_core::Principal,
    /// Workspace of the authenticated action or program.
    pub workspace: ever_one_core::WorkspaceId,
    /// Connected account to borrow for this operation.
    pub connection: &'a str,
    /// Provider id.
    pub provider: &'a str,
    /// Account id checked against the selected connection.
    pub account: &'a str,
    /// Target selecting this installation's own ledger.
    pub target: &'a str,
    /// Single statement with numbered parameters.
    pub sql: String,
    /// Bound text parameters.
    pub args: Vec<String>,
}

/// The lease as observed by the database's clock in the same statement.
#[derive(Clone, Copy, Debug)]
pub struct Reading {
    /// Database time, Unix seconds.
    pub now: i64,
    /// Owner generation or zero on a read.
    pub generation: u64,
    /// Lease expiry or zero on a read.
    pub until: i64,
}

/// A named, authenticated account ledger. Implement with the provider's
/// ledger-query session. Never fall back to a local copy on an error.
#[async_trait]
pub trait CustomerLedger: Send + Sync {
    /// Execute against this target's database once. Zero rows indicates an
    /// ownership conflict, changed record or lost lease. Reject multiple rows.
    async fn execute(&self, call: LedgerCall<'_>) -> Result<Option<Reading>, ProviderError>;
}
