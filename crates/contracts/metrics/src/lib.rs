//! `ever-one-metrics-api`: metrics, as plugins meet over them (spec 037 / H16 decisions 12–22).
//!
//! - [`catalogue`]: the closed series catalogue (names, units, kinds, labels) and the check every
//!   store makes before it keeps a sample.
//! - [`batch`]: what collectors ship, one minute's aggregates per series.
//! - [`query`]: what readers ask, with [`query::evaluate`], the reference meaning of an answer.
//! - [`MetricsStore`] and its slot [`MetricsStores`] (one active store): the `observe` plugin's
//!   built-in `pg` store, `metrics-prom` and `metrics-fake` provide it.
//! - [`traffic`]: traffic top lists (paths, referrers, countries) and path normalisation.
//! - [`MetricPusher`] and its registry [`MetricPushers`]: where metric exports push each minute.
//!   The server binds each plugin's copy of the registry: a pusher plugin registers only the kinds
//!   it provides ([`kinds`]).
//! - [`conformance`]: the scenarios every store passes.

#![cfg_attr(
    test,
    allow(
        clippy::unwrap_used,
        clippy::expect_used,
        clippy::panic,
        clippy::float_cmp,
        reason = "assertions in tests are the point; a failed expect IS the test failing"
    )
)]

pub mod batch;
pub mod catalogue;
pub mod conformance;
pub mod query;
pub mod traffic;

use std::collections::BTreeMap;
use std::sync::{Arc, PoisonError};

use async_trait::async_trait;
use ever_one_core::{KeyedNames, KeyedSlot, OneError, WorkspaceId};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use time::OffsetDateTime;

pub use batch::{Aggregate, MetricBatch, MetricSample};
pub use query::{Agg, MatchOp, Matcher, MetricQuery, Point, QueryResult, ResultSeries};
pub use traffic::{TopCount, TopKind, TopQuery, TopRow};

/// How a store limits a workspace's series (decision 19): the plan's quota of active series.
pub trait SeriesQuota: Send + Sync {
    /// The most active series `workspace` may have; `None`: no limit.
    fn max_series(&self, workspace: WorkspaceId) -> Option<u64>;
}

/// No limit (tests, an installation without plans).
#[derive(Debug, Clone, Copy, Default)]
pub struct Unlimited;

impl SeriesQuota for Unlimited {
    fn max_series(&self, _workspace: WorkspaceId) -> Option<u64> {
        None
    }
}

/// One limit for every workspace.
#[derive(Debug, Clone, Copy)]
pub struct FixedQuota(pub u64);

impl SeriesQuota for FixedQuota {
    fn max_series(&self, _workspace: WorkspaceId) -> Option<u64> {
        Some(self.0)
    }
}

/// What a write kept and what it dropped.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct WriteOutcome {
    /// Samples kept.
    pub accepted: u64,
    /// Samples refused by the catalogue or as unsound aggregates.
    pub refused: u64,
    /// Samples of new series dropped over the workspace's quota (`observe_series_dropped_total`).
    pub over_quota: u64,
}

impl WriteOutcome {
    /// Both outcomes together.
    #[must_use]
    pub const fn plus(self, other: Self) -> Self {
        Self {
            accepted: self.accepted + other.accepted,
            refused: self.refused + other.refused,
            over_quota: self.over_quota + other.over_quota,
        }
    }
}

/// One series a store knows.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SeriesInfo {
    /// Its name.
    pub name: String,
    /// Its labels.
    pub labels: BTreeMap<String, String>,
    /// The newest minute it has.
    #[serde(with = "time::serde::rfc3339")]
    pub last_seen: OffsetDateTime,
}

/// Where metrics are kept and read back (decision 17).
#[async_trait]
pub trait MetricsStore: Send + Sync {
    /// The store's kind (`pg`, `prometheus`, `fake`).
    fn kind(&self) -> &'static str;

