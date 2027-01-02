//! An isolated simulation. No payment, cloud, terminal, or host capability crosses this boundary.
//! Time is supplied by the transaction (microseconds since the epoch) or a test clock.

use std::collections::BTreeMap;

use ever_one_core::OneError;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use time::{Date, Month, OffsetDateTime, format_description::well_known::Rfc3339};

use super::Op;

#[cfg(test)]
mod delivery;
pub(super) mod funding;
pub(super) mod queue;
use queue::Placement;

pub(super) const MAX_SECONDS: u32 = 31 * 86_400;
const SECOND: i64 = 1_000_000;
const SNAP_RATE: u64 = 7;
const LIMIT: u64 = 100_000_000_000; // $100 in simulated credit
const CENT: u64 = 10_000_000;
const RECOVERY: i64 = 72 * 3600 * SECOND;
const VERSION: &str = "simulation-1";

fn new_id(prefix: &str) -> String {
    format!(
        "sim_{prefix}_{}",
        ulid::Ulid::new().to_string().to_lowercase()
    )
}

fn timestamp(us: i64) -> Result<String, OneError> {
    OffsetDateTime::from_unix_timestamp_nanos(i128::from(us) * 1000)
        .map_err(OneError::internal)?
        .format(&Rfc3339)
        .map_err(OneError::internal)
}

#[derive(Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub(super) enum Kind {
    Vm,
    Runner,
    Snapshot,
}

#[derive(Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
enum Size {
    C4,
    C8,
    C16,
    C32,
}

impl Size {
    fn cpu(self) -> u32 {
        match self {
            Self::C4 => 4,
            Self::C8 => 8,
            Self::C16 => 16,
            Self::C32 => 32,
        }
    }

    fn disk(self) -> u32 {
        self.cpu() * 8
    }
    fn rate(self) -> u64 {
        u64::from(self.cpu()) * 750
    }
}

pub(super) fn catalog(enabled: bool) -> Value {
    if !enabled {
        return json!({"enabled":false, "mode":"simulation","sizes":[]});
    }
    let sizes: Vec<_> = [Size::C4, Size::C8, Size::C16, Size::C32]
        .into_iter()
        .map(|s| {
            json!({"id":s,"vcpu":s.cpu(),"memoryGiB":s.cpu()*2,
            "diskGiB":s.disk(),"nanoUsdPerSecond":s.rate().to_string()})
        })
        .collect();
    json!({"enabled":true, "mode":"simulation", "currency":"USD", "rateVersion": VERSION,
        "region":"test-1","imageId":"linux-test","sizes":sizes,"maxSeconds":MAX_SECONDS,
        "maxRunnerSeconds":21600,"snapshotNanoUsdPerGiBSecond": SNAP_RATE.to_string(),
        "spendLimitNanoUsd":LIMIT.to_string()})
}

#[derive(Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub(super) enum Order {
    Create,
    Start,
    Restore,
    Runner,
    Snapshot,
}

#[derive(Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
enum Approval {
    Required,
    Pending,
    Approved,
    Rejected,
    Withdrawn,
}

/// One policy per installation. Each workspace accounts separately, across all
/// API keys held by the same account, including keys rotated since an order.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct AgentLimits {
    per_order_nano_usd: u64,
    budget_nano_usd: u64,
    max_concurrent: u32,
    max_seconds: u32,
}

impl AgentLimits {
    pub(crate) fn validate(self) -> Result<(), &'static str> {
        if self.per_order_nano_usd == 0
            || self.per_order_nano_usd > self.budget_nano_usd
            || self.budget_nano_usd > LIMIT
            || !(1..=256).contains(&self.max_concurrent)
            || !(1..=MAX_SECONDS).contains(&self.max_seconds)
        {
            return Err(
                "invalid rental_agent_limits: positive order cap within the account and simulation budgets, concurrency 1-256 and duration 1-2678400 required",
            );
        }
        Ok(())
    }

    pub(super) fn view(self) -> Value {
        json!({
            "perOrderNanoUsd":self.per_order_nano_usd.to_string(),
            "budgetNanoUsd":self.budget_nano_usd.to_string(),
            "maxConcurrent":self.max_concurrent,
            "maxSeconds":self.max_seconds,
            "scope":"workspace-account",
        })
    }

    fn check_order(self, q: &Quote) -> Result<(), OneError> {
        if q.seconds > self.max_seconds || q.maximum > self.per_order_nano_usd {
            return Err(OneError::forbidden(
                "simulated order exceeds the agent's per-order limits",
            ));
        }
        Ok(())
    }
}

