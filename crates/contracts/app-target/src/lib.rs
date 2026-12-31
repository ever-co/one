//! The deploy controller's private App adapters (spec 089).
//! Only the controller may resolve a registered host. An installation is
//! operator configuration matched to the enrolled gateway, outside the App.
use async_trait::async_trait;
use ever_one_app_gateway_api::{
    AppProbes, AppRef, AppRoute, AppUpstream, GatewayApps, GatewayWish, Published,
};
use ever_one_core::{KeyedNames, KeyedSlot, OneError};
use ever_one_deploy_api::{
    workload::{ImageRef, Workload},
    workload_target::{Subject, TargetError, TargetKind, TargetRow},
};
use std::{collections::BTreeMap, sync::Arc};

#[cfg(test)]
mod tests;

/// Settings of an already approved gateway. Never load these from an App.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Installation {
    /// Identity, placement, mode, program and policy key from enrollment.
    pub wish: GatewayWish,
    /// Control plane named by the original pin.
    pub owner: String,
    /// Immutable gateway image. Its digest must match the installed program.
    pub image: ImageRef,
    /// Additional settings owned by this host.
    pub settings: Settings,
}

/// The gateway settings required to reproduce one private rendering.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
#[serde(tag = "kind", rename_all = "lowercase", deny_unknown_fields)]
pub enum Settings {
    /// Dedicated home resource under the same workspace's management.
    Node {
        /// Subject of the gateway home, distinct from the App.
        home: Subject,
    },
    /// Approved gateway and ingress configuration of an attached cluster.
    Kubernetes {
        /// Pinned Caddy image.
        bridge: ImageRef,
        /// HTTPS control link audience.
        control_host: String,
        /// Pre-provisioned Secret name only.
        secret: String,
        /// Namespace of the trusted edge controller.
        controller: String,
        /// Additional controller pod selectors.
        controller_labels: BTreeMap<String, String>,
        /// Trusted proxy networks.
        entry_ranges: Vec<String>,
        /// HTTPS section of the Gateway API listener.
        listener: String,
    },
}

/// A placement joined to a verified package by the deployment controller.
pub struct Request<'a> {
    /// Target directory row in the owning workspace.
    pub target: &'a TargetRow,
    /// Existing, approved installation on that target.
    pub installation: &'a Installation,
    /// Exact resource being installed.
    pub subject: &'a Subject,
    /// Logical application and environment in the policy.
    pub app: &'a AppRef,
    /// The private workload derived from the signed document.
    pub workload: &'a Workload,
    /// Full release attachment digest.
    pub version: &'a str,
}

/// Adapter bound to a single authenticated private candidate.
#[async_trait]
pub trait Target: Send + Sync {
    /// Target-generated private endpoint.
    fn upstream(&self) -> AppUpstream;
    /// Hash the rendered configuration, including isolation and gateway inputs.
    fn fingerprint(&self) -> String;
    /// Stage without publishing.
    ///
    /// # Errors
    /// The target cannot prove admission or apply the private workload.
    async fn stage(&self) -> Result<(), TargetError>;
    /// Check both private probes, revalidate the candidate and call the supplied publisher.
    ///
    /// # Errors
    /// Unsafe reachability, drift, failed probes or failed publication.
    async fn promote(
        &self,
        route: &AppRoute,
        request: Option<&str>,
        probes: &AppProbes,
        publishers: &GatewayApps,
    ) -> Result<Published, TargetError>;
}

/// Readback and pre-publication checks on the already bound adapter.
#[async_trait]
pub trait ObservedTarget: Target {
    /// Check the exact release at its private placement. False means the
    /// target can safely reconcile a partial upload under its own key.
    ///
    /// # Errors
    /// Unavailable observation or conflicting ownership, release or manifest.
    async fn uploaded(&self) -> Result<bool, TargetError>;

    /// Confirm the fresh candidate and both authenticated and anonymous
    /// probes. A check at this step cannot publish a route.
    ///
    /// # Errors
    /// Isolation, readiness or gateway checks failed.
    async fn verify(&self, route: &AppRoute, probes: &AppProbes) -> Result<(), TargetError>;
}

/// The concrete plan stays inside its adapter across review and execution.
pub type Bound = Box<dyn ObservedTarget>;

