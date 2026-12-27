//! Volume usage (spec 034 / H13 decision 10): every five minutes each placed volume (a
//! row the plugin's consumer keeps as volumes are made, changed and moved) is inspected on its
//! target, and its row in `p_volumes.volumes` keeps the bytes and inodes it uses.
//! Crossing 80 % of its size publishes `volume.usage_high` once, crossing 95 % `volume.full` once
//! (on the topic `volumes:<workspace>`, for H17 to notify); falling back under 80 % resets the
//! level, so the next crossing is told again.
//!
//! A volume that is not placed, whose target is gone or cannot be reached, is left for the next
//! pass: a pass never fails for one volume.

use async_trait::async_trait;
use ever_one_core::{OneError, PendingEvent, WorkspaceId};
use ever_one_db::OutboxWriter;
use ever_one_deploy_api::workload_target::TargetCx;
use ever_one_plugin_api::{JobHandler, JobOutcome};
use serde_json::json;

use crate::placed::{Lookup, Placed};

/// The job's kind.
pub const USAGE_JOB: &str = "volumes.usage";

/// How often the pass runs (decision 10).
pub const EVERY: std::time::Duration = std::time::Duration::from_mins(5);

/// How many volumes a pass reads at once.
const PAGE: i64 = 200;

/// The share of its size from which a volume is reported as filling up.
pub const HIGH: i16 = 80;

/// The share from which it is reported full.
pub const FULL: i16 = 95;

/// The level `used` of `size` bytes is at: 0, [`HIGH`] or [`FULL`].
#[must_use]
pub fn level(used: u64, size: u64) -> i16 {
    if size == 0 {
        return 0;
    }
    let percent = used.saturating_mul(100) / size;
    if percent >= u64::try_from(FULL).unwrap_or(95) {
        FULL
    } else if percent >= u64::try_from(HIGH).unwrap_or(80) {
        HIGH
    } else {
        0
    }
}

/// What a crossing from `before` to `now` tells: the event to publish, if any. Rising tells the
/// level reached (straight past 80 to 95 tells `volume.full` only); falling tells nothing.
#[must_use]
pub fn crossing(before: i16, now: i16) -> Option<&'static str> {
    if now <= before {
        return None;
    }
    match now {
        FULL => Some("volume.full"),
        HIGH => Some("volume.usage_high"),
        _ => None,
    }
}

/// The pass.
pub(crate) struct Usage {
    pub(crate) lookup: Lookup,
}

impl Usage {
    /// One pass; how many volumes it measured.
    ///
    /// # Errors
    /// Storage failures.
    pub(crate) async fn pass(&self) -> Result<usize, OneError> {
        let mut measured = 0;
        let mut after = String::new();
        loop {
            // The volumes in use, a page at a time (the consumer keeps a row for each placed one).
            let page: Vec<(String, String)> = sqlx::query_as(
                "SELECT resource_id, workspace_id FROM p_volumes.volumes \
                 WHERE resource_id > $1 AND state NOT IN ('retained', 'deleting', 'deleted') \
                 ORDER BY resource_id LIMIT $2",
            )
            .bind(&after)
            .bind(PAGE)
            .fetch_all(&self.lookup.pool)
            .await
            .map_err(|e| OneError::internal(format!("volumes: {e}")))?;
            let Some((last, _)) = page.last() else {
                return Ok(measured);
            };
            after.clone_from(last);
            for (id, workspace) in &page {
                let Ok(workspace) = workspace.parse::<WorkspaceId>() else {
                    continue;
                };
                // Not placed any more, its target gone: nothing to measure now.
                let Ok(placed) = self.lookup.placed(Some(workspace), id).await else {
                    continue;
                };
                if self.measure(workspace, &placed).await? {
                    measured += 1;
                }
            }
            if page.len() < usize::try_from(PAGE).unwrap_or(usize::MAX) {
                return Ok(measured);
            }
        }
    }