fn key_owner(caller: &str) -> Option<&str> {
    let (owner, key) = caller.strip_prefix("key:")?.split_once(':')?;
    (!owner.is_empty() && !key.is_empty()).then_some(owner)
}

#[derive(Clone, Serialize, Deserialize)]
struct Quote {
    caller: String,
    #[serde(default)]
    queued_delivery: bool,
    #[serde(default)]
    approval: Option<Approval>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    agent_limits: Option<AgentLimits>,
    expires: i64,
    order: Order,
    source_generation: Option<String>,
    intent: Value,
    kind: Kind,
    size: Size,
    seconds: u32,
    rate: u64,
    // Older simulation-1 rows predate the separate storage basis.
    #[serde(default)]
    disk_gib: Option<u32>,
    #[serde(default)]
    storage_unit_rate: Option<u64>,
    maximum: u64,
    version: String,
}

impl Quote {
    fn disk(&self) -> u32 {
        self.disk_gib.unwrap_or(match self.size {
            Size::C4 => 32,
            Size::C8 => 64,
            Size::C16 => 128,
            Size::C32 => 256,
        })
    }

    fn storage_rate(&self) -> u64 {
        // The original rate is part of the persisted format, independent of today's catalog.
        self.storage_unit_rate.unwrap_or(7)
    }

    fn response(&self, id: &str) -> Result<Value, OneError> {
        let mut reply = json!({
            "mode":"simulation","quoteId":id, "intent":self.intent, "operation":self.order,
            "expiresAt":timestamp(self.expires)?, "rateVersion":self.version, "currency":"USD",
            "nanoUsdPerSecond": self.rate.to_string(), "subtotalNanoUsd":self.maximum.to_string(),
            "taxNanoUsd":"0", "totalNanoUsd": self.maximum.to_string(), "autoRenew":false,
        });
        if self.queued_delivery {
            queue::describe(&mut reply);
        }
        if self.kind == Kind::Snapshot {
            reply["nanoUsdPerGiBSecond"] = json!(self.storage_rate().to_string());
            reply["logicalGiB"] = json!(self.disk());
        } else if self.kind == Kind::Vm {
            reply["recoverySeconds"] = json!(RECOVERY / SECOND);
        }
        if let Some(limits) = self.agent_limits {
            reply["agentLimits"] = limits.view();
        }
        if let Some(state) = self.approval {
            let mut identity = self.caller.split(':');
            reply["approval"] = json!(state);
            // Only the account and kind are visible in a manager's queue. The full
            // credential binding stays on the server for acceptance and replay.
            reply["requester"] = json!({"kind":identity.next(),"accountId":identity.next()});
        }
        Ok(reply)
    }
}

/// Each restart appends an interval. Keep the old interval for accounting.
#[derive(Serialize, Deserialize)]
struct Lease {
    id: String,
    generation: String,
    // Historical intervals stay in the same budget without inventing a SQL hold.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    quote_id: Option<String>,
    quote: Quote,
    start: i64,
    stop: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    placement: Option<Placement>,
}

impl Lease {
    fn deadline(&self) -> i64 {
        self.start + i64::from(self.quote.seconds) * SECOND
    }

    fn end(&self) -> i64 {
        self.stop.unwrap_or_else(|| self.deadline())
    }

