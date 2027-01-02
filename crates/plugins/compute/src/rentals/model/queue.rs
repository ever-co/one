//! Queue time is never an interval. A reservation, a driver receipt and
//! a reported interval are distinct facts, linked by the original operation.
use ever_one_core::{OneError, Principal};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use super::{Approval, Kind, Lease, Order, Outcome, SECOND, Simulation, VERSION, field, timestamp};

const WINDOW: i64 = 120;

pub(in crate::rentals) fn describe(value: &mut Value) {
    value["queuedDelivery"] = json!(true);
    value["placementWindowSeconds"] = json!(WINDOW);
}

#[derive(Serialize, Deserialize)]
enum Phase {
    Queued,
    Delivered,
    Cancelled,
    Failed,
}

#[derive(Serialize, Deserialize)]
pub(super) struct Placement {
    admitted: i64,
    phase: Phase,
    // Principal IDs, never a bearer token. Only while awaiting dispatch.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    actor: Option<Principal>,
}

impl Placement {
    pub(super) fn new(admitted: i64) -> Self {
        Self {
            admitted,
            phase: Phase::Queued,
            actor: None,
        }
    }

    fn cutoff(&self) -> i64 {
        self.admitted + WINDOW * SECOND
    }

    pub(super) fn describe(&self, reply: &mut Value) -> Result<(), OneError> {
        reply["queuedAt"] = json!(timestamp(self.admitted)?);
        reply["placementDeadline"] = json!(timestamp(self.cutoff())?);
        Ok(())
    }
}

impl Lease {
    pub(super) fn undelivered(&self) -> Option<&'static str> {
        match self.placement.as_ref()?.phase {
            Phase::Queued => Some("queued"),
            Phase::Failed => Some("failed"),
            Phase::Cancelled => Some("cancelled"),
            Phase::Delivered => None,
        }
    }

    pub(super) fn waiting(&self) -> bool {
        matches!(
            self.placement.as_ref().map(|p| &p.phase),
            Some(Phase::Queued)
        )
    }

    pub(super) fn active(&self, now: i64) -> bool {
        self.waiting() || (self.undelivered().is_none() && now < self.end())
    }

    // A cancelled restart must not replace the retained, stopped VM. Its own
    // receipt and full release are still visible in usage.
    pub(super) fn visible_resource(&self) -> bool {
        self.quote.order != Order::Start || self.waiting() || self.undelivered().is_none()
    }

    pub(super) fn release(&mut self, now: i64, cancelled: bool) {
        if let Some(p) = &mut self.placement {
            p.actor = None;
            p.phase = if cancelled {
                Phase::Cancelled
            } else {
                Phase::Failed
            };
            self.stop = Some(now.max(p.admitted));
        }
    }
}

impl Simulation {
    pub(super) fn queued_approvals(&self) -> Result<Vec<Value>, OneError> {
        let mut rows = Vec::new();
        for lease in &self.leases {
            if lease.quote.approval != Some(Approval::Approved)
                || !lease.waiting()
                || self.assigned.contains(&lease.generation)
            {
                continue;
            }
            if let (Some(id), Some(placement)) = (&lease.quote_id, &lease.placement) {
                let mut row = lease.quote.response(id)?;
                row["operationId"] = json!(lease.generation);
                row["placementDeadline"] = json!(timestamp(placement.cutoff())?);
                rows.push(row);
            }
        }
        Ok(rows)
    }

    // The caller has already checked the reviewing session. A consumed quote
    // can outlive its expiry in the placement queue. Only a separate, explicit
    // withdrawal bound to the exact operation can release that reservation.
    pub(super) fn withdraw_approval(
        &mut self,
        id: &str,
        input: &Value,
        now: i64,
    ) -> Result<Outcome, OneError> {
        let operation = field(input, "operationId")?;
        let lease = self
            .leases
            .iter_mut()
            .find(|l| {
                l.generation == operation
                    && l.quote_id.as_deref() == Some(id)
                    && matches!(
                        l.quote.approval,
                        Some(Approval::Approved | Approval::Withdrawn)
                    )
            })
            .ok_or_else(|| OneError::not_found("reviewed simulation order"))?;
        if field(input, "maxNanoUsd")? != lease.quote.maximum.to_string() {
            return Err(OneError::conflict(
                "review the exact simulated order amount",
            ));
        }
        let changed = lease.quote.approval != Some(Approval::Withdrawn);
        if changed {
            if !lease.waiting() || self.assigned.contains(operation) {
                return Err(OneError::conflict(
                    "order is no longer waiting for placement",
                ));
            }
            lease.release(now, true);
            lease.quote.approval = Some(Approval::Withdrawn);
        }
        let mut response = lease.quote.response(id)?;
        response["operationId"] = json!(operation);
        response["state"] = json!("cancelled");
        response["releasedNanoUsd"] = json!(lease.quote.maximum.to_string());
        Ok(Outcome { response, changed })
    }

