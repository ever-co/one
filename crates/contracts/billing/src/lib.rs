//! `ever-one-billing-api` — metering and the billing gate (spec 004, spec 001 D18; rules R32–R35,
//! R68, R127).
//!
//! Producers of metered work (`tasks`, `console`, `hosting`, the `assistant`) record usage through
//! the [`Metering`] slot and ask the [`BillingGates`] slot before starting metered work; the
//! `billing` plugin fills both. Without a `billing` plugin, nothing is metered and every gate is
//! open — self-hosting stays free (R5).
//!
//! Usage is recorded **once, at the source's end** (a finished task, an ended console session,
//! an hour of serving), with an id unique per source, so a replay never double-counts (R33).

use std::sync::{Arc, PoisonError};

use async_trait::async_trait;
use ever_one_core::{OneError, WorkspaceId};
use serde::{Deserialize, Serialize};
use time::OffsetDateTime;

/// What is metered (spec 001 D18 as spec 013 refines it: time only: machines, active builders and
/// infrastructure under management; AI at cost).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Meter {
    /// Runner time: consoles, builds, tasks (seconds).
    RunnerSeconds,
    /// A served environment (minutes).
    HostingMinutes,
    /// An Ever-hosted node (minutes, priced by size from the catalogue).
    NodeMinutes,
    /// A BYO server under management (minutes).
    ByoServerMinutes,
    /// Model cost passed through at cost (micro-USD; zero under BYOK).
    AiCostMicroUsd,
    /// Active builder time in seconds, recorded by billing from the app heartbeat (R30).
    BuilderSeconds,
    /// The BYO cloud/Kubernetes control-plane charge in cents, derived by billing from node time
    /// under management (R123).
    ControlPlaneCents,
}

impl Meter {
    /// The wire name.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::RunnerSeconds => "runner_seconds",
            Self::HostingMinutes => "hosting_minutes",
            Self::NodeMinutes => "node_minutes",
            Self::ByoServerMinutes => "byo_server_minutes",
            Self::AiCostMicroUsd => "ai_cost_micro_usd",
            Self::BuilderSeconds => "builder_seconds",
            Self::ControlPlaneCents => "control_plane_cents",
        }
    }

    /// Parses a wire name.
    #[must_use]
    pub fn parse(s: &str) -> Option<Self> {
        Some(match s {
            "runner_seconds" => Self::RunnerSeconds,
            "hosting_minutes" => Self::HostingMinutes,
            "node_minutes" => Self::NodeMinutes,
            "byo_server_minutes" => Self::ByoServerMinutes,
            "ai_cost_micro_usd" => Self::AiCostMicroUsd,
            "builder_seconds" => Self::BuilderSeconds,
            "control_plane_cents" => Self::ControlPlaneCents,
            _ => return None,
        })
    }

    /// Every meter.
    pub const ALL: [Self; 7] = [
        Self::RunnerSeconds,
        Self::HostingMinutes,
        Self::NodeMinutes,
        Self::ByoServerMinutes,
        Self::AiCostMicroUsd,
        Self::BuilderSeconds,
        Self::ControlPlaneCents,
    ];
}

/// One measured piece of usage.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UsageEvent {
    /// Unique per source (`task:<id>`, `console:<id>`, `hosting:<site>:<hour>`; billing's own
    /// `builder:<ws>:<window>` and `control-plane:<ws>:<cluster>:<period_end>:<fee>`): the dedupe
    /// key.
    pub id: String,
    /// The workspace that pays (R37: a removed member's in-flight work stays the team's).
    pub workspace: WorkspaceId,
    /// What.
    pub meter: Meter,
    /// How much, in the meter's unit.
    pub quantity: i64,
    /// When it was measured (decides the period).
    #[serde(with = "time::serde::rfc3339")]
    pub at: OffsetDateTime,
    /// What produced it (`tasks`, `console`, `hosting`, `assistant`).
    pub source: String,
    /// A finer attribution (a project id, a size key, a cluster key such as `cloud:<provider>`).
    pub detail: Option<String>,
}

impl UsageEvent {
    /// Usage measured now, with the id convention `<source>:<id>` (one event per finished piece
    /// of work, so a replay dedupes).
    #[must_use]
    pub fn now(
        workspace: WorkspaceId,
        meter: Meter,
        quantity: i64,
        source: &str,
        id: &str,
    ) -> Self {
        Self {
            id: format!("{source}:{id}"),
            workspace,
            meter,
            quantity,
            at: OffsetDateTime::now_utc(),
            source: source.to_owned(),
            detail: None,
        }
    }

