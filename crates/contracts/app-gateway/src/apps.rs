//! Publishing apps at their gateway: the slot the `app-gateway` plugin fills and `resources` and the
//! app catalog call.

use std::sync::Arc;

use async_trait::async_trait;
use ever_app_spec::{Right, RightChange, compare_rights, hash_rights};
use ever_one_core::{BoundSlot, OneError, WorkspaceId};
use serde::{Deserialize, Serialize};

use crate::policy::{Access, AppSignIn, AppUpstream};

/// One app in one environment of a workspace.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct AppRef {
    /// The workspace.
    pub workspace: WorkspaceId,
    /// The app (`app_…`).
    pub app: String,
    /// The environment; a preview's is `preview:<name>`.
    pub environment: String,
}

/// An app as its gateway should show it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AppRoute {
    /// The app.
    pub app: AppRef,
    /// The target it runs on (`tgt_…`); its gateway is the one there.
    pub target: String,
    /// The resource that serves it (`res_…`), when one does.
    pub resource: Option<String>,
    /// Its exact host.
    pub host: String,
    /// Where the gateway sends what passes.
    pub upstream: AppUpstream,
    /// What its document asks for.
    pub access: Access,
    /// Everything the same document asks for, as [`ever_app_spec::rights_of`] lists it. This is what a
    /// person is shown and says yes to.
    pub rights: Vec<Right>,
    /// How it learns who is there.
    pub sign_in: AppSignIn,
    /// Paths only the gateway calls: events, incoming mail, schedules.
    #[serde(default)]
    pub closed_paths: Vec<String>,
    /// Paths a test call may ask: health, and the check after a release.
    #[serde(default)]
    pub check_paths: Vec<String>,
}

/// What became of an [`AppRoute`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "result", rename_all = "lowercase")]
pub enum Published {
    /// It is in the gateway's document from this version on.
    Accepted {
        /// The version.
        version: u64,
    },
    /// It opens more than a person has agreed to. The old access stays until somebody does; the
    /// rest is in force.
    Proposed {
        /// The hash of the rights that wait, which an approval names ([`hash_rights`]).
        rights: String,
        /// Each of them in an English sentence.
        wider: Vec<String>,
    },
    /// It cannot be published.
    Refused {
        /// Why, for a person.
        reason: String,
    },
}

impl Published {
    /// What waits for a person when an app has the rights `given` and its document asks for `wanted`; `None`
    /// when nothing does. A new app was given nothing yet.
    #[must_use]
    pub fn proposed(given: Option<&[Right]>, wanted: &[Right]) -> Option<Self> {
        let lines = compare_rights(given, wanted).into_iter();
        let (rights, wider): (Vec<Right>, Vec<String>) = lines
            .filter(|line| matches!(line.change, RightChange::Added | RightChange::Wider))
            .map(|line| (line.right, line.sentence))
            .unzip();
        (!rights.is_empty()).then(|| Self::Proposed {
            rights: hash_rights(&rights),
            wider,
        })
    }
}

/// What One knows about an app that its gateway cannot see.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum AppState {
    /// It takes requests.
    Ready,
    /// Its first release, or one after a pause, is on its way.
    Deploying,
    /// A required setting is missing.
    NeedsSetup,
    /// Paused for now.
    Paused,
    /// Switched off.
    Off,
    /// Deleted; its host answers so for 30 days.
    Removed,
}

impl AppState {
    /// The code a gateway answers in this state (S2 section 6); none when requests pass.
    #[must_use]
    pub const fn code(self) -> Option<&'static str> {
        match self {
            Self::Ready => None,
            Self::Deploying => Some("app_starting"),
            Self::NeedsSetup => Some("app_not_ready"),
            Self::Paused | Self::Off => Some("app_closed"),
            Self::Removed => Some("app_gone"),
        }
    }
}

/// Server-resolved identity of the signed release under review. The caller
/// holds the resource and host leases and verifies the document and release.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReleaseReview {
    /// Owning environment's immutable resource model id for scoped authorization.
    pub environment_id: String,
    /// ID of the durable release program to wake when the review ends.
    pub program: String,
    /// Digest of the verified package in the immutable release plan.
    pub package: String,
    /// Digest of the exact signed attachment, also used in private health orders.
    pub envelope: String,
}

/// A publisher restricted to one reviewed route. A pending question may
/// only be answered by a signed-in person. Its ID is safe to show in the CLI.
pub struct ReviewedApp {
    /// Only this publisher can consume the answer for its release.
    pub publishers: GatewayApps,
    /// When present, check this question before requesting wider access.
    pub request: Option<String>,
}

/// What the `app-gateway` plugin provides behind [`GatewayApps`].
#[async_trait]
pub trait AppPublisher: Send + Sync {
    /// Bind publication to the signed release, asking for any new rights.
    ///
    /// # Errors
    /// Review unavailable or release, placement or question invalid.
    async fn review(
        &self,
        _route: &AppRoute,
        _release: ReleaseReview,
    ) -> Result<ReviewedApp, OneError> {
        Err(OneError::NotConfigured(
            "gateway release review unavailable".into(),
        ))
    }

