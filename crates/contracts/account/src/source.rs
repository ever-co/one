//! An account as a discovery source (spec 081 decision 5, H59 decision 14).
//!
//! Each provider's accounts are one source kind, `account.<provider>`; each connection is one
//! place. A provider plugin registers an [`AccountSource`] for itself into H59's `Sources` at its
//! `init`; the scan itself (loading the connection, opening its credential, listing every kind
//! within the provider's budget, turning objects into items) belongs to the `accounts` plugin,
//! which installs it into the [`AccountScans`] slot. Registration on the provider's side means no
//! start order between `accounts` and its providers: until `accounts` installs its scan, the
//! source lists no place and a scan answers [`SourceError::Unsupported`].

use std::sync::{Arc, PoisonError};
use std::time::Duration;

use async_trait::async_trait;
use ever_one_core::WorkspaceId;
use ever_one_discovery_api::{DiscoverySource, Inventory, ScanRequest, SourceError, SourceRef};

use crate::AccountProvider;

/// How often an account is scanned on its own (spec 081 decision 5: providers rate-limit, and
/// what an account holds changes slowly). A person can scan on demand.
pub const SCAN_PERIOD: Duration = Duration::from_mins(60);

/// The scan of accounts: what the `accounts` plugin installs.
#[async_trait]
pub trait AccountScan: Send + Sync {
    /// The connections of `provider` that `workspace` has (not disconnected), as places.
    ///
    /// # Errors
    /// [`SourceError::Internal`] when the plugin cannot read its own state.
    async fn places(
        &self,
        workspace: WorkspaceId,
        provider: &str,
    ) -> Result<Vec<SourceRef>, SourceError>;

    /// Scans the connection `connection` of `provider` that `workspace` has: read-only, one
    /// probe report per kind.
    ///
    /// # Errors
    /// [`SourceError::NotFound`] for another workspace's connection or none;
    /// [`SourceError::Offline`] for a connection that cannot be scanned now;
    /// [`SourceError::Refused`] for a credential the provider refused.
    async fn scan(
        &self,
        workspace: WorkspaceId,
        provider: &str,
        connection: &str,
        request: &ScanRequest,
    ) -> Result<Inventory, SourceError>;
}

/// The slot the `accounts` plugin installs its scan into. Cloning shares the slot.
#[derive(Clone, Default)]
pub struct AccountScans {
    inner: ever_one_core::BoundSlot<dyn AccountScan>,
}

ever_one_core::single_provider_slot!(AccountScans, inner, dyn AccountScan);

impl std::fmt::Debug for AccountScans {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AccountScans")
            .field("installed", &self.installed())
            .finish()
    }
}

impl AccountScans {
    /// An empty slot.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Installs the scan (a later install replaces it).
    ///
    /// # Errors
    /// `not-the-provider` (forbidden) through a copy the server bound to a plugin that does not
    /// provide the slot; the provider is unchanged.
    pub fn install(&self, scan: Arc<dyn AccountScan>) -> Result<(), ever_one_core::OneError> {
        self.inner.install(scan)
    }

    /// Whether a scan is installed (the `accounts` plugin is on).
    #[must_use]
    pub fn installed(&self) -> bool {
        self.current().is_some()
    }

    fn current(&self) -> Option<Arc<dyn AccountScan>> {
        self.inner
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }
}

/// The discovery source of one provider's accounts: kind `account.<provider>`, title the
/// provider's, places and scans from [`AccountScans`], a scan period of [`SCAN_PERIOD`].
#[derive(Debug, Clone)]
pub struct AccountSource {
    provider: &'static str,
    kind: &'static str,
    title: &'static str,
    scans: AccountScans,
}

impl AccountSource {
    /// The source of `provider`'s accounts, scanned through `scans`.
    #[must_use]
    pub fn new(provider: &dyn AccountProvider, scans: AccountScans) -> Self {
        Self {
            provider: provider.id(),
            kind: provider.source_kind(),
            title: provider.title(),
            scans,
        }
    }
}

#[async_trait]
impl DiscoverySource for AccountSource {
    fn kind(&self) -> &'static str {
        self.kind
    }

    fn title(&self) -> &'static str {
        self.title
    }

    async fn list(&self, workspace: WorkspaceId) -> Result<Vec<SourceRef>, SourceError> {
        // Without the `accounts` plugin there are no connections, so no places.
        match self.scans.current() {
            Some(scan) => scan.places(workspace, self.provider).await,
            None => Ok(Vec::new()),
        }
    }

    async fn scan(
        &self,
        workspace: WorkspaceId,
        id: &str,
        request: &ScanRequest,
    ) -> Result<Inventory, SourceError> {
        match self.scans.current() {
            Some(scan) => scan.scan(workspace, self.provider, id, request).await,
            None => Err(SourceError::Unsupported("accounts is off".into())),
        }
    }

    fn scan_period(&self) -> Option<Duration> {
        Some(SCAN_PERIOD)
    }
}

