//! Read-only proof of a running step's exclusive claim.

use std::sync::{Arc, Weak};

use ever_one_core::{OneError, WorkspaceId};
use time::OffsetDateTime;
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;

use crate::cx::Facts;
use crate::engine::{Engine, Inner};
use crate::model::{CANCEL, ProgramId, SUPERSEDE};
use crate::store::sql;

/// The root program and resource that must own an external action. Supply the
/// expected values from the operation being authorized.
#[derive(Clone, Copy)]
pub struct LeaseScope<'a> {
    /// Program on the approved operation.
    pub program: &'a str,
    /// Expected root definition. A called frame cannot act as the root.
    pub kind: &'a str,
    /// Step allowed to perform this operation.
    pub label: &'a str,
    /// Workspace which owns the subject.
    pub workspace: WorkspaceId,
    /// Exact subject of the exclusive group.
    pub subject: &'a str,
    /// Required exclusive group.
    pub group: &'a str,
}

/// A capability to recheck one exclusive claim. Only a running step can
/// obtain one. It never gives callers the lease owner, SQL pool or a way
/// to extend the claim.
pub struct StepLease {
    engine: Weak<Inner>,
    lifetime: Weak<()>,
    lost: CancellationToken,
    until: Instant,
    owner: String,
    id: ProgramId,
    label: String,
    seq: i64,
    window_end: Option<OffsetDateTime>,
}

impl StepLease {
    pub(crate) fn new(
        engine: &Engine,
        facts: &Facts,
        owner: &str,
        lost: &CancellationToken,
        until: Instant,
        lifetime: &Arc<()>,
    ) -> Self {
        Self {
            engine: Arc::downgrade(&engine.inner),
            // Compensation, calls and a switch back from a called frame
            // cannot authorize fresh external work as the root program.
            lifetime: if facts.ending.is_none() && facts.kind == facts.active_kind {
                Arc::downgrade(lifetime)
            } else {
                Weak::new()
            },
            lost: lost.clone(),
            until,
            owner: owner.to_owned(),
            id: facts.id.clone(),
            label: facts.label.clone(),
            seq: facts.step_seq,
            window_end: facts.window_end,
        }
    }

    fn alive(&self) -> bool {
        self.lifetime.strong_count() > 0 && !self.lost.is_cancelled() && Instant::now() < self.until
    }

    /// Recheck the live row and pending stop signals immediately before an
    /// external action. This read holds no lock over that action. The receiver
    /// still needs its own preconditions and idempotency key.
    ///
    /// # Errors
    /// A storage error must stop the action.
    pub async fn current(&self, scope: LeaseScope<'_>) -> Result<bool, OneError> {
        self.check(scope, None).await
    }

    /// Check an exclusive child together with the exclusive parent that is
    /// waiting for it on the same resource. A stop signal to either prevents
    /// new actions, including before the parent can forward it to its child.
    ///
    /// # Errors
    /// A storage error must stop the action.
    pub async fn current_child(
        &self,
        scope: LeaseScope<'_>,
        parent: LeaseScope<'_>,
    ) -> Result<bool, OneError> {
        if scope.workspace != parent.workspace || scope.subject != parent.subject {
            return Ok(false);
        }
        self.check(scope, Some(parent)).await
    }

    async fn check(
        &self,
        scope: LeaseScope<'_>,
        parent: Option<LeaseScope<'_>>,
    ) -> Result<bool, OneError> {
        if !self.alive() || self.id.as_str() != scope.program || self.label != scope.label {
            return Ok(false);
        }
        let Some(engine) = self.engine.upgrade() else {
            return Ok(false);
        };
        // A step woken from a wait has not committed its next status yet.
        // Compare expiry after the read so time waiting for the pool counts.
        // PostgreSQL LEAST ignores null deadlines. A child can never use
        // a top-level check to omit its parent's scope and stop signals.
        let expiry: Option<OffsetDateTime> = sqlx::query_scalar(
            "SELECT LEAST(p.lease_until, p.hard_deadline_at, root.hard_deadline_at)
               FROM one_program p LEFT JOIN one_program root ON p.parent_id = root.id
              WHERE p.id = $1 AND p.lease_owner = $2 AND p.lease_until IS NOT NULL
                AND p.step_seq = $3 AND p.label = $4 AND p.kind = $5 AND p.active_kind = p.kind
                AND p.workspace_id = $6 AND p.subject = $7 AND p.exclusive_group = $8
                AND p.queued_group IS NULL AND p.ending IS NULL AND p.frames = '[]'::jsonb
                AND p.status IN ('running','waiting')
                AND p.parent_id IS NOT DISTINCT FROM $11
                AND ($11 IS NULL OR (root.kind = $12 AND root.active_kind = root.kind
                    AND root.label = $13 AND root.exclusive_group = $14
                    AND root.workspace_id = $6 AND root.subject = $7 AND root.ending IS NULL
                    AND root.frames = '[]'::jsonb AND root.parent_id IS NULL
                    AND root.status = 'waiting' AND root.wait_reason = 'children'))
                AND NOT EXISTS (SELECT 1 FROM one_program_semaphore s
                    WHERE s.program_id IN (p.id, root.id) AND s.name IN ($9,$10) AND s.count > 0)",
        )
        .bind(self.id.as_str())
        .bind(&self.owner)
        .bind(self.seq)
        .bind(&self.label)
        .bind(scope.kind)
        .bind(scope.workspace.to_string())
        .bind(scope.subject)
        .bind(scope.group)
        .bind(CANCEL)
        .bind(SUPERSEDE)
        .bind(parent.map(|s| s.program))
        .bind(parent.map(|s| s.kind))
        .bind(parent.map(|s| s.label))
        .bind(parent.map(|s| s.group))
        .fetch_optional(&engine.pool)
        .await
        .map_err(sql)?;
        let now = engine.clock.now();
        Ok(self.alive()
            && self.window_end.is_none_or(|end| now < end)
            && expiry.is_some_and(|until| now < until))
    }
}

#[cfg(all(test, feature = "harness"))]
mod tests;