    /// Observe the exact publication of this reviewed release. Only an
    /// absent receipt returns `None`. A signed policy alone does not count
    /// as confirmation by the enrolled gateway.
    ///
    /// # Errors
    /// Unavailable observation, policy still in flight, changed route or stale enrollment.
    async fn private_confirmation(
        &self,
        _wish: &crate::GatewayWish,
    ) -> Result<Option<u64>, OneError> {
        Err(OneError::NotConfigured(
            "private policy confirmation unavailable".into(),
        ))
    }

    /// Create a provider for health checks on one reviewed private release.
    /// The caller holds the deployment lease and supplies the installed gateway.
    ///
    /// # Errors
    /// An unreviewed route, pending permissions, or a stale gateway.
    async fn private_probes(
        &self,
        _wish: &crate::GatewayWish,
    ) -> Result<crate::AppProbes, OneError> {
        Err(OneError::NotConfigured(
            "private release checks unavailable".into(),
        ))
    }

    /// Puts `route` into its gateway's document. `approval` is the id of an approved request for the
    /// rights it asks for; without one, or for other rights, a wider access is only
    /// [`Published::Proposed`].
    ///
    /// # Errors
    /// The store's, or a target without a gateway.
    async fn publish(
        &self,
        route: &AppRoute,
        approval: Option<&str>,
    ) -> Result<Published, OneError>;

    /// Takes `app` out of its gateway's document. Its grants and its host are kept for `keep_days`.
    ///
    /// # Errors
    /// The store's.
    async fn withdraw(&self, app: &AppRef, keep_days: u16) -> Result<(), OneError>;

    /// Tells the gateway what state `app` is in, so it can say so instead of guessing.
    ///
    /// # Errors
    /// The store's.
    async fn told(&self, app: &AppRef, state: AppState) -> Result<(), OneError>;
}

/// The slot where apps are published.
#[derive(Clone, Default)]
pub struct GatewayApps {
    inner: BoundSlot<dyn AppPublisher>,
}

ever_one_core::single_provider_slot!(GatewayApps, inner, dyn AppPublisher);

impl std::fmt::Debug for GatewayApps {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("GatewayApps").finish_non_exhaustive()
    }
}

impl GatewayApps {
    /// An empty slot.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Installs the publisher.
    ///
    /// # Errors
    /// `not-the-provider` (forbidden) through a copy the server bound to a plugin that does not
    /// provide the slot; the provider is unchanged.
    pub fn install(&self, publisher: Arc<dyn AppPublisher>) -> Result<(), OneError> {
        self.inner.install(publisher)
    }

    /// The publisher.
    ///
    /// # Errors
    /// [`OneError::NotConfigured`] without an `app-gateway` plugin.
    pub fn get(&self) -> Result<Arc<dyn AppPublisher>, OneError> {
        self.inner.get().ok_or_else(crate::link::no_plugin)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Decision 57: each told state has its code of S2 section 6, and a ready app has none.
    #[test]
    fn a_told_state_has_its_code() {
        for (state, code) in [
            (AppState::Ready, None),
            (AppState::Deploying, Some("app_starting")),
            (AppState::NeedsSetup, Some("app_not_ready")),
            (AppState::Paused, Some("app_closed")),
            (AppState::Off, Some("app_closed")),
            (AppState::Removed, Some("app_gone")),
        ] {
            assert_eq!(state.code(), code, "{state:?}");
        }
    }

    /// The rights of a document whose access is `access`.
    fn rights(access: &serde_json::Value) -> Vec<Right> {
        let document = serde_json::json!({
            "apiVersion": "works.ever.co/v1", "kind": "Work",
            "spec": { "appSpecVersion": 2, "access": access },
        });
        ever_app_spec::rights_of(&document, ever_app_spec::AppPlace::default())
    }

    #[test]
    fn what_became_of_an_app_reads_plainly() {
        let given = rights(&serde_json::json!({ "frameable": ["https://a.example"] }));
        let wanted = rights(&serde_json::json!({ "cors": "app", "frameable": [] }));
        let proposed = Published::proposed(Some(&given), &wanted).unwrap();
        let waits: Vec<Right> = wanted
            .iter()
            .filter(|right| !given.contains(right))
            .cloned()
            .collect();
        let [cors] = &waits[..] else {
            panic!("only one of them is new: {waits:?}")
        };
        assert_eq!(
            serde_json::to_value(proposed).unwrap(),
            serde_json::json!({
                "result": "proposed", "rights": hash_rights(&waits), "wider": [cors.to_string()],
            })
        );
    }

    #[test]
    fn only_what_opens_something_waits() {
        let wide = rights(&serde_json::json!({ "default": "signed-in" }));
        let narrow = rights(&serde_json::json!({ "default": "invited", "adminsMayOpen": false }));
        assert!(Published::proposed(Some(&narrow), &wide).is_some());
        assert_eq!(Published::proposed(Some(&wide), &narrow), None);
        assert_eq!(Published::proposed(Some(&wide), &wide), None);
        // A new app has what an empty document asks for, and nothing else without a person.
        assert_eq!(
            Published::proposed(None, &rights(&serde_json::json!({}))),
            None
        );
        assert!(Published::proposed(None, &wide).is_some());
    }
}