#[async_trait]
impl Target for Bound {
    fn upstream(&self) -> AppUpstream {
        self.as_ref().upstream()
    }

    fn fingerprint(&self) -> String {
        self.as_ref().fingerprint()
    }

    async fn stage(&self) -> Result<(), TargetError> {
        self.as_ref().stage().await
    }

    async fn promote(
        &self,
        route: &AppRoute,
        request: Option<&str>,
        probes: &AppProbes,
        publishers: &GatewayApps,
    ) -> Result<Published, TargetError> {
        self.as_ref()
            .promote(route, request, probes, publishers)
            .await
    }
}

#[async_trait]
impl ObservedTarget for Bound {
    async fn uploaded(&self) -> Result<bool, TargetError> {
        self.as_ref().uploaded().await
    }

    async fn verify(&self, route: &AppRoute, probes: &AppProbes) -> Result<(), TargetError> {
        self.as_ref().verify(route, probes).await
    }
}

/// A target plugin plans its own kind. No mutation is permitted during planning.
#[async_trait]
pub trait PrivateAppHost: Send + Sync {
    /// The workload target kind implemented by this plugin.
    fn kind(&self) -> TargetKind;
    /// Read the target, check the installed gateway and render the candidate.
    ///
    /// # Errors
    /// An incompatible, unavailable or unsafe target.
    async fn plan(&self, request: Request<'_>) -> Result<Bound, TargetError>;
}

/// Controller-only access to the private target adapters.
#[derive(Clone)]
pub struct PrivateAppHosts {
    inner: KeyedSlot<&'static str, dyn PrivateAppHost>,
}

impl Default for PrivateAppHosts {
    fn default() -> Self {
        Self {
            inner: KeyedSlot::new(KeyedNames {
                slot: "private App hosts",
                what: "private App host",
                key: "target kind",
            }),
        }
    }
}

impl PrivateAppHosts {
    /// Bind a non-provider to its identity.
    ///
    /// # Errors
    /// Only the root may bind a copy.
    pub fn bound_to(&self, plugin: &'static str) -> Result<Self, OneError> {
        Ok(Self {
            inner: self.inner.bound_to(plugin)?,
        })
    }

    /// Bind a provider for its own kinds.
    ///
    /// # Errors
    /// Only the root may bind a copy.
    pub fn bound_as_provider(
        &self,
        plugin: &'static str,
        kinds: &'static [&'static str],
    ) -> Result<Self, OneError> {
        Ok(Self {
            inner: self.inner.bound_as_provider(plugin, kinds)?,
        })
    }

    /// Register the target plugin's private deployment adapter.
    ///
    /// # Errors
    /// Wrong provider or conflicting registration.
    pub fn register(&self, host: Arc<dyn PrivateAppHost>) -> Result<(), OneError> {
        self.inner.register(host, |h| h.kind().as_str())
    }

    fn host(&self, kind: TargetKind) -> Result<Arc<dyn PrivateAppHost>, TargetError> {
        if self.inner.binding().caller() != Some("deployments")
            || !matches!(kind, TargetKind::Node | TargetKind::Kubernetes)
        {
            return Err(TargetError::unsupported("private App host"));
        }
        self.inner
            .get(kind.as_str())
            .ok_or_else(|| TargetError::unsupported("private App host"))
    }

    /// Is this adapter registered for the controller? This says nothing
    /// about enrollment or the placement of any particular App.
    #[must_use]
    pub fn supports(&self, kind: TargetKind) -> bool {
        self.host(kind).is_ok()
    }

    /// Resolve a signed placement through the deployments plugin only.
    ///
    /// # Errors
    /// Missing adapter, wrong caller, wrong installation or incompatible placement.
    pub async fn plan(&self, request: Request<'_>) -> Result<Bound, TargetError> {
        let host = self.host(request.target.kind)?;
        let install = request.installation;
        let wish = &install.wish;
        if request.target.workspace != Some(wish.workspace)
            || request.target.id != wish.target
            || request.subject.workspace != wish.workspace
            || request.app.workspace != wish.workspace
            || install.image.digest != wish.digest
            || install.owner.is_empty()
        {
            return Err(TargetError::Invalid(
                "gateway installation does not match the placement".into(),
            ));
        }
        host.plan(request).await
    }
}