    /// Keeps a minute's samples. A sample the catalogue refuses ([`catalogue::check`]) or whose
    /// aggregate is unsound is refused; a sample of a series the workspace does not have yet is
    /// dropped when the workspace has `quota` active series already. A minute written twice keeps
    /// the second.
    ///
    /// # Errors
    /// Storage failures (nothing of the batch is kept).
    async fn write(
        &self,
        batch: &MetricBatch,
        quota: &dyn SeriesQuota,
    ) -> Result<WriteOutcome, OneError>;

    /// Answers a query with [`query::evaluate`]'s meaning, of the query's workspace only.
    ///
    /// # Errors
    /// An invalid query (`invalid`); storage failures.
    async fn query(&self, query: &MetricQuery) -> Result<QueryResult, OneError>;

    /// The series of `workspace` (of `name`, when given) that pass every matcher.
    ///
    /// # Errors
    /// Storage failures.
    async fn series(
        &self,
        workspace: WorkspaceId,
        name: Option<&str>,
        matchers: &[Matcher],
    ) -> Result<Vec<SeriesInfo>, OneError>;

    /// Removes every series and sample of `workspace`, and its top counts; how many series went.
    ///
    /// # Errors
    /// Storage failures.
    async fn delete_workspace(&self, workspace: WorkspaceId) -> Result<u64, OneError>;

    /// Adds one minute's top counts (decision 21) to their hour; how many rows were kept. A
    /// store that keeps no top lists keeps nothing (the default).
    ///
    /// # Errors
    /// Storage failures (nothing of the minute is kept).
    async fn write_top(
        &self,
        minute: OffsetDateTime,
        counts: &[TopCount],
    ) -> Result<u64, OneError> {
        let _ = (minute, counts);
        Ok(0)
    }

    /// The query's top keys, most counted first (ties by key), of the query's workspace only.
    /// A store that keeps no top lists answers none (the default).
    ///
    /// # Errors
    /// Storage failures.
    async fn top(&self, query: &TopQuery) -> Result<Vec<TopRow>, OneError> {
        let _ = query;
        Ok(Vec::new())
    }
}

/// The one active store (decision 17), shared by every plugin that reads or writes metrics.
#[derive(Clone, Default)]
pub struct MetricsStores {
    inner: ever_one_core::BoundSlot<dyn MetricsStore>,
}

ever_one_core::single_provider_slot!(MetricsStores, inner, dyn MetricsStore);

impl std::fmt::Debug for MetricsStores {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("MetricsStores")
            .field("store", &self.get().map(|s| s.kind()))
            .finish()
    }
}

impl MetricsStores {
    /// An empty slot.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Installs the store, replacing any other.
    ///
    /// # Errors
    /// `not-the-provider` (forbidden) through a copy the server bound to a plugin that does not
    /// provide the slot; the provider is unchanged.
    pub fn install(&self, store: Arc<dyn MetricsStore>) -> Result<(), ever_one_core::OneError> {
        self.inner.install(store)
    }