    fn state(&self, now: i64) -> &'static str {
        if let Some(state) = self.undelivered() {
            return state;
        }
        match self.quote.kind {
            Kind::Vm if now >= self.end() + RECOVERY => "expired",
            Kind::Vm if now >= self.end() => "stopped",
            Kind::Runner if self.stop.is_some() => "cancelled",
            Kind::Runner if now >= self.deadline() => "completed",
            Kind::Runner => "running",
            Kind::Snapshot if now >= self.deadline() => "expired",
            _ => "ready",
        }
    }

    fn billed(&self, now: i64) -> u64 {
        if self.undelivered().is_some() {
            return 0;
        }
        let elapsed = now.min(self.end()).saturating_sub(self.start).max(0);
        elapsed.unsigned_abs().div_ceil(SECOND.unsigned_abs())
    }

    fn rate(&self) -> u64 {
        if self.quote.kind == Kind::Snapshot {
            u64::from(self.quote.disk()) * self.quote.storage_rate()
        } else {
            self.quote.rate
        }
    }

    fn exposure(&self, now: i64) -> u64 {
        if let Some(state) = self.undelivered() {
            return if state == "queued" {
                self.quote.maximum
            } else {
                0
            };
        }
        if now < self.end() {
            // A capture has a known size at delivery. Release the excess upper bound.
            self.rate() * u64::from(self.quote.seconds)
        } else {
            self.billed(now) * self.rate()
        }
    }

    fn accrued(&self, now: i64) -> u64 {
        self.billed(now) * self.rate()
    }

    fn view(&self, now: i64) -> Result<Value, OneError> {
        let billed = self.billed(now);
        let accrued = self.accrued(now);
        let held = self.exposure(now).saturating_sub(accrued);
        let mut result = json!({
            "id":self.id,"operationId":self.generation,"mode":"simulation",
            "size":self.quote.size,"state":self.state(now),
            "currency":"USD","rateVersion":self.quote.version,
            "billedSeconds":billed,"accruedNanoUsd":accrued.to_string(),"heldNanoUsd":held.to_string(),
            "releasedNanoUsd":(self.quote.maximum-accrued-held).to_string(),
            "nanoUsdPerSecond":self.rate().to_string(),
        });
        for key in [
            "kind",
            "region",
            "seconds",
            "sourceId",
            "repository",
            "jobRef",
            "imageId",
        ] {
            if let Some(value) = self.quote.intent.get(key) {
                result[key] = value.clone();
            }
        }
        if self.quote.kind == Kind::Snapshot {
            result["gib"] = json!(self.quote.disk());
        }
        if let Some(placement) = &self.placement {
            placement.describe(&mut result)?;
            if self.undelivered().is_some() {
                if let Some(stop) = self.stop {
                    result["endedAt"] = json!(timestamp(stop)?);
                }
                return Ok(result);
            }
        }
        result["startedAt"] = json!(timestamp(self.start)?);
        result["deadline"] = json!(timestamp(self.deadline())?);
        if now >= self.end() {
            result["endedAt"] = json!(timestamp(self.end())?);
            if self.quote.kind == Kind::Vm {
                result["recoverUntil"] = json!(timestamp(self.end() + RECOVERY)?);
            }
        }
        Ok(result)
    }
}

#[derive(Default)]
struct Period {
    vm: u64,
    runner: u64,
    snapshot: u64,
}

/// Split a continuous interval at UTC month boundaries. Subtract cumulative
/// quantities so a second straddling midnight never appears on both sides.
fn periods(leases: &[Lease], now: i64) -> Result<Vec<Value>, OneError> {
    let mut months = BTreeMap::<String, Period>::new();
    for lease in leases.iter().filter(|l| l.undelivered().is_none()) {
        let mut cursor = lease.start;
        let until = now.min(lease.end());
        while cursor < until {
            let date = OffsetDateTime::from_unix_timestamp_nanos(i128::from(cursor) * 1000)
                .map_err(OneError::internal)?
                .date();
            let year = date.year() + i32::from(date.month() == Month::December);
            let next = Date::from_calendar_date(year, date.month().next(), 1)
                .map_err(OneError::internal)?
                .midnight()
                .assume_utc()
                .unix_timestamp()
                * SECOND;
            let end = until.min(next);
            let amount = lease.accrued(end) - lease.accrued(cursor);
            if amount > 0 {
                let month = format!("{:04}-{:02}", date.year(), u8::from(date.month()));
                let period = months.entry(month).or_default();
                match lease.quote.kind {
                    Kind::Vm => period.vm += amount,
                    Kind::Runner => period.runner += amount,
                    Kind::Snapshot => period.snapshot += amount,
                }
            }
            cursor = end;
        }
    }

    // Calculate carry in chronological order, then present the newest month first.
    let mut rows = Vec::with_capacity(months.len());
    let mut carry = 0;
    for (month, p) in months {
        let accrued = p.vm + p.runner + p.snapshot;
        let total = accrued + carry;
        rows.push(json!({
            "month":month,"accruedNanoUsd":accrued.to_string(),
            "vmNanoUsd":p.vm.to_string(),"runnerNanoUsd":p.runner.to_string(),
            "snapshotNanoUsd":p.snapshot.to_string(),
            "openingRemainderNanoUsd":carry.to_string(),
            "wholeCents":(total / CENT).to_string(),
            "remainderNanoUsd":(total % CENT).to_string(),
        }));
        carry = total % CENT;
    }
    rows.reverse();
    Ok(rows)
}

#[derive(Serialize, Deserialize)]
struct Receipt {
    fingerprint: Value,
    response: Value,
}

