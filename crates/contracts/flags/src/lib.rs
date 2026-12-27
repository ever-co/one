//! `ever-one-flags-api` — feature flags (spec 005 §2.3; plan §3.3).
//!
//! Evaluated **server-side only**, for a context of who is asking (account, workspace, plan).
//! `flags-db` is the in-house provider; others (PostHog) register too and the first one that knows
//! a key answers. Flags never gate anything a local `0` can do (R5), and they never replace a
//! project's runtime `ever.yml` choices (R17).

use std::collections::BTreeMap;
use std::sync::{Arc, PoisonError, RwLock};

use async_trait::async_trait;
use ever_one_core::{AccountId, OneError, WorkspaceId};

/// Who a flag is evaluated for.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct FlagContext {
    /// The signed-in account, if any.
    pub account: Option<AccountId>,
    /// The active workspace, if any.
    pub workspace: Option<WorkspaceId>,
    /// The workspace's plan key, when billing knows it.
    pub plan: Option<String>,
}

/// A flag source.
#[async_trait]
pub trait FlagProvider: Send + Sync {
    /// Stable id (`db`, `posthog`).
    fn id(&self) -> &str;

    /// Every flag this provider knows, evaluated for `ctx`.
    ///
    /// # Errors
    /// Provider failures (callers treat a failing provider as "off").
    async fn evaluate_all(&self, ctx: &FlagContext) -> Result<BTreeMap<String, bool>, OneError>;
}

/// The registry of flag providers.
#[derive(Clone, Default)]
pub struct Flags {
    inner: Arc<RwLock<Vec<Arc<dyn FlagProvider>>>>,
}

impl std::fmt::Debug for Flags {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Flags").finish_non_exhaustive()
    }
}

impl Flags {
    /// An empty registry.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Adds a provider (replacing one with the same id).
    pub fn register(&self, provider: Arc<dyn FlagProvider>) {
        let mut list = self.inner.write().unwrap_or_else(PoisonError::into_inner);
        list.retain(|p| p.id() != provider.id());
        list.push(provider);
    }

    /// Every flag for `ctx` (earlier providers win a key; a failing provider contributes nothing).
    pub async fn all(&self, ctx: &FlagContext) -> BTreeMap<String, bool> {
        let providers = self
            .inner
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .clone();
        let mut out = BTreeMap::new();
        for p in providers {
            if let Ok(flags) = p.evaluate_all(ctx).await {
                for (k, v) in flags {
                    out.entry(k).or_insert(v);
                }
            }
        }
        out
    }

    /// Whether `key` is on for `ctx` (off when unknown).
    pub async fn enabled(&self, key: &str, ctx: &FlagContext) -> bool {
        self.all(ctx).await.get(key).copied().unwrap_or(false)
    }
}