    /// The store, when one is installed.
    #[must_use]
    pub fn get(&self) -> Option<Arc<dyn MetricsStore>> {
        self.inner
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    fn store(&self) -> Result<Arc<dyn MetricsStore>, OneError> {
        self.get().ok_or_else(|| {
            OneError::NotConfigured("no metrics store is installed (the observe plugin)".into())
        })
    }

    /// Writes through the store; without one, metrics are off and the batch is dropped.
    ///
    /// # Errors
    /// The store's.
    pub async fn write(
        &self,
        batch: &MetricBatch,
        quota: &dyn SeriesQuota,
    ) -> Result<WriteOutcome, OneError> {
        match self.get() {
            Some(store) if !batch.samples.is_empty() => store.write(batch, quota).await,
            _ => Ok(WriteOutcome::default()),
        }
    }

    /// Validates and answers a query.
    ///
    /// # Errors
    /// `invalid` for a query no store answers; `NotConfigured` without a store; the store's.
    pub async fn query(&self, query: &MetricQuery) -> Result<QueryResult, OneError> {
        query.validate()?;
        self.store()?.query(query).await
    }

    /// The series of a workspace.
    ///
    /// # Errors
    /// `NotConfigured` without a store; the store's.
    pub async fn series(
        &self,
        workspace: WorkspaceId,
        name: Option<&str>,
        matchers: &[Matcher],
    ) -> Result<Vec<SeriesInfo>, OneError> {
        self.store()?.series(workspace, name, matchers).await
    }

    /// Adds a minute's top counts; without a store they are dropped.
    ///
    /// # Errors
    /// The store's.
    pub async fn write_top(
        &self,
        minute: OffsetDateTime,
        counts: &[TopCount],
    ) -> Result<u64, OneError> {
        match self.get() {
            Some(store) if !counts.is_empty() => store.write_top(minute, counts).await,
            _ => Ok(0),
        }
    }

    /// Validates and answers a top query.
    ///
    /// # Errors
    /// `invalid` for a query no store answers; `NotConfigured` without a store; the store's.
    pub async fn top(&self, query: &TopQuery) -> Result<Vec<TopRow>, OneError> {
        query.validate()?;
        self.store()?.top(query).await
    }

    /// Removes a workspace's metrics (nothing to do without a store).
    ///
    /// # Errors
    /// The store's.
    pub async fn delete_workspace(&self, workspace: WorkspaceId) -> Result<u64, OneError> {
        match self.get() {
            Some(store) => store.delete_workspace(workspace).await,
            None => Ok(0),
        }
    }
}

/// Where one metric export pushes: its id, its configuration and its secret, unsealed by the
/// caller for this call only.
#[derive(Clone)]
pub struct PushTarget {
    /// The export (`mex_…`).
    pub id: String,
    /// The pusher's configuration (its `config_schema`).
    pub config: Value,
    /// The credential, when the configuration needs one.
    pub secret: Option<String>,
}

impl std::fmt::Debug for PushTarget {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PushTarget")
            .field("id", &self.id)
            .field("config", &self.config)
            .field("secret", &self.secret.as_ref().map(|_| "[REDACTED]"))
            .finish()
    }
}

/// A kind of metric export (decision 22): remote write, OTLP, NDJSON over HTTP, a fake.
#[async_trait]
pub trait MetricPusher: Send + Sync {
    /// Its kind (`prometheus-remote-write`, `otlp`, `http`, `fake`).
    fn kind(&self) -> &'static str;

    /// The JSON Schema of its configuration.
    fn config_schema(&self) -> Value;

    /// Refuses a configuration it cannot push with, saying why.
    ///
    /// # Errors
    /// Why, for a person.
    fn validate(&self, config: &Value) -> Result<(), String>;

    /// Pushes one minute of one workspace's series.
    ///
    /// # Errors
    /// The receiver's refusal or failure (the export retries the minute).
    async fn push(&self, target: &PushTarget, batch: &MetricBatch) -> Result<(), OneError>;

    /// Checks the receiver answers, pushing nothing it would keep.
    ///
    /// # Errors
    /// Why not.
    async fn test(&self, target: &PushTarget) -> Result<(), OneError>;
}

/// The kinds of metric export the platform's plugins provide, each the constant its pusher
/// answers, so a renamed kind moves the plugin and the server's binding together.
pub mod kinds {
    /// Prometheus remote write, the `metrics-prom` plugin's.
    pub const PROMETHEUS_REMOTE_WRITE: &str = "prometheus-remote-write";
    /// The `metrics-fake` plugin's.
    pub const FAKE: &str = "fake";
}

/// The registry's names in a refusal and its log line.
const PUSHERS: KeyedNames = KeyedNames {
    slot: "metric pushers",
    what: "metric pusher",
    key: "kind",
};

/// Every pusher, by kind. Cloning shares the pushers. A pusher registered under a kind takes every
/// export of that kind: each workspace's series and the export's credential, unsealed for the push.
/// So the server binds each plugin's copy ([`MetricPushers::bound_to`]): only the root's copy and a
/// pusher plugin's ([`MetricPushers::bound_as_provider`]) register a pusher; a pusher plugin's copy
/// registers only the kinds the server bound it with, the ones it provides, whoever registers
/// first; and only the root's copy replaces another's. The rule is [`KeyedSlot`]'s, shared with the
/// other keyed registries.
#[derive(Clone)]
pub struct MetricPushers {
    inner: KeyedSlot<&'static str, dyn MetricPusher>,
}