/// One small, bounded sandbox per team. Expiry is derived from the transaction clock,
/// so reads and deadlines never depend on an HTTP request staying connected.
#[derive(Default, Serialize, Deserialize)]
#[serde(default)]
pub(super) struct Simulation {
    // Delivery can be durable before its acknowledgement reaches the journal.
    // Load these IDs from this workspace's receipts for manager reviews only.
    #[serde(skip)]
    pub(super) assigned: std::collections::BTreeSet<String>,
    #[serde(skip)]
    pub(super) queued_delivery: bool,
    // Installation policy comes from the current host, never from a saved journal.
    #[serde(skip)]
    pub(super) agent_approval: bool,
    #[serde(skip)]
    pub(super) agent_limits: Option<AgentLimits>,
    // A clock correction cannot reopen a stopped lease or undo released credit.
    last_change: i64,
    quotes: BTreeMap<String, Quote>,
    leases: Vec<Lease>,
    receipts: BTreeMap<String, Receipt>,
    // At most one entry per generation. Older journals have no pending events.
    pending_closes: std::collections::BTreeSet<String>,
}

pub(super) struct Outcome {
    pub(super) response: Value,
    pub(super) changed: bool,
}

impl Outcome {
    fn read(response: Value) -> Self {
        Self {
            response,
            changed: false,
        }
    }
}

fn positive(input: &Value, key: &str, max: u32) -> Result<u32, OneError> {
    input[key]
        .as_u64()
        .and_then(|n| u32::try_from(n).ok())
        .filter(|n| (1..=max).contains(n))
        .ok_or_else(|| OneError::invalid(format!("{key} must be an integer from 1 to {max}")))
}

fn field<'a>(input: &'a Value, key: &str) -> Result<&'a str, OneError> {
    input[key]
        .as_str()
        .filter(|x| !x.is_empty())
        .ok_or_else(|| OneError::invalid(format!("{key} is required")))
}

fn size(input: &Value) -> Result<Size, OneError> {
    serde_json::from_value(input["size"].clone()).map_err(|_| OneError::invalid("unknown size"))
}

fn only(input: &Value, keys: &[&str]) -> Result<(), OneError> {
    if input.as_object().is_none_or(|o| {
        o.keys().any(|k| {
            !matches!(k.as_str(), "kind" | "region" | "seconds") && !keys.contains(&k.as_str())
        })
    }) {
        return Err(OneError::invalid("unexpected fields for this operation"));
    }
    Ok(())
}

fn identifier(s: &str, extra: &[u8]) -> bool {
    !s.is_empty()
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || extra.contains(&b))
}

fn runner(input: &Value) -> Result<Size, OneError> {
    only(input, &["size", "repository", "jobRef"])?;
    let repo = field(input, "repository")?;
    let job = field(input, "jobRef")?;
    if !repo.split_once('/').is_some_and(|(owner, name)| {
        identifier(owner, b"_-") && identifier(name, b"._-") && name != "." && name != ".."
    }) || !identifier(job, b"._:-")
    {
        return Err(OneError::invalid(
            "provide an owner/repository and a simulated job reference",
        ));
    }
    size(input)
}

impl Simulation {
    // Only the transaction that appends the opening event schedules a close. Never
    // include an actor, repository, credential, raw request or quote in an event.
    pub(super) fn opened(&mut self, operation: &str) -> Result<(OffsetDateTime, Value), OneError> {
        let lease = self
            .leases
            .iter()
            .find(|l| l.generation == operation && l.undelivered().is_none())
            .ok_or_else(|| OneError::internal("missing new simulation interval"))?;
        let deadline =
            OffsetDateTime::from_unix_timestamp_nanos(i128::from(lease.deadline()) * 1000)
                .map_err(OneError::internal)?;
        let event = lease.event(lease.start)?;
        if !self.pending_closes.insert(operation.to_owned()) {
            return Err(OneError::internal("duplicate simulation interval"));
        }
        Ok((deadline, event))
    }

    pub(super) fn closed(&mut self, operation: &str, now: i64) -> Result<Option<Value>, OneError> {
        if !self.pending_closes.contains(operation) {
            return Ok(None);
        }
        // A restart shares the VM ID. Resolve the specific generation, even when
        // someone started a later one while the queue was offline.
        let lease = self
            .leases
            .iter()
            .find(|l| l.generation == operation)
            .ok_or_else(|| OneError::internal("missing simulation interval"))?;
        let end = lease.end();
        if now.max(self.last_change) < end {
            return Err(OneError::conflict("simulation interval has not ended"));
        }
        let event = lease.event(end)?;
        self.pending_closes.remove(operation);
        self.last_change = self.last_change.max(end);
        Ok(Some(event))
    }

