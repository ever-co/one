//! The inference cost the provisioner's cost report and `CostStatement` carry as `inference_usd`
//! (PS §9.3; spec 018 decision 17). The inference gateway registers a reader of its hourly rows in
//! the [`InferenceCostSources`] slot; the provisioner never reads the gateway's tables (spec 010:
//! each plugin owns its schema). Without a registered source, `inference_usd` is zero.

use std::sync::Arc;

use async_trait::async_trait;
use rust_decimal::Decimal;
use time::OffsetDateTime;

/// One hour of one instance's at-cost inference spend.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InferenceHour {
    /// The hour (UTC, on the hour).
    pub hour_utc: OffsetDateTime,
    /// The tenant.
    pub tenant_id: String,
    /// The instance.
    pub instance_id: String,
    /// USD, at cost.
    pub usd: Decimal,
}

/// Reads the at-cost inference spend of a caller.
#[async_trait]
pub trait InferenceCosts: Send + Sync + 'static {
    /// The inference cost of `caller`'s instances (of `tenant`, or of every tenant) per hour in
    /// `[from, to)`, USD.
    ///
    /// # Errors
    /// The source could not be read (the caller answers `503`).
    async fn usd_by_hour(
        &self,
        caller: &str,
        tenant: Option<&str>,
        from: OffsetDateTime,
        to: OffsetDateTime,
    ) -> Result<Vec<InferenceHour>, String>;
}

/// The slot the inference gateway fills (the composition root provides one, shared).
#[derive(Clone, Default)]
pub struct InferenceCostSources {
    inner: ever_one_core::BoundSlot<dyn InferenceCosts>,
}

ever_one_core::single_provider_slot!(InferenceCostSources, inner, dyn InferenceCosts);

impl std::fmt::Debug for InferenceCostSources {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("InferenceCostSources")
            .field("registered", &self.get().is_some())
            .finish()
    }
}

impl InferenceCostSources {
    /// An empty slot.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Registers the source (the inference gateway, at `init`).
    ///
    /// # Errors
    /// `not-the-provider` (forbidden) through a copy the server bound to a plugin that does not
    /// provide the slot; the provider is unchanged.
    pub fn set(&self, source: Arc<dyn InferenceCosts>) -> Result<(), ever_one_core::OneError> {
        self.inner.install(source)
    }

    /// The registered source, if any.
    #[must_use]
    pub fn get(&self) -> Option<Arc<dyn InferenceCosts>> {
        self.inner.get()
    }
}
