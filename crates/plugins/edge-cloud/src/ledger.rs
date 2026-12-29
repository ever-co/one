//! The customer's ledger wins. All ownership checks and the lease operation
//! are one parameterized SQLite statement in the named account database.

use ever_one_core::Principal;
use ever_one_edge_cloud_api::{
    EdgeUse, LedgerStatement, Phase, ProviderError as Error, Region, TIMEOUT,
};

use crate::{Controller, Evidence, LedgerCall, Reading};

impl Controller {
    pub(crate) async fn observe(
        &self,
        e: &Evidence,
        actor: &Principal,
        usage: EdgeUse<'_>,
        phase: &Phase,
    ) -> Result<Reading, Error> {
        self.read_ledger(e, actor, usage, phase, None).await
    }

    pub(super) async fn read_ledger(
        &self,
        e: &Evidence,
        actor: &Principal,
        usage: EdgeUse<'_>,
        phase: &Phase,
        prior: Option<u64>,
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
        let operation = if let Some(fence) = prior {
            if !matches!(usage, EdgeUse::Read) || fence == 0 {
                return Err(Error::Unauthorized);
            }
            args.push(format!("app:{}:{}", p.resource, p.environment));
            args.push(self.holder.clone());
            args.push(actor.account().ok_or(Error::Unauthorized)?.to_string());
            args.push(fence.to_string());
            LedgerStatement::Confirm
        } else if let EdgeUse::Write(program) = usage {
            args.push(format!("app:{}:{}", p.resource, p.environment));
            args.push(self.holder.clone());
            args.push(actor.account().ok_or(Error::Unauthorized)?.to_string());
            if phase == &Phase::Open {
                LedgerStatement::Claim
            } else {
                let (run, hash, generation) =
                    self.lease.get().ok_or(Error::Conflict("no active lease"))?;
                if run != program || *hash != p.hash()? {
                    return Err(Error::Conflict("different operation"));
                }
                args.push(generation.to_string());
                if matches!(phase, Phase::Commit(_)) {
                    args.push(self.subject.release_id.clone());
                    LedgerStatement::Settle
                } else {
                    LedgerStatement::Renew
                }
            }
        } else {
            LedgerStatement::Inspect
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
                statement: operation,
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