    fn approvals(&self, caller: &str, now: i64) -> Result<Value, OneError> {
        if !caller.starts_with("user:") {
            return Err(OneError::forbidden(
                "a signed-in manager must review this simulation",
            ));
        }
        let items = self
            .quotes
            .iter()
            .filter(|(_, q)| {
                now < q.expires
                    && q.version == VERSION
                    && matches!(q.approval, Some(Approval::Pending | Approval::Approved))
            })
            .map(|(id, q)| q.response(id))
            .collect::<Result<Vec<_>, _>>()?;
        // Keep consumed orders separate so an older client cannot present an
        // accepted order as a quote or resubmit a stale rejection as a stop.
        let queued = self.queued_approvals()?;
        Ok(json!({"mode":"simulation","items":items,"queued":queued}))
    }

    fn review(
        &mut self,
        caller: &str,
        op: Op,
        input: &Value,
        now: i64,
    ) -> Result<Outcome, OneError> {
        let id = field(input, "id")?;
        let deciding = matches!(op, Op::DecideApproval);
        if deciding && !caller.starts_with("user:") {
            return Err(OneError::forbidden(
                "a signed-in manager must review this simulation",
            ));
        }
        if deciding && input["decision"] == "withdraw" {
            return self.withdraw_approval(id, input, now);
        }
        if input.get("operationId").is_some() {
            return Err(OneError::invalid("only a withdrawal takes an operation ID"));
        }
        let q = self
            .quotes
            .get_mut(id)
            .filter(|q| {
                q.expires > now
                    && q.version == VERSION
                    && if deciding {
                        q.approval.is_some() && q.approval != Some(Approval::Required)
                    } else {
                        q.caller == caller
                    }
            })
            .ok_or_else(|| OneError::not_found("expired, unknown or consumed quote"))?;
        if matches!(op, Op::QuoteStatus) {
            return Ok(Outcome::read(q.response(id)?));
        }
        // A manager can still reject a stale request. A replacement policy
        // requires a fresh quote and a new human decision before any commitment.
        if !(deciding && input["decision"] == "reject") {
            if q.queued_delivery != self.queued_delivery {
                return Err(OneError::conflict(
                    "delivery mode changed, request a new quote",
                ));
            }
            if q.agent_limits != self.agent_limits {
                return Err(OneError::conflict(
                    "agent limits changed, request a new quote",
                ));
            }
            if let Some(limits) = q.agent_limits {
                limits.check_order(q)?;
            }
        }
        // The quote ID is the idempotency key. A repeat cannot reopen a rejected
        // request, change its cost, replace its caller or move the expiry.
        let previous = q
            .approval
            .ok_or_else(|| OneError::conflict("quote does not require approval"))?;
        let next = if deciding {
            if field(input, "maxNanoUsd")? != q.maximum.to_string() {
                return Err(OneError::conflict(
                    "review the exact simulated quote amount",
                ));
            }
            match field(input, "decision")? {
                "approve" if previous != Approval::Rejected => Approval::Approved,
                "approve" => return Err(OneError::conflict("a rejection is final")),
                "reject" => Approval::Rejected,
                _ => return Err(OneError::invalid("expected approve or reject")),
            }
        } else if previous == Approval::Required {
            Approval::Pending
        } else {
            previous
        };
        q.approval = Some(next);
        Ok(Outcome {
            response: q.response(id)?,
            changed: previous != next,
        })
    }

    // At most 256 intervals at a bounded price and duration fit well within u64.
    // Use this same exposure for admission and for the balance seen by every client.
    fn exposure(&self, now: i64) -> u64 {
        self.leases.iter().map(|lease| lease.exposure(now)).sum()
    }

    fn check_limits(&self, q: &Quote, caller: &str, max: &str, now: i64) -> Result<(), OneError> {
        if caller.starts_with("user:") {
            return Ok(());
        }
        if q.agent_limits != self.agent_limits {
            return Err(OneError::conflict(
                "agent limits changed, request a new quote",
            ));
        }
        let Some(limits) = self.agent_limits else {
            return Ok(());
        };
        let owner = key_owner(caller)
            .ok_or_else(|| OneError::forbidden("an explicit API key is required"))?;
        if q.approval != Some(Approval::Approved) || max != q.maximum.to_string() {
            return Err(OneError::forbidden(
                "exact approved simulation ceiling required",
            ));
        }
        limits.check_order(q)?;
        // This runs while holding the same workspace lock as the receipt,
        // usage, scheduled close and admission audit. A retry never re-reserves.
        let (exposure, active) = self.agent_exposure(owner, now);
        if q.maximum > limits.budget_nano_usd.saturating_sub(exposure) {
            return Err(OneError::conflict("simulated agent budget exhausted"));
        }
        if active >= limits.max_concurrent {
            return Err(OneError::conflict(
                "simulated agent concurrency limit reached",
            ));
        }
        Ok(())
    }