    /// With a finer attribution (a project id, a size key).
    #[must_use]
    pub fn detail(mut self, detail: impl Into<String>) -> Self {
        self.detail = Some(detail.into());
        self
    }
}

/// Records usage.
#[async_trait]
pub trait UsageRecorder: Send + Sync {
    /// Records `event` once (a repeated id is a no-op).
    ///
    /// # Errors
    /// Storage failures.
    async fn record(&self, event: UsageEvent) -> Result<(), OneError>;
}

/// The slot `billing` fills.
#[derive(Clone, Default)]
pub struct Metering {
    inner: ever_one_core::BoundSlot<dyn UsageRecorder>,
}

ever_one_core::single_provider_slot!(Metering, inner, dyn UsageRecorder);

impl std::fmt::Debug for Metering {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Metering").finish_non_exhaustive()
    }
}

impl Metering {
    /// An empty slot.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Installs the recorder.
    ///
    /// # Errors
    /// `not-the-provider` (forbidden) through a copy the server bound to a plugin that does not
    /// provide the slot; the provider is unchanged.
    pub fn install(&self, recorder: Arc<dyn UsageRecorder>) -> Result<(), ever_one_core::OneError> {
        self.inner.install(recorder)
    }

    /// Records usage (nothing is metered without a `billing` plugin).
    ///
    /// # Errors
    /// The recorder's.
    pub async fn record(&self, event: UsageEvent) -> Result<(), OneError> {
        let recorder = self
            .inner
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .clone();
        match recorder {
            Some(r) => r.record(event).await,
            None => Ok(()),
        }
    }
}

/// Metered work a gate is asked about.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GatedWork {
    /// Opening or attaching to a console (R68, R127).
    ConsoleStart,
    /// Starting a build or task on a runner.
    TaskStart,
    /// A model call (the assistant).
    AiCall,
    /// Metering a BYO server: needs a plan with BYO servers (R120).
    ByoMeter,
    /// Connecting a cloud, creating a server in it, or metering its nodes: the plan's `byo_clouds`
    /// feature, then standing (R120, R123).
    ByoCloud,
    /// Whether a team may have managed servers (in the installation's cloud account): its plan
    /// only — callers ask `TaskStart` for standing before creating one.
    ManagedServer,
    /// Requiring single sign-on for a team: the plan's `sso` feature (Enterprise, R24, R120).
    /// Asked only when it is turned on; turning it off is always allowed.
    Sso,
    /// Bringing the team's own Kubernetes cluster: the plan's `byo_kubernetes` feature
    /// (Enterprise, R120).
    ByoKubernetes,
}

/// A workspace's standing, as billing decides it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Standing {
    /// All good.
    Active,
    /// A payment failed; full access continues (R35).
    PastDue,
    /// The subscription ended; Hobby limits (R126).
    Canceled,
    /// The spend cap was reached: new metered work waits until the cap is raised (R34).
    PausedByCap,
    /// An Enterprise trial ended without a card: paused, nothing deleted (R121).
    TrialPaused,
}

/// The billing check.
#[async_trait]
pub trait BillingGate: Send + Sync {
    /// `Ok` to proceed; [`OneError::Forbidden`] with the reason (and how to resolve it) otherwise.
    ///
    /// # Errors
    /// The refusal.
    async fn check(&self, workspace: WorkspaceId, work: GatedWork) -> Result<(), OneError>;

    /// The team's plan limit called `name` (`servers`, `sessions`; R32), or `None` when the plan
    /// sets none. Callers apply the lower of it and their own operator cap.
    ///
    /// # Errors
    /// Storage failures.
    async fn limit(&self, _workspace: WorkspaceId, _name: &str) -> Result<Option<i64>, OneError> {
        Ok(None)
    }

    /// The key of the plan the workspace is on (`hobby`, `pro`, …); `None` when the installation
    /// has no plans. Capacity offered by plan (spec 024 decision 6) is matched against it.
    ///
    /// # Errors
    /// Storage failures.
    async fn plan(&self, _workspace: WorkspaceId) -> Result<Option<String>, OneError> {
        Ok(None)
    }
}

