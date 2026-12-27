//! The fleet render slot (spec 028 / H07): a `GitOps` target with the `fleet-v1` layout proposes
//! the files spec 021's render makes of a registered app, byte for byte what `ever-one apps render`
//! writes. The `apps` plugin holds the manifests and fills the slot; the `kubernetes` plugin's
//! `GitOps` adapter reads it. Empty, every call answers [`OneError::NotConfigured`].

use std::collections::BTreeMap;
use std::sync::{Arc, PoisonError};

use async_trait::async_trait;
use ever_one_core::OneError;

/// The environments of the fleet layout, in spec 021's names.
pub const FLEET_ENVS: [&str; 3] = ["dev", "stage", "prod"];

/// The fleet environment a resource model environment maps to: `development` → `dev`,
/// `staging` → `stage`, `production` → `prod` (spec 022's import of an app manifest, the other
/// way round); `None` for any other environment.
#[must_use]
pub fn fleet_env(environment: &str) -> Option<&'static str> {
    match environment {
        "development" => Some("dev"),
        "staging" => Some("stage"),
        "production" => Some("prod"),
        _ => None,
    }
}

/// What the `apps` plugin provides behind [`FleetApps`].
#[async_trait]
pub trait FleetRenderer: Send + Sync {
    /// The files of `app` in the fleet environment `env` (`dev`, `stage` or `prod`): path
    /// (relative to the repository's root, `/`-separated) → contents. `None` when no app has
    /// that id.
    ///
    /// `folder` is what `apps/<app>-<env>/` holds in the repository now, file name → contents:
    /// production's images are pinned by digest there, and the render keeps the digests it finds.
    /// `dev` and `stage` read nothing of it.
    ///
    /// # Errors
    /// An environment that is none of the three; `prod` with an image `folder` does not pin;
    /// storage failures.
    async fn files(
        &self,
        app: &str,
        env: &str,
        folder: &BTreeMap<String, String>,
    ) -> Result<Option<BTreeMap<String, String>>, OneError>;
}

/// The fleet render slot (filled by `apps`).
#[derive(Clone, Default)]
pub struct FleetApps {
    inner: ever_one_core::BoundSlot<dyn FleetRenderer>,
}

ever_one_core::single_provider_slot!(FleetApps, inner, dyn FleetRenderer);

impl std::fmt::Debug for FleetApps {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("FleetApps").finish_non_exhaustive()
    }
}

impl FleetApps {
    /// An empty slot.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Installs the renderer.
    ///
    /// # Errors
    /// `not-the-provider` (forbidden) through a copy the server bound to a plugin that does not
    /// provide the slot; the provider is unchanged.
    pub fn install(&self, renderer: Arc<dyn FleetRenderer>) -> Result<(), ever_one_core::OneError> {
        self.inner.install(renderer)
    }

    /// See [`FleetRenderer::files`].
    ///
    /// # Errors
    /// [`OneError::NotConfigured`] without a renderer; the renderer's.
    pub async fn files(
        &self,
        app: &str,
        env: &str,
        folder: &BTreeMap<String, String>,
    ) -> Result<Option<BTreeMap<String, String>>, OneError> {
        let renderer = self
            .inner
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
            .ok_or_else(|| OneError::NotConfigured("no fleet renderer is installed".into()))?;
        renderer.files(app, env, folder).await
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use ever_one_core::OneError;

    use super::{FleetApps, fleet_env};

    #[test]
    fn the_three_environments_map_and_no_other_does() {
        assert_eq!(fleet_env("development"), Some("dev"));
        assert_eq!(fleet_env("staging"), Some("stage"));
        assert_eq!(fleet_env("production"), Some("prod"));
        assert_eq!(fleet_env("preview-42"), None);
        assert_eq!(
            fleet_env("dev"),
            None,
            "the fleet's own names are not environments"
        );
    }

    #[tokio::test]
    async fn an_empty_slot_says_so() {
        assert!(matches!(
            FleetApps::new()
                .files("acme-shop", "dev", &BTreeMap::new())
                .await,
            Err(OneError::NotConfigured(_))
        ));
    }
}