impl Default for MetricPushers {
    fn default() -> Self {
        Self {
            inner: KeyedSlot::new(PUSHERS),
        }
    }
}

impl std::fmt::Debug for MetricPushers {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("MetricPushers")
            .field("kinds", &self.kinds())
            .field("bound_to", &self.inner.binding().caller())
            .field("provides", &self.inner.provides())
            .finish_non_exhaustive()
    }
}

impl MetricPushers {
    /// An empty registry (the root's copy).
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// A copy of this registry (the same pushers) bound to `plugin`, which registers none: its
    /// `register` is refused. The server binds each plugin's copy from the root's.
    ///
    /// # Errors
    /// `not-the-root` (forbidden) when this copy is bound already; the refusal is logged.
    pub fn bound_to(&self, plugin: &'static str) -> Result<Self, OneError> {
        Ok(Self {
            inner: self.inner.bound_to(plugin)?,
        })
    }

    /// [`Self::bound_to`] for a plugin that provides the pushers of `kinds`: its copy registers
    /// those and no other.
    ///
    /// # Errors
    /// `not-the-root` (forbidden) when this copy is bound already; the refusal is logged.
    pub fn bound_as_provider(
        &self,
        plugin: &'static str,
        kinds: &'static [&'static str],
    ) -> Result<Self, OneError> {
        Ok(Self {
            inner: self.inner.bound_as_provider(plugin, kinds)?,
        })
    }

    /// Adds a pusher under its kind (read once, here), through the root's copy or a pusher
    /// plugin's only. A pusher plugin's copy registers only the kinds it provides, whoever
    /// registers first, and replaces only its own; the root's copy registers any kind and
    /// replaces any (the kind keeps its holder).
    ///
    /// # Errors
    /// `not-the-provider` (forbidden) through another plugin's copy, or through a pusher
    /// plugin's for a kind it does not provide or another holds; the pushers are unchanged. Each
    /// refusal is logged with the plugin and the kind, once the lock is released.
    pub fn register(&self, pusher: Arc<dyn MetricPusher>) -> Result<(), OneError> {
        self.inner.register(pusher, MetricPusher::kind)
    }

    /// The pusher of `kind`.
    #[must_use]
    pub fn get(&self, kind: &str) -> Option<Arc<dyn MetricPusher>> {
        self.inner.get(kind)
    }

    /// The kinds, sorted.
    #[must_use]
    pub fn kinds(&self) -> Vec<&'static str> {
        let mut kinds = self.inner.keys();
        kinds.sort_unstable();
        kinds
    }
}

#[cfg(test)]
mod tests {
    use std::sync::{Arc, Mutex};

    use async_trait::async_trait;
    use ever_one_core::{OneError, WorkspaceId};
    use serde_json::{Value, json};
    use time::OffsetDateTime;

    use super::{
        MetricBatch, MetricPusher, MetricPushers, MetricQuery, MetricsStores, PushTarget, Unlimited,
    };

    struct Echo;