/// The slot `billing` fills.
#[derive(Clone, Default)]
pub struct BillingGates {
    inner: ever_one_core::BoundSlot<dyn BillingGate>,
}

ever_one_core::single_provider_slot!(BillingGates, inner, dyn BillingGate);

impl std::fmt::Debug for BillingGates {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("BillingGates").finish_non_exhaustive()
    }
}

impl BillingGates {
    /// An empty slot.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Installs the gate.
    ///
    /// # Errors
    /// `not-the-provider` (forbidden) through a copy the server bound to a plugin that does not
    /// provide the slot; the provider is unchanged.
    pub fn install(&self, gate: Arc<dyn BillingGate>) -> Result<(), ever_one_core::OneError> {
        self.inner.install(gate)
    }

    /// Checks the gate (open without a `billing` plugin).
    ///
    /// # Errors
    /// The gate's refusal.
    pub async fn check(&self, workspace: WorkspaceId, work: GatedWork) -> Result<(), OneError> {
        let gate = self
            .inner
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .clone();
        match gate {
            Some(g) => g.check(workspace, work).await,
            None => Ok(()),
        }
    }

    /// The key of the plan the workspace is on; `None` without a billing plugin or without plans.
    ///
    /// # Errors
    /// The gate's.
    pub async fn plan(&self, workspace: WorkspaceId) -> Result<Option<String>, OneError> {
        let gate = self
            .inner
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .clone();
        match gate {
            Some(g) => g.plan(workspace).await,
            None => Ok(None),
        }
    }

    /// The team's plan limit `name` (`None` without a `billing` plugin, or when the plan sets
    /// none).
    ///
    /// # Errors
    /// Storage failures.
    pub async fn limit(&self, workspace: WorkspaceId, name: &str) -> Result<Option<i64>, OneError> {
        let gate = self
            .inner
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .clone();
        match gate {
            Some(g) => g.limit(workspace, name).await,
            None => Ok(None),
        }
    }

    /// The lower of the team's plan limit `name` and the operator's `cap`.
    ///
    /// # Errors
    /// Storage failures.
    pub async fn capped(
        &self,
        workspace: WorkspaceId,
        name: &str,
        cap: i64,
    ) -> Result<i64, OneError> {
        Ok(self
            .limit(workspace, name)
            .await?
            .map_or(cap, |limit| limit.min(cap)))
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, reason = "a failed unwrap IS the test failing")]
mod tests {
    use super::Meter;

    #[test]
    fn meters_round_trip() {
        for m in Meter::ALL {
            assert_eq!(Meter::parse(m.as_str()), Some(m));
        }
        assert_eq!(Meter::ALL.len(), 7);
        assert_eq!(Meter::parse("builder_seconds"), Some(Meter::BuilderSeconds));
        assert_eq!(
            Meter::parse("control_plane_cents"),
            Some(Meter::ControlPlaneCents)
        );
        assert_eq!(
            Meter::parse("seats"),
            None,
            "spec 001 D18: seats are billed only as active builder time, never by a seat meter"
        );
    }

    #[tokio::test]
    async fn the_lower_of_the_plan_limit_and_the_operator_cap_applies() {
        use super::{BillingGate, BillingGates, GatedWork};
        use ever_one_core::{OneError, WorkspaceId};

        struct Plan(Option<i64>);
        #[async_trait::async_trait]
        impl BillingGate for Plan {
            async fn check(&self, _: WorkspaceId, _: GatedWork) -> Result<(), OneError> {
                Ok(())
            }
            async fn limit(&self, _: WorkspaceId, _: &str) -> Result<Option<i64>, OneError> {
                Ok(self.0)
            }
        }
        let ws = WorkspaceId::new();
        let gates = BillingGates::new();
        assert_eq!(
            gates.capped(ws, "servers", 10).await.unwrap(),
            10,
            "no billing"
        );
        gates.install(std::sync::Arc::new(Plan(Some(3)))).unwrap();
        assert_eq!(gates.capped(ws, "servers", 10).await.unwrap(), 3);
        assert_eq!(gates.capped(ws, "servers", 2).await.unwrap(), 2);
        gates.install(std::sync::Arc::new(Plan(None))).unwrap();
        assert_eq!(gates.capped(ws, "servers", 10).await.unwrap(), 10);
    }
}