    fn agent_exposure(&self, owner: &str, now: i64) -> (u64, u32) {
        let mut exposure = 0;
        let mut active = 0;
        for lease in self
            .leases
            .iter()
            .filter(|l| key_owner(&l.quote.caller) == Some(owner))
        {
            exposure += lease.exposure(now);
            if lease.active(now) {
                active += 1;
            }
        }
        (exposure, active)
    }

    fn usage_for(&self, caller: &str, now: i64) -> Result<Value, OneError> {
        let mut report = self.usage(now)?;
        // Never expose a credential identifier or another member's attribution.
        if let Some(limits) = self.agent_limits
            && let Some(owner) = key_owner(caller).or_else(|| caller.strip_prefix("user:"))
        {
            let (exposure, active) = self.agent_exposure(owner, now);
            report["agentBudget"] = json!({
                "limits":limits.view(),
                "committedNanoUsd":exposure.to_string(),
                "availableNanoUsd":limits.budget_nano_usd.saturating_sub(exposure).to_string(),
                "active":active,
            });
        }
        Ok(report)
    }

    fn usage(&self, now: i64) -> Result<Value, OneError> {
        let exposure = self.exposure(now);
        let accrued: u64 = self.leases.iter().map(|lease| lease.accrued(now)).sum();
        // Preserve previous generations. A restart is a new metered interval, even
        // though the Machines tab should still show just one VM.
        let items = self
            .leases
            .iter()
            .rev()
            .map(|lease| lease.view(now))
            .collect::<Result<Vec<_>, _>>()?;
        Ok(json!({
            "mode":"simulation","currency":"USD","asOf":timestamp(now)?,
            "limitNanoUsd":LIMIT.to_string(),
            "accruedNanoUsd":accrued.to_string(),
            "heldNanoUsd":(exposure - accrued).to_string(),
            "availableNanoUsd":LIMIT.saturating_sub(exposure).to_string(),
            "wholeCents":(accrued / CENT).to_string(),
            "remainderNanoUsd":(accrued % CENT).to_string(),
            "periods":periods(&self.leases, now)?,
            "items":items
        }))
    }

    fn find(&self, id: &str, kind: Kind) -> Result<&Lease, OneError> {
        self.leases
            .iter()
            .rev()
            .find(|r| r.id == id && r.quote.kind == kind && r.visible_resource())
            .ok_or_else(|| OneError::not_found("simulated resource"))
    }

    fn resolve(&self, input: &Value, now: i64) -> Result<(Order, Size, Option<String>), OneError> {
        match field(input, "kind")? {
            "runner" => Ok((Order::Runner, runner(input)?, None)),
            "snapshot" => {
                only(input, &["sourceId", "gib"])?;
                let source = self.find(field(input, "sourceId")?, Kind::Vm)?;
                let disk = source.quote.size;
                if !matches!(source.state(now), "ready" | "stopped")
                    || positive(input, "gib", 4096)? < source.quote.disk()
                {
                    return Err(OneError::invalid(
                        "snapshot needs a retained VM and space for its disk",
                    ));
                }
                Ok((Order::Snapshot, disk, Some(source.generation.clone())))
            }
            "vm" if input.get("operation").is_none() => {
                only(input, &["size", "imageId"])?;
                if field(input, "imageId")? != "linux-test" {
                    return Err(OneError::invalid("unknown simulation image"));
                }
                Ok((Order::Create, size(input)?, None))
            }
            "vm" => {
                only(input, &["size", "sourceId", "operation"])?;
                let selected = size(input)?;
                let id = field(input, "sourceId")?;
                let (order, source) = match field(input, "operation")? {
                    "start" => {
                        let source = self.find(id, Kind::Vm)?;
                        if source.state(now) != "stopped" || selected != source.quote.size {
                            return Err(OneError::conflict(
                                "start requires a stopped VM of the same size",
                            ));
                        }
                        (Order::Start, source)
                    }
                    "restore" => {
                        let source = self.find(id, Kind::Snapshot)?;
                        if source.state(now) != "ready" || selected.disk() < source.quote.disk() {
                            return Err(OneError::conflict(
                                "restore needs a ready snapshot and a compatible disk",
                            ));
                        }
                        (Order::Restore, source)
                    }
                    _ => return Err(OneError::invalid("unknown operation")),
                };
                Ok((order, selected, Some(source.generation.clone())))
            }
            _ => Err(OneError::invalid("unknown resource kind")),
        }
    }