    /// Inspects one volume and keeps what it uses; publishes a crossing. `false` when its target
    /// did not answer.
    async fn measure(&self, workspace: WorkspaceId, placed: &Placed) -> Result<bool, OneError> {
        let Ok(info) = placed
            .adapter
            .inspect(&TargetCx::new(), &placed.row, &placed.volume)
            .await
        else {
            return Ok(false);
        };
        let v = &placed.volume;
        let size = info
            .size_bytes
            .unwrap_or_else(|| u64::from(v.size_gib) * 1024 * 1024 * 1024);
        let used = info.used_bytes.unwrap_or(0);
        let now = level(used, size);
        let storage = |e: sqlx::Error| OneError::internal(format!("volumes: {e}"));
        let mut tx = self.lookup.pool.begin().await.map_err(storage)?;
        sqlx::query(
            "INSERT INTO p_volumes.volumes                  (resource_id, workspace_id, target_id, node_target_id, driver, size_gib,                   encrypted, key_version, external_name)              VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9) ON CONFLICT (resource_id) DO NOTHING",
        )
        .bind(&v.id)
        .bind(workspace.to_string())
        .bind(&placed.row.id)
        .bind(&v.node)
        .bind(v.driver.as_str())
        .bind(i32::try_from(v.size_gib.clamp(1, 16_384)).unwrap_or(1))
        .bind(v.encrypted)
        .bind(i32::try_from(v.key_version).unwrap_or(0))
        .bind(&v.external_name)
        .execute(&mut *tx)
        .await
        .map_err(storage)?;
        // The level it last reached, the row held until this pass's is written.
        let Some(before): Option<i16> = sqlx::query_scalar(
            "SELECT usage_level FROM p_volumes.volumes              WHERE resource_id = $1 AND workspace_id = $2 FOR UPDATE",
        )
        .bind(&v.id)
        .bind(workspace.to_string())
        .fetch_optional(&mut *tx)
        .await
        .map_err(storage)?
        else {
            return Ok(false);
        };
        sqlx::query(
            "UPDATE p_volumes.volumes SET used_bytes = $2, used_inodes = $3, used_at = now(), \
                 usage_level = $4, target_id = COALESCE(target_id, $5), updated_at = now() \
             WHERE resource_id = $1",
        )
        .bind(&v.id)
        .bind(i64::try_from(used).unwrap_or(i64::MAX))
        .bind(info.used_inodes.and_then(|n| i64::try_from(n).ok()))
        .bind(now)
        .bind(&placed.row.id)
        .execute(&mut *tx)
        .await
        .map_err(storage)?;
        if let Some(kind) = crossing(before, now) {
            let data = json!({
                "id": v.id,
                "name": placed.resource.name,
                "used_bytes": used,
                "size_bytes": size,
                "percent": used.saturating_mul(100) / size.max(1),
            });
            OutboxWriter::append(
                &mut tx,
                &PendingEvent::new(format!("volumes:{workspace}"), kind, data),
            )
            .await
            .map_err(OneError::from)?;
        }
        tx.commit().await.map_err(storage)?;
        Ok(true)
    }
}

#[async_trait]
impl JobHandler for Usage {
    fn kind(&self) -> &'static str {
        USAGE_JOB
    }

    async fn run(&self, _payload: serde_json::Value) -> JobOutcome {
        match self.pass().await {
            Ok(_) => JobOutcome::Done,
            Err(e) => e.into(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn levels_are_read_from_the_share_used() {
        assert_eq!(level(0, 100), 0);
        assert_eq!(level(79, 100), 0);
        assert_eq!(level(80, 100), HIGH);
        assert_eq!(level(94, 100), HIGH);
        assert_eq!(level(95, 100), FULL);
        assert_eq!(level(150, 100), FULL);
        assert_eq!(level(5, 0), 0, "a size not known is no share");
    }

    /// Decision 10: each crossing is told once, rising only; straight to full tells full.
    #[test]
    fn a_crossing_is_told_once_and_rising_only() {
        assert_eq!(crossing(0, HIGH), Some("volume.usage_high"));
        assert_eq!(crossing(HIGH, FULL), Some("volume.full"));
        assert_eq!(crossing(0, FULL), Some("volume.full"));
        assert_eq!(crossing(HIGH, HIGH), None);
        assert_eq!(crossing(FULL, HIGH), None);
        assert_eq!(crossing(FULL, 0), None);
    }
}