#[cfg(test)]
mod tests {
    use std::sync::{Arc, Mutex};
    use std::time::Duration;

    use async_trait::async_trait;
    use ever_one_core::WorkspaceId;
    use ever_one_discovery_api::inventory::Item;
    use ever_one_discovery_api::{
        DiscoverySource, Inventory, ScanRequest, SourceError, SourceRef, Sources,
    };

    use super::{AccountScan, AccountScans, AccountSource, SCAN_PERIOD};
    use crate::{
        AccountCx, AccountError, AccountProvider, ConnectMethod, Described, Family, Field,
        ListPage, Method, RateBudget, Verified,
    };

    struct Provider;

    #[async_trait]
    impl AccountProvider for Provider {
        fn id(&self) -> &'static str {
            "fake"
        }
        fn source_kind(&self) -> &'static str {
            "account.fake"
        }
        fn title(&self) -> &'static str {
            "Fake account"
        }
        fn family(&self) -> Family {
            Family::Cloud
        }
        fn connect_methods(&self) -> Vec<ConnectMethod> {
            const FIELDS: &[Field] = &[Field {
                name: "token",
                label: "Token",
                secret: true,
                multiline: false,
                help: "",
            }];
            vec![ConnectMethod {
                method: Method::Token,
                fields: FIELDS,
                scopes: "read",
            }]
        }
        fn capabilities(&self) -> Vec<&'static str> {
            vec!["cloud.server"]
        }
        fn rate_budget(&self) -> RateBudget {
            RateBudget {
                per_hour: 10,
                burst: 1,
            }
        }
        async fn verify(&self, _cx: &AccountCx<'_>) -> Result<Verified, AccountError> {
            Ok(Verified::default())
        }
        async fn list(
            &self,
            _cx: &AccountCx<'_>,
            _kind: &str,
            _page: Option<&str>,
        ) -> Result<ListPage, AccountError> {
            Ok(ListPage::default())
        }
        async fn describe(
            &self,
            _cx: &AccountCx<'_>,
            _kind: &str,
            _native_id: &str,
            _values: bool,
        ) -> Result<Described, AccountError> {
            Err(AccountError::NotFound)
        }
    }

    /// A scan that records what it was asked.
    #[derive(Default)]
    struct Recording(Mutex<Vec<(String, String)>>);

    #[async_trait]
    impl AccountScan for Recording {
        async fn places(
            &self,
            _workspace: WorkspaceId,
            provider: &str,
        ) -> Result<Vec<SourceRef>, SourceError> {
            Ok(vec![SourceRef {
                kind: format!("account.{provider}"),
                id: "acc_1".into(),
                name: "Main".into(),
                online: true,
                detail: String::new(),
            }])
        }
        async fn scan(
            &self,
            _workspace: WorkspaceId,
            provider: &str,
            connection: &str,
            _request: &ScanRequest,
        ) -> Result<Inventory, SourceError> {
            self.0
                .lock()
                .unwrap()
                .push((provider.to_owned(), connection.to_owned()));
            Ok(Inventory::assemble(
                0,
                0,
                vec![],
                vec![Item::new("cloud.server", "1", "web")],
            ))
        }
    }

    #[tokio::test]
    async fn the_source_answers_unsupported_until_accounts_installs_its_scan() {
        let scans = AccountScans::new();
        let source = AccountSource::new(&Provider, scans.clone());
        let sources = Sources::new();
        assert!(sources.register(Arc::new(source.clone())));
        assert_eq!(sources.kinds(), vec!["account.fake"]);
        assert_eq!(source.title(), "Fake account");
        assert_eq!(source.scan_period(), Some(SCAN_PERIOD));
        assert_eq!(SCAN_PERIOD, Duration::from_secs(3600));

        let ws = WorkspaceId::new();
        assert!(!scans.installed());
        assert_eq!(
            source.scan(ws, "acc_1", &ScanRequest::default()).await,
            Err(SourceError::Unsupported("accounts is off".into()))
        );
        assert!(
            source.list(ws).await.unwrap().is_empty(),
            "no connections, no places"
        );

        // Control: an installed scan answers, for this provider and connection.
        let recording = Arc::new(Recording::default());
        scans.install(recording.clone()).unwrap();
        assert!(scans.installed());
        let inventory = source
            .scan(ws, "acc_1", &ScanRequest::default())
            .await
            .unwrap();
        assert_eq!(inventory.items.len(), 1);
        assert_eq!(
            *recording.0.lock().unwrap(),
            vec![("fake".to_owned(), "acc_1".to_owned())]
        );
        assert_eq!(source.list(ws).await.unwrap()[0].kind, "account.fake");
    }
}
