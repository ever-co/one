//! Customer-owned account ledger, separate from the control plane's copy.

mod account;
pub use account::{AccountLedger, LedgerAccount, LedgerRequest};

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
    /// Operation selected by the controller.
    pub statement: LedgerStatement,
    /// Bound text parameters.
    pub args: Vec<String>,
}

/// The lease as observed by the database's clock in the same statement.
#[derive(Clone, Copy, Debug)]
pub struct Reading {
    /// Database time, Unix seconds.
    pub now: i64,
    /// Owner generation, or zero for a plain ownership read.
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

// Claim and renewal are conditional on *both* resources still being ours.
// Neither a matching name alone nor the local PostgreSQL copy is sufficient.
const OWNED: &str = "
WITH owned AS (
 SELECT 1 WHERE (SELECT value FROM meta WHERE key='control_plane')=?1
 AND EXISTS (SELECT 1 FROM records WHERE target=?2 AND app=?3 AND environment=?4
    AND kind='script' AND state='owned' AND name=?5 AND provider_id=?5
    AND version=CAST(?6 AS INTEGER) AND settings_hash=?7 AND release=?8 AND region=?9)
 AND EXISTS (SELECT 1 FROM records WHERE target=?2 AND kind='gateway'
    AND state='owned' AND name=?10 AND provider_id=?10)
 AND (CAST(?11 AS INTEGER) = 0 OR unixepoch() - CAST(?11 AS INTEGER) BETWEEN 0 AND 86399)
 AND unixepoch() - CAST(?12 AS INTEGER) BETWEEN 0 AND 86399
) ";
const INSPECT: &str = "SELECT unixepoch() AS now, 0 AS fence, 0 AS until FROM owned";
const CLAIM: &str = "
INSERT INTO leases(scope,holder,person,place,reason,until,fence)
 SELECT ?13,?14,?15,?1,'upload',unixepoch()+120,1 FROM owned WHERE 1
 ON CONFLICT(scope) DO UPDATE SET holder=excluded.holder,person=excluded.person,
    place=excluded.place,reason=excluded.reason,until=excluded.until,fence=leases.fence+1
 WHERE leases.until <= unixepoch()
 RETURNING unixepoch() AS now, fence, until";
const RENEW: &str = "
UPDATE leases SET until=CASE WHEN until<=unixepoch()+90 THEN unixepoch()+120 ELSE until END
 WHERE scope=?13 AND holder=?14 AND person=?15 AND place=?1 AND fence=CAST(?16 AS INTEGER)
 AND until>unixepoch() AND EXISTS (SELECT 1 FROM owned)
 RETURNING unixepoch() AS now, fence, until";

// Settle exactly one reviewed script. The owner, previous release and revision,
// plan lifetime, live lease generation and its remaining time are one CAS.
const SETTLE: &str = "
UPDATE records SET release=?17, version=version+1
 WHERE target=?2 AND app=?3 AND environment=?4 AND kind='script' AND state='owned'
 AND name=?5 AND provider_id=?5 AND version=CAST(?6 AS INTEGER) AND version < 9007199254740991
 AND settings_hash=?7 AND release=?8 AND region=?9 AND ?17<>?8
 AND EXISTS (SELECT 1 FROM owned)
 AND EXISTS (SELECT 1 FROM leases WHERE scope=?13 AND holder=?14 AND person=?15 AND place=?1
 AND fence=CAST(?16 AS INTEGER) AND until>=unixepoch()+60)
 RETURNING unixepoch() AS now, CAST(?16 AS INTEGER) AS fence,
 (SELECT until FROM leases WHERE scope=?13) AS until";

// Confirm a lost settlement reply against the original generation, never a new
// lease. A zero expiry means this observation authorizes no provider operation.
const CONFIRM: &str = "
SELECT unixepoch() AS now, fence, 0 AS until FROM leases
 WHERE scope=?13 AND holder=?14 AND person=?15 AND place=?1 AND reason='upload'
 AND fence=CAST(?16 AS INTEGER) AND EXISTS (SELECT 1 FROM owned)";

/// The only supported account ledger operations. A driver cannot accept free-form SQL.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LedgerStatement {
    /// Read ownership under the database clock.
    Inspect,
    /// Acquire a free or expired lease, incrementing the fence.
    Claim,
    /// Renew only the same unexpired generation.
    Renew,
    /// Mark the verified candidate current under the same ownership and fence.
    Settle,
    /// Read the exact successor record under the original holder. Never renew.
    Confirm,
}

impl LedgerStatement {
    /// SQLite dialect for customer account storage. Execute as a single statement.
    #[must_use]
    pub fn sql(self) -> String {
        let action = match self {
            Self::Inspect => INSPECT,
            Self::Claim => CLAIM,
            Self::Renew => RENEW,
            Self::Settle => SETTLE,
            Self::Confirm => CONFIRM,
        };
        format!("{OWNED}{action}")
    }
    const fn arity(self) -> usize {
        match self {
            Self::Inspect => 12,
            Self::Claim => 15,
            Self::Renew | Self::Confirm => 16,
            Self::Settle => 17,
        }
    }
}
