//! The export gate (the agent-machine rule: **destroy only after a verified workspace export**;
//! provisioning spec A12, §3.2, §7.4 H0, §7.8 D6; spec 015 decision 22).
//!
//! The provisioner asks the gate registered in [`ExportGates`] whether an export is a verified export of
//! the instance, opened in the machine's last running period, before it hibernates or archive-destroys
//! a machine. The provisioner registers the real gate (spec 019: Ever One's own full verification of
//! the export in its archive bucket) when an archive store is configured; without one the slot keeps
//! [`RefuseUnverified`], which refuses every export: no machine that could hold a client workspace
//! is hibernated or archive-destroyed by anyone.

use std::sync::Arc;

use async_trait::async_trait;
use time::OffsetDateTime;

/// What the provisioner asks.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExportQuery {
    /// The caller.
    pub caller: String,
    /// The tenant.
    pub tenant_id: String,
    /// The caller's instance.
    pub instance_id: String,
    /// The machine about to be destroyed or hibernated.
    pub machine_id: String,
    /// The export the caller named, if any.
    pub export_id: Option<String>,
    /// When the machine's last running period began: the export must have been opened at or after
    /// it (spec 019 decision 9). `None`: the machine never ran.
    pub running_since: Option<OffsetDateTime>,
}

/// A verified export the destroy audit row names (PS §7.8 D6).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VerifiedExport {
    /// The export.
    pub export_id: String,
    /// When Ever One's own verification passed.
    pub verified_at: OffsetDateTime,
    /// Kept until.
    pub retention_until: OffsetDateTime,
    /// Ever One's own SHA-256 of the ciphertext.
    pub verified_sha256_ciphertext: String,
}

/// The gate's answer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ExportVerdict {
    /// The export is verified and recent enough.
    Verified(VerifiedExport),
    /// No such verified export: `423 protected {reason: export_not_verified}`.
    Refused(String),
}

/// Answers whether an export is a verified export of an instance.
#[async_trait]
pub trait ExportGate: Send + Sync + 'static {
    /// The verdict for one query.
    async fn verified_export(&self, query: &ExportQuery) -> ExportVerdict;
}

/// The default gate: refuses every export (no archive store configured, so nothing can be verified).
#[derive(Debug, Default, Clone, Copy)]
pub struct RefuseUnverified;

#[async_trait]
impl ExportGate for RefuseUnverified {
    async fn verified_export(&self, query: &ExportQuery) -> ExportVerdict {
        ExportVerdict::Refused(match &query.export_id {
            None => "no export named: a verified workspace export must exist first (export before destroy)".to_owned(),
            Some(id) => format!(
                "export `{id}` is not verified: this installation has no export verifier, so no workspace machine is destroyed before one verifies it"
            ),
        })
    }
}

/// The slot the provisioner reads; the provisioner sets its archive gate when a store is configured.
/// Empty, it refuses every export.
#[derive(Clone, Default)]
pub struct ExportGates {
    inner: ever_one_core::BoundSlot<dyn ExportGate>,
}

ever_one_core::single_provider_slot!(ExportGates, inner, dyn ExportGate);

impl std::fmt::Debug for ExportGates {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ExportGates").finish_non_exhaustive()
    }
}

impl ExportGates {
    /// A slot holding the refusing default.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Replaces the gate (spec 019).
    ///
    /// # Errors
    /// `not-the-provider` (forbidden) through a copy the server bound to a plugin that does not
    /// provide the slot; the gate is unchanged.
    pub fn set(&self, gate: Arc<dyn ExportGate>) -> Result<(), ever_one_core::OneError> {
        self.inner.install(gate)
    }

    /// The current gate: the refusing default until one is set.
    #[must_use]
    pub fn get(&self) -> Arc<dyn ExportGate> {
        self.inner
            .get()
            .unwrap_or_else(|| Arc::new(RefuseUnverified))
    }
}

#[cfg(test)]
mod tests {
    use super::{ExportGates, ExportQuery, ExportVerdict};

    #[tokio::test]
    async fn the_default_gate_refuses_every_export() {
        let gates = ExportGates::new();
        for export_id in [None, Some("exp_1".to_owned())] {
            let q = ExportQuery {
                caller: "ever-ops".into(),
                tenant_id: "t".into(),
                instance_id: "i".into(),
                machine_id: "mch_1".into(),
                export_id,
                running_since: None,
            };
            assert!(matches!(
                gates.get().verified_export(&q).await,
                ExportVerdict::Refused(_)
            ));
        }
    }
}