    fn issue(&mut self, caller: &str, intent: Value, now: i64) -> Result<Value, OneError> {
        if field(&intent, "region")? != "test-1" {
            return Err(OneError::invalid("unknown simulation region"));
        }
        let (order, size, source_generation) = self.resolve(&intent, now)?;
        let (kind, rate, limit) = match order {
            Order::Runner => (Kind::Runner, size.rate(), 21600),
            Order::Snapshot => (
                Kind::Snapshot,
                SNAP_RATE * u64::from(positive(&intent, "gib", 4096)?),
                MAX_SECONDS,
            ),
            _ => (Kind::Vm, size.rate(), MAX_SECONDS),
        };
        let seconds = positive(&intent, "seconds", limit)?;
        self.quotes.retain(|_, q| q.expires > now);
        if self.quotes.len() >= 256
            || self.quotes.values().filter(|q| q.caller == caller).count() >= 32
        {
            return Err(OneError::conflict(
                "too many unused quotes, retry after expiry",
            ));
        }
        let id = new_id("quote");
        let disk = match order {
            Order::Start | Order::Snapshot => self
                .find(field(&intent, "sourceId")?, Kind::Vm)?
                .quote
                .disk(),
            _ => size.disk(),
        };
        let q = Quote {
            caller: caller.to_owned(),
            queued_delivery: self.queued_delivery,
            approval: ((self.agent_approval || self.agent_limits.is_some())
                && !caller.starts_with("user:"))
            .then_some(Approval::Required),
            agent_limits: self.agent_limits.filter(|_| !caller.starts_with("user:")),
            expires: now + 300 * SECOND,
            order,
            size,
            source_generation,
            intent,
            kind,
            seconds,
            rate,
            disk_gib: Some(disk),
            storage_unit_rate: (kind == Kind::Snapshot).then_some(SNAP_RATE),
            maximum: rate * u64::from(seconds),
            version: VERSION.to_owned(),
        };
        let result = q.response(&id)?;
        self.quotes.insert(id, q);
        Ok(result)
    }

    fn commit(
        &mut self,
        caller: &str,
        order: Order,
        input: &Value,
        now: i64,
    ) -> Result<Value, OneError> {
        let qid = field(input, "quoteId")?;
        let q = self
            .quotes
            .get(qid)
            .filter(|q| q.caller == caller)
            .ok_or_else(|| OneError::not_found("unknown or consumed quote"))?;
        if q.expires <= now || q.version != VERSION {
            return Err(OneError::conflict("quote expired, request a new quote"));
        }
        if q.queued_delivery != self.queued_delivery {
            return Err(OneError::conflict(
                "delivery mode changed, request a new quote",
            ));
        }
        // Reject unreviewed automation quotes issued before the policy changed.
        // Turning the setting off also cannot bypass a prior rejection.
        if q.approval != Some(Approval::Approved) {
            if q.approval.is_some() {
                return Err(OneError::forbidden(
                    "simulated order requires a manager's approval",
                ));
            }
            if self.agent_approval && !caller.starts_with("user:") {
                return Err(OneError::conflict(
                    "approval policy changed, request a new quote",
                ));
            }
        }
        if q.order != order
            || input
                .get("id")
                .is_some_and(|id| id != &q.intent["sourceId"])
        {
            return Err(OneError::conflict(
                "quote does not match this action or source",
            ));
        }
        let max = field(input, "maxNanoUsd")?;
        if !max.bytes().all(|b| b.is_ascii_digit())
            || max.parse::<u64>().map_or(true, |n| n < q.maximum)
        {
            return Err(OneError::invalid(
                "maxNanoUsd must cover this simulated quote",
            ));
        }
        self.check_limits(q, caller, max, now)?;
        let (_, _, generation) = self.resolve(&q.intent, now)?;
        if generation != q.source_generation {
            return Err(OneError::conflict("source changed, request a new quote"));
        }
        if order == Order::Runner
            && self.leases.iter().any(|r| {
                r.quote.kind == Kind::Runner
                    && r.quote.intent["jobRef"] == q.intent["jobRef"]
                    && r.quote.intent["repository"] == q.intent["repository"]
            })
        {
            return Err(OneError::conflict("job attempt already recorded"));
        }
        let exposure = self.exposure(now);
        if exposure.saturating_add(q.maximum) > LIMIT || self.leases.len() >= 256 {
            return Err(OneError::conflict("workspace simulation limit reached"));
        }
        let id = match order {
            Order::Start => field(&q.intent, "sourceId")?.to_owned(),
            Order::Create | Order::Restore => new_id("vm"),
            Order::Snapshot => new_id("snapshot"),
            Order::Runner => new_id("runner"),
        };
        let lease = Lease {
            id,
            generation: new_id("op"),
            quote_id: Some(qid.to_owned()),
            quote: q.clone(),
            start: now,
            stop: None,
            placement: self.queued_delivery.then(|| Placement::new(now)),
        };
        let result = lease.view(now)?;
        self.leases.push(lease);
        self.quotes.remove(qid);
        Ok(result)
    }