    fn waiting_order(&self, operation: &str) -> Option<&Lease> {
        self.leases
            .iter()
            .find(|l| l.generation == operation && l.waiting())
    }

    pub(in crate::rentals) fn waiting_resource(&self, kind: Kind, id: &str) -> Option<String> {
        let lease = self.find(id, kind).ok()?;
        lease.waiting().then(|| lease.generation.clone())
    }

    pub(in crate::rentals) fn bind_dispatch(
        &mut self,
        operation: &str,
        actor: &Principal,
    ) -> Result<i64, OneError> {
        let lease = self
            .leases
            .last_mut()
            .filter(|l| l.generation == operation && l.waiting())
            .ok_or_else(|| OneError::internal("missing queued simulation"))?;
        if lease.quote.caller != crate::rentals::caller(actor)? {
            return Err(OneError::forbidden("simulation caller changed"));
        }
        let placement = lease
            .placement
            .as_mut()
            .filter(|p| p.actor.is_none())
            .ok_or_else(|| OneError::internal("already assigned simulation actor"))?;
        placement.actor = Some(actor.clone());
        Ok(placement.cutoff())
    }

    pub(in crate::rentals) fn dispatch_actor(&self, operation: &str) -> Option<&Principal> {
        self.waiting_order(operation)?
            .placement
            .as_ref()?
            .actor
            .as_ref()
    }

    pub(in crate::rentals) fn reservation(&self, operation: &str) -> Option<(&str, i64)> {
        let order = self.waiting_order(operation)?;
        Some((&order.id, order.placement.as_ref()?.cutoff()))
    }

    pub(in crate::rentals) fn delivery_allowed(&self, operation: &str, now: i64) -> bool {
        let Some(order) = self.waiting_order(operation) else {
            return false;
        };
        let Some(p) = &order.placement else {
            return false;
        };
        let q = &order.quote;
        if !self.queued_delivery
            || !q.queued_delivery
            || q.version != VERSION
            || now < self.last_change
            || now < p.admitted
            || now >= p.cutoff()
        {
            return false;
        }
        if !q.caller.starts_with("user:")
            && (q.agent_limits != self.agent_limits
                || ((self.agent_approval || self.agent_limits.is_some())
                    && q.approval != Some(Approval::Approved)))
        {
            return false;
        }
        if q.order == Order::Start {
            // The new reservation is now the latest generation. Verify the
            // immediately preceding successful writer, ignoring failed attempts.
            return self
                .leases
                .iter()
                .rev()
                .find(|l| l.id == order.id && l.generation != operation && l.visible_resource())
                .is_some_and(|l| {
                    Some(&l.generation) == q.source_generation.as_ref()
                        && l.state(now) == "stopped"
                        && l.quote.size == q.size
                });
        }
        self.resolve(&q.intent, now)
            .is_ok_and(|(op, size, source)| {
                op == q.order && size == q.size && source == q.source_generation
            })
    }

    pub(in crate::rentals) fn fail_placement(&mut self, operation: &str, now: i64) -> bool {
        let Some(order) = self
            .leases
            .iter_mut()
            .find(|l| l.generation == operation && l.waiting())
        else {
            return false;
        };
        let at = now.max(self.last_change);
        order.release(at, false);
        self.last_change = at;
        true
    }

    // The host committed the time independently. Reconciliation may be late,
    // even later than expiry. It must never choose a fresh starting time.
    pub(in crate::rentals) fn confirm_placement(
        &mut self,
        operation: &str,
        resource: &str,
        started: i64,
        now: i64,
    ) -> Result<bool, OneError> {
        let Some(order) = self
            .leases
            .iter_mut()
            .find(|l| l.generation == operation && l.waiting())
        else {
            return Ok(false);
        };
        let placement = order
            .placement
            .as_mut()
            .ok_or_else(|| OneError::internal("missing simulation reservation"))?;
        if order.id != resource || started < placement.admitted || started >= placement.cutoff() {
            return Err(OneError::internal("inconsistent simulation receipt"));
        }
        if started > now.max(self.last_change) {
            return Err(OneError::conflict("simulation clock precedes delivery"));
        }
        placement.phase = Phase::Delivered;
        placement.actor = None;
        order.start = started;
        self.last_change = self.last_change.max(now);
        Ok(true)
    }
}
