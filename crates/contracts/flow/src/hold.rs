//! Holds: a subject's events wait (or are dropped) while something holds it, a maintenance window
//! above all (spec 082 decision 8). Providers register into the [`Holds`] slot; `flows` asks it
//! for each event of a holdable trigger.

use std::fmt;
use std::sync::{Arc, PoisonError, RwLock};

use async_trait::async_trait;
use ever_one_core::WorkspaceId;
use serde::{Deserialize, Serialize};
use time::OffsetDateTime;

use crate::trigger::Subject;

/// A hold on a subject.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Hold {
    /// When it ends; `None` when nobody knows yet (look again later).
    #[serde(with = "time::serde::rfc3339::option")]
    pub until: Option<OffsetDateTime>,
    /// Why, in words ("Weekly update window").
    pub reason: String,
    /// Who holds it (the provider's id).
    pub by: String,
}

/// Something that can hold a subject.
#[async_trait]
pub trait HoldProvider: Send + Sync {
    /// The provider's id (`maintenance`).
    fn id(&self) -> &'static str;

    /// Whether `subject` of `workspace` is held at `at`.
    async fn held(
        &self,
        workspace: WorkspaceId,
        subject: &Subject,
        at: OffsetDateTime,
    ) -> Option<Hold>;
}

/// The slot hold providers register into. A subject is held when one provider says so; when
/// several do, the latest end wins (a hold with no known end beats any end).
#[derive(Clone, Default)]
pub struct Holds {
    inner: Arc<RwLock<Vec<Arc<dyn HoldProvider>>>>,
}

impl fmt::Debug for Holds {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_list().entries(self.ids()).finish()
    }
}

impl Holds {
    /// An empty slot (nothing is ever held).
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Adds a provider; a second one with the same id is refused (`false`).
    #[must_use = "a refused provider holds nothing"]
    pub fn register(&self, provider: Arc<dyn HoldProvider>) -> bool {
        let mut list = self.inner.write().unwrap_or_else(PoisonError::into_inner);
        if list.iter().any(|p| p.id() == provider.id()) {
            return false;
        }
        list.push(provider);
        true
    }

    /// The registered providers' ids.
    #[must_use]
    pub fn ids(&self) -> Vec<&'static str> {
        self.inner
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .iter()
            .map(|p| p.id())
            .collect()
    }

    /// Whether `subject` is held at `at`, and until when.
    pub async fn held(
        &self,
        workspace: WorkspaceId,
        subject: &Subject,
        at: OffsetDateTime,
    ) -> Option<Hold> {
        let providers: Vec<Arc<dyn HoldProvider>> = self
            .inner
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .clone();
        let mut winner: Option<Hold> = None;
        for provider in providers {
            let Some(hold) = provider.held(workspace, subject, at).await else {
                continue;
            };
            winner = Some(match winner {
                None => hold,
                Some(current) => match (current.until, hold.until) {
                    (Some(_), None) => hold,
                    (Some(a), Some(b)) if b > a => hold,
                    _ => current,
                },
            });
        }
        winner
    }
}

#[cfg(test)]
mod tests {
    use super::Holds;
    use crate::testing::ScriptedHold;
    use crate::trigger::{Subject, SubjectKind};
    use ever_one_core::WorkspaceId;
    use std::sync::Arc;
    use time::{Duration, OffsetDateTime};

    #[tokio::test]
    async fn the_latest_end_wins_and_an_open_hold_beats_any_end() {
        let ws = WorkspaceId::new();
        let at = OffsetDateTime::UNIX_EPOCH + Duration::days(1);
        let app = Subject {
            kind: SubjectKind::Resource,
            id: "res_1".into(),
        };
        let holds = Holds::new();
        // Control: with no provider nothing is held.
        assert!(holds.held(ws, &app, at).await.is_none());
        let a = Arc::new(ScriptedHold::named("a"));
        let b = Arc::new(ScriptedHold::named("b"));
        assert!(holds.register(a.clone()));
        assert!(holds.register(b.clone()));
        assert!(!holds.register(Arc::new(ScriptedHold::named("a"))));
        assert!(holds.held(ws, &app, at).await.is_none());

        a.hold(app.clone(), Some(at + Duration::hours(1)));
        b.hold(app.clone(), Some(at + Duration::hours(2)));
        let held = holds.held(ws, &app, at).await.unwrap();
        assert_eq!(held.until, Some(at + Duration::hours(2)));
        assert_eq!(held.by, "b");

        a.hold(app.clone(), None);
        assert_eq!(holds.held(ws, &app, at).await.unwrap().until, None);

        // A hold that ended no longer holds; another subject is not held.
        a.release(&app);
        b.hold(app.clone(), Some(at - Duration::hours(1)));
        assert!(holds.held(ws, &app, at).await.is_none());
        let other = Subject {
            kind: SubjectKind::Node,
            id: "node_1".into(),
        };
        a.hold(app.clone(), None);
        assert!(holds.held(ws, &other, at).await.is_none());
    }
}
