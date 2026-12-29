//! The customer's ledger wins. All ownership checks and the lease operation
//! are one parameterized SQLite statement in the named account database.

use ever_one_core::Principal;
use ever_one_edge_cloud_api::{EdgeUse, Phase, ProviderError as Error, Region, TIMEOUT};

use crate::{Controller, Evidence, LedgerCall, Reading};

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

impl Controller {
    pub(crate) async fn observe(
        &self,
        e: &Evidence,
        actor: &Principal,
        usage: EdgeUse<'_>,
        phase: &Phase,
    ) -> Result<Reading, Error> {
        let p = &e.plan;
        let mut args = vec![
            self.services.owner.clone(),
            p.target.clone(),
            p.resource.clone(),
            p.environment.clone(),
            p.script.clone(),
            p.ledger.to_string(),
            p.settings.clone(),
            e.previous_release.clone(),
            match p.region {
                Region::Eu => "eu",
                Region::Us => "us",
                Region::None => "none",
            }
            .to_owned(),
            p.gateway.clone(),
            p.created.to_string(),
            e.checked_at.to_string(),
        ];
        let operation = if let EdgeUse::Write(program) = usage {
            args.push(format!("app:{}:{}", p.resource, p.environment));
            args.push(self.holder.clone());
            args.push(actor.account().ok_or(Error::Unauthorized)?.to_string());
            if phase == &Phase::Open {
                CLAIM
            } else {
                let (run, hash, generation) =
                    self.lease.get().ok_or(Error::Conflict("no active lease"))?;
                if run != program || *hash != p.hash()? {
                    return Err(Error::Conflict("different operation"));
                }
                args.push(generation.to_string());
                RENEW
            }
        } else {
            INSPECT
        };
        // One call to the account ledger and, at Before, the provider request.
        self.charge(p, usage, 1 + i32::from(matches!(phase, Phase::Before(_))))
            .await?;
        let read = self
            .services
            .ledger
            .execute(LedgerCall {
                actor,
                workspace: p.workspace,
                connection: &p.connection,
                provider: &p.provider,
                account: &p.account,
                target: &p.target,
                sql: format!("{OWNED}{operation}"),
                args,
            })
            .await;
        if let Err(Error::RateLimited(until)) = read {
            self.block_account(p, until).await?;
        }
        let reading = read?.ok_or(Error::Conflict("ownership or lease changed"))?;
        if !(0..86_400).contains(&reading.now.saturating_sub(e.checked_at))
            || (p.created != 0 && !(0..86_400).contains(&reading.now.saturating_sub(p.created)))
        {
            return Err(Error::Conflict("stale plan or capability report"));
        }
        if let EdgeUse::Write(program) = usage {
            if reading.generation == 0
                || reading.until.saturating_sub(reading.now) < 2 * TIMEOUT.as_secs().cast_signed()
            {
                return Err(Error::Conflict("invalid lease"));
            }
            if phase == &Phase::Open {
                self.lease
                    .set((program.to_owned(), p.hash()?, reading.generation))
                    .map_err(|_| Error::Conflict("attempt already opened"))?;
            } else if self
                .lease
                .get()
                .is_none_or(|(_, _, fence)| *fence != reading.generation)
            {
                return Err(Error::Conflict("lease lost"));
            }
        }
        Ok(reading)
    }
}