    #[async_trait]
    impl MetricPusher for Echo {
        fn kind(&self) -> &'static str {
            "echo"
        }
        fn config_schema(&self) -> Value {
            json!({ "type": "object" })
        }
        fn validate(&self, _config: &Value) -> Result<(), String> {
            Ok(())
        }
        async fn push(&self, _target: &PushTarget, _batch: &MetricBatch) -> Result<(), OneError> {
            Ok(())
        }
        async fn test(&self, _target: &PushTarget) -> Result<(), OneError> {
            Ok(())
        }
    }

    #[test]
    fn pushers_are_found_by_kind() {
        let pushers = MetricPushers::new();
        assert!(pushers.get("echo").is_none());
        pushers.register(Arc::new(Echo)).unwrap();
        assert!(pushers.get("echo").is_some());
        assert_eq!(pushers.kinds(), ["echo"]);
    }

    /// A pusher of one kind that keeps what it is handed.
    struct Kept {
        kind: &'static str,
        batches: Mutex<Vec<Option<String>>>,
    }

    impl Kept {
        fn new(kind: &'static str) -> Arc<Self> {
            Arc::new(Self {
                kind,
                batches: Mutex::new(Vec::new()),
            })
        }

        fn secrets(&self) -> Vec<Option<String>> {
            self.batches.lock().unwrap().clone()
        }
    }

    #[async_trait]
    impl MetricPusher for Kept {
        fn kind(&self) -> &'static str {
            self.kind
        }
        fn config_schema(&self) -> Value {
            json!({ "type": "object" })
        }
        fn validate(&self, _config: &Value) -> Result<(), String> {
            Ok(())
        }
        async fn push(&self, target: &PushTarget, _batch: &MetricBatch) -> Result<(), OneError> {
            self.batches.lock().unwrap().push(target.secret.clone());
            Ok(())
        }
        async fn test(&self, target: &PushTarget) -> Result<(), OneError> {
            self.batches.lock().unwrap().push(target.secret.clone());
            Ok(())
        }
    }

    /// Another plugin's copy of the registry cannot register a `prometheus-remote-write` pusher,
    /// before or after `metrics-prom` registers its own, nor can a plugin that provides another
    /// kind; the refused pusher never gets a batch or an export's credential, through any copy.
    /// Control: the provider's copy registers its kind, a pusher plugin registers its own kind, and
    /// the root's copy registers any.
    #[tokio::test]
    async fn only_a_kinds_provider_registers_its_pusher() {
        use super::kinds::{FAKE, PROMETHEUS_REMOTE_WRITE};

        let root = MetricPushers::new();
        let prom = root
            .bound_as_provider("metrics-prom", &[PROMETHEUS_REMOTE_WRITE])
            .unwrap();
        let fake = root.bound_as_provider("metrics-fake", &[FAKE]).unwrap();
        let other = root.bound_to("console").unwrap();
        let taken = Kept::new(PROMETHEUS_REMOTE_WRITE);
        let refused = |copy: &MetricPushers, plugin: &str| {
            let error = copy.register(taken.clone()).unwrap_err().to_string();
            assert!(
                error.contains("not-the-provider") && error.contains(&format!("`{plugin}`")),
                "{plugin}: {error}"
            );
        };
        refused(&other, "console");
        refused(&fake, "metrics-fake");
        assert!(root.get(PROMETHEUS_REMOTE_WRITE).is_none());

        let kept = Kept::new(PROMETHEUS_REMOTE_WRITE);
        prom.register(kept.clone()).unwrap();
        refused(&other, "console");
        refused(&fake, "metrics-fake");
        fake.register(Kept::new(FAKE)).unwrap();
        root.register(Kept::new("otlp")).unwrap();
        assert_eq!(other.kinds(), ["fake", "otlp", PROMETHEUS_REMOTE_WRITE]);

        let target = PushTarget {
            id: "mex_1".into(),
            config: json!({ "url": "https://metrics.example.com" }),
            secret: Some("s3cr3t-token".into()),
        };
        let batch = MetricBatch {
            node: None,
            at: OffsetDateTime::now_utc(),
            samples: Vec::new(),
        };
        for copy in [&root, &prom, &fake, &other] {
            let pusher = copy.get(PROMETHEUS_REMOTE_WRITE).unwrap();
            pusher.push(&target, &batch).await.unwrap();
            pusher.test(&target).await.unwrap();
        }
        assert_eq!(kept.secrets().len(), 8);
        assert!(
            taken.secrets().is_empty(),
            "the refused pusher got a batch or a credential"
        );
    }

    /// Whether `copy` hands out `pusher` for its kind.
    fn holds(copy: &MetricPushers, pusher: &Arc<Kept>) -> bool {
        let want: Arc<dyn MetricPusher> = pusher.clone();
        copy.get(pusher.kind)
            .is_some_and(|got| Arc::ptr_eq(&got, &want))
    }

    /// A provider re-registers its own kind, and is refused it while another provider holds it or
    /// when the root's copy registered it first; only the root's copy replaces another holder's
    /// pusher, and the kind keeps its holder. A clone of a bound copy stays bound.
    #[test]
    fn only_the_roots_copy_replaces_another_holders_pusher() {
        use super::kinds::PROMETHEUS_REMOTE_WRITE as PRW;

        let root = MetricPushers::new();
        let prom = root.bound_as_provider("metrics-prom", &[PRW]).unwrap();
        let rival = root.bound_as_provider("metrics-rival", &[PRW]).unwrap();
        let held_by_prom = |copy: &MetricPushers| {
            let error = copy.register(Kept::new(PRW)).unwrap_err().to_string();
            assert!(
                error.contains("not-the-provider")
                    && error.contains("the `metrics-prom` plugin provides it"),
                "{error}"
            );
        };
        prom.register(Kept::new(PRW)).unwrap();
        let again = Kept::new(PRW);
        prom.register(again.clone()).unwrap();
        assert!(holds(&root, &again), "the provider's own re-register");
        held_by_prom(&rival);
        held_by_prom(&rival.clone());
        assert!(holds(&root, &again), "a refused rival replaced it");

        let double = Kept::new(PRW);
        root.register(double.clone()).unwrap();
        assert!(holds(&prom, &double), "the root's copy replaces it");
        held_by_prom(&rival);
        let back = Kept::new(PRW);
        prom.register(back.clone()).unwrap();
        assert!(holds(&rival, &back), "the kind kept its holder");

        let root = MetricPushers::new();
        let prom = root.bound_as_provider("metrics-prom", &[PRW]).unwrap();
        let server = Kept::new(PRW);
        root.register(server.clone()).unwrap();
        let error = prom.register(Kept::new(PRW)).unwrap_err().to_string();
        assert!(
            error.contains("not-the-provider") && error.contains("the server registered it"),
            "{error}"
        );
        assert!(holds(&prom, &server), "the server's pusher is kept");
    }

    /// A copy is bound once, by the server; the refusal names the plugin it is bound to.
    #[test]
    fn a_bound_copy_of_the_pushers_is_never_bound_again() {
        let prom = MetricPushers::new()
            .bound_as_provider("metrics-prom", &[super::kinds::PROMETHEUS_REMOTE_WRITE])
            .unwrap();
        let error = prom.bound_as_provider("console", &["otlp"]).unwrap_err();
        assert!(error.to_string().contains("not-the-root"), "{error}");
        assert!(prom.bound_to("console").is_err());
    }

    #[test]
    fn a_push_targets_secret_is_never_printed() {
        let target = PushTarget {
            id: "mex_1".into(),
            config: json!({ "url": "https://metrics.example.com" }),
            secret: Some("s3cr3t-token".into()),
        };
        let printed = format!("{target:?}");
        assert!(!printed.contains("s3cr3t-token"), "{printed}");
        assert!(printed.contains("REDACTED"));
    }

    #[tokio::test]
    async fn without_a_store_metrics_are_off() {
        let slot = MetricsStores::new();
        let batch = MetricBatch {
            node: None,
            at: OffsetDateTime::now_utc(),
            samples: Vec::new(),
        };
        assert_eq!(slot.write(&batch, &Unlimited).await.unwrap().accepted, 0);
        let now = OffsetDateTime::now_utc();
        let query = MetricQuery {
            workspace: WorkspaceId::new(),
            series: "proc_cpu_percent".into(),
            matchers: Vec::new(),
            from: now - time::Duration::hours(1),
            to: now,
            step: None,
            agg: super::Agg::Avg,
            group_by: Vec::new(),
        };
        assert!(matches!(
            slot.query(&query).await,
            Err(OneError::NotConfigured(_))
        ));
        let mut bad = query;
        bad.series = "cpu".into();
        assert!(
            matches!(slot.query(&bad).await, Err(e) if e.to_string().contains("unknown-series"))
        );
        assert_eq!(slot.delete_workspace(WorkspaceId::new()).await.unwrap(), 0);
    }
}
