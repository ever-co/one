//! `backup-fake` — the in-memory backup destination provider `fake` (spec 036 / H15,
//! constitution I) for end-to-end tests and offline development.
//!
//! Registers only with `{"enabled": true}` (or `ONE_BACKUP_FAKE=1`), and only on a loopback
//! installation; never in production. Every destination it opens with the same id shares one
//! in-memory store for the whole process ([`shared`]), so a test reaches what a plugin wrote, and
//! can lose an object, flip a byte or make a destination refuse its credentials.

#![cfg_attr(
    test,
    allow(
        clippy::unwrap_used,
        clippy::expect_used,
        clippy::panic,
        reason = "assertions in tests are the point"
    )
)]

use std::sync::{Arc, OnceLock};

use async_trait::async_trait;
use ever_one_backup_api::BackupDestinations;
use ever_one_backup_api::fake::FakeProvider;
use ever_one_plugin_api::{
    Plugin, PluginContext, PluginId, PluginManifest, PluginResult, Registrar, Registration,
};
use serde_json::Value;

/// The manifest.
pub static MANIFEST: PluginManifest = PluginManifest {
    id: PluginId::new("backup-fake"),
    name: "Fake backup destination",
    version: "0.1.0",
    description: "An in-memory backup destination for tests and offline development (opt-in).",
    capabilities: &[],
    permissions: &[],
    outbound_hosts: &[],
    env: &["ONE_BACKUP_FAKE"],
    storage: &[],
};

/// The process's fake provider: what every app's `fake` destinations hold.
#[must_use]
pub fn shared() -> FakeProvider {
    static SHARED: OnceLock<FakeProvider> = OnceLock::new();
    SHARED.get_or_init(FakeProvider::new).clone()
}

/// The plugin.
#[derive(Debug, Default)]
pub struct FakeBackupPlugin;

impl FakeBackupPlugin {
    /// A fresh plugin.
    #[must_use]
    pub const fn new() -> Self {
        Self
    }
}

#[async_trait]
impl Plugin for FakeBackupPlugin {
    fn manifest(&self) -> &'static PluginManifest {
        &MANIFEST
    }

    async fn init(&self, cx: &PluginContext) -> PluginResult<()> {
        let enabled = cx
            .config()
            .get("enabled")
            .and_then(Value::as_bool)
            .unwrap_or(false)
            || ever_one_plugin_api::env::var(&crate::MANIFEST, "ONE_BACKUP_FAKE")
                .is_ok_and(|v| v == "1");
        if !enabled {
            return Ok(());
        }
        // Loopback installations only.
        ever_one_http_api::PublicUrl::loopback_only(
            cx.resources(),
            MANIFEST.id,
            "ONE_BACKUP_FAKE",
        )?;
        if let Some(destinations) = cx.resources().get::<BackupDestinations>() {
            destinations.register(Arc::new(shared()));
        }
        Ok(())
    }

    fn register(&self, _registrar: &mut Registrar<'_>) -> PluginResult<Vec<Registration>> {
        Ok(Vec::new())
    }
}

#[cfg(test)]
mod tests {
    use ever_one_backup_api::{BackupDestination as _, conformance};

    /// The shared provider's destinations conform, and one id is one store.
    #[tokio::test]
    async fn the_shared_fake_conforms_and_one_id_is_one_store() {
        let a = super::shared().destination("bkd_x");
        let failures = conformance::failures(&a, "suite/").await;
        assert!(failures.is_empty(), "{failures:?}");
        a.put("k", bytes::Bytes::from_static(b"1")).await.unwrap();
        assert_eq!(
            super::shared()
                .destination("bkd_x")
                .head("k")
                .await
                .unwrap(),
            Some(1)
        );
    }
}