    fn stop(&mut self, kind: Kind, input: &Value, now: i64) -> Result<Value, OneError> {
        let id = field(input, "id")?;
        let lease = self
            .leases
            .iter_mut()
            .rev()
            .find(|r| r.id == id && r.quote.kind == kind && r.visible_resource())
            .ok_or_else(|| OneError::not_found("simulated resource"))?;
        if !lease.active(now) {
            return Err(OneError::conflict("this interval has already ended"));
        }
        if lease.waiting() {
            lease.release(now, true);
            return lease.view(now);
        }
        lease.stop = Some(now.max(lease.start));
        lease.view(now)
    }

    pub(super) fn execute(
        &mut self,
        caller: &str,
        op: Op,
        input: Value,
        now: i64,
    ) -> Result<Outcome, OneError> {
        let now = now.max(self.last_change);
        let outcome = self.apply(caller, op, input, now)?;
        if outcome.changed {
            self.last_change = now;
        }
        Ok(outcome)
    }

    fn apply(&mut self, caller: &str, op: Op, input: Value, now: i64) -> Result<Outcome, OneError> {
        match op {
            Op::Catalog => return Ok(Outcome::read(catalog(true))),
            Op::Usage => return Ok(Outcome::read(self.usage_for(caller, now)?)),
            Op::Approvals => return Ok(Outcome::read(self.approvals(caller, now)?)),
            Op::RequestApproval | Op::DecideApproval | Op::QuoteStatus => {
                return self.review(caller, op, &input, now);
            }
            Op::Quote => {
                return Ok(Outcome {
                    response: self.issue(caller, input, now)?,
                    changed: true,
                });
            }
            Op::List(kind) => {
                let mut seen = std::collections::BTreeSet::new();
                let items = self
                    .leases
                    .iter()
                    .rev()
                    .filter(|r| r.quote.kind == kind && r.visible_resource() && seen.insert(&r.id))
                    .map(|r| r.view(now))
                    .collect::<Result<Vec<_>, _>>()?;
                return Ok(Outcome::read(json!({"mode":"simulation","items":items})));
            }
            Op::Get(kind) => {
                return Ok(Outcome::read(
                    self.find(field(&input, "id")?, kind)?.view(now)?,
                ));
            }
            _ => {}
        }
        let key = field(&input, "requestKey")?;
        if !(8..=80).contains(&key.len()) || !identifier(key, b"_-") {
            return Err(OneError::invalid("invalid request key"));
        }
        let scoped = format!("{caller}:{key}");
        // The resource path names the source on REST. Action clients rely on the
        // quote binding alone. Match their replay fingerprints, but still reject
        // a different path after the original quote has already been consumed.
        let fingerprint = if matches!(op, Op::Commit(_)) {
            json!([op, input["quoteId"], input["maxNanoUsd"]])
        } else {
            json!([op, input])
        };
        if let Some(receipt) = self.receipts.get(&scoped) {
            if receipt.fingerprint != fingerprint
                || (matches!(op, Op::Commit(_))
                    && input
                        .get("id")
                        .is_some_and(|id| id != &receipt.response["sourceId"]))
            {
                return Err(OneError::conflict("request key has a different intent"));
            }
            return Ok(Outcome::read(receipt.response.clone()));
        }
        let response = match op {
            Op::Commit(order) => self.commit(caller, order, &input, now)?,
            Op::Stop(kind) => self.stop(kind, &input, now)?,
            _ => return Err(OneError::internal("unexpected simulated action")),
        };
        self.receipts.insert(
            scoped,
            Receipt {
                fingerprint,
                response: response.clone(),
            },
        );
        Ok(Outcome {
            response,
            changed: true,
        })
    }
}

impl Lease {
    fn event(&self, at: i64) -> Result<Value, OneError> {
        let accrued = self.accrued(at);
        let exposure = self.exposure(at);
        Ok(json!({
            "mode":"simulation","id":self.id,"operationId":self.generation,"kind":self.quote.kind,
            "at":timestamp(at)?,"billedSeconds":self.billed(at),"rateVersion":self.quote.version,
            "currency":"USD","accruedNanoUsd":accrued.to_string(),
            "heldNanoUsd":(exposure-accrued).to_string(),
            "releasedNanoUsd":(self.quote.maximum-exposure).to_string()
        }))
    }
}
