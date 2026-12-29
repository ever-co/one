//! Durable credit facts for post-migration simulator orders. This projection
//! contains no principal, request key, job, session or payment information.
use super::{LIMIT, Lease, Simulation};
use ever_one_core::OneError;
use serde::Serialize;
use std::collections::BTreeMap;

#[derive(Serialize)]
pub(in crate::rentals) struct Reservation<'a> {
    pub quote_id: &'a str,
    pub resource_id: &'a str,
    pub rate_version: &'a str,
    pub maximum_nano_usd: u64,
    pub rate_nano_usd: u64,
    pub duration_seconds: u32,
    pub phase: &'static str,
    pub billed_seconds: Option<u64>,
    pub committed_nano_usd: u64,
}

impl Lease {
    fn funds(&self, open: bool) -> Option<Reservation<'_>> {
        let quote_id = self.quote_id.as_deref()?;
        let (phase, billed_seconds, committed_nano_usd) = match self.undelivered() {
            Some("queued") => ("reserved", None, self.quote.maximum),
            Some(reason) => (reason, Some(0), 0),
            None if open => (
                "delivered",
                None,
                self.rate() * u64::from(self.quote.seconds),
            ),
            None => (
                "settled",
                Some(self.billed(self.end())),
                self.accrued(self.end()),
            ),
        };
        Some(Reservation {
            quote_id,
            resource_id: &self.id,
            rate_version: &self.quote.version,
            maximum_nano_usd: self.quote.maximum,
            rate_nano_usd: self.rate(),
            duration_seconds: self.quote.seconds,
            phase,
            billed_seconds,
            committed_nano_usd,
        })
    }
}

impl Simulation {
    pub(in crate::rentals) fn funds(
        &self,
        operation: &str,
    ) -> Result<Option<Reservation<'_>>, OneError> {
        self.leases
            .iter()
            .find(|l| l.generation == operation)
            .map(|l| l.funds(self.pending_closes.contains(operation)))
            .ok_or_else(|| OneError::internal("unknown simulation reservation"))
    }

    /// The caller holds the workspace lock. At admission the new operation
    /// already exists in memory but has no SQL row yet. At dispatch all rows
    /// must match, even across a restart or an unacknowledged deadline.
    pub(in crate::rentals) fn funding_book(
        &self,
        admitting: Option<&str>,
    ) -> (BTreeMap<&str, Reservation<'_>>, u64) {
        let mut book = BTreeMap::new();
        let mut budget = LIMIT;
        for lease in &self.leases {
            let id = lease.generation.as_str();
            if Some(id) == admitting {
                continue;
            }
            if let Some(row) = lease.funds(self.pending_closes.contains(id)) {
                book.insert(id, row);
            } else {
                // Older journals used only the workspace lock. Their active
                // exposure plus completed usage still reduces available credit.
                budget = budget.saturating_sub(lease.exposure(self.last_change));
            }
        }
        (book, budget)
    }
}
