//! The snapshot expiry pass (decision 25): every hour, what
//! [`Snapshots::due`](crate::snapshots::Snapshots::due) hands over (automatic snapshots past
//! their 30 days, those set aside to make room, those whose taking never finished) is deleted
//! through its volume's target and forgotten.
//!
//! A snapshot whose target cannot be reached, or whose volume is not placed any more, stays
//! `deleting` (it no longer counts against the volume's ten) and is tried again on the next pass;
//! a destroyed volume's snapshots go with it (decision 33).

use async_trait::async_trait;
use ever_one_core::OneError;
use ever_one_plugin_api::{JobHandler, JobOutcome};

use crate::placed::{Lookup, Through};
use crate::snapshots::{SnapshotTarget as _, Snapshots};

/// The job's kind.
pub const EXPIRE_JOB: &str = "volumes.snapshots.expire";

/// How often the pass runs.
pub const EVERY: std::time::Duration = std::time::Duration::from_hours(1);

/// The pass.
pub(crate) struct Expire {
    pub(crate) lookup: Lookup,
    pub(crate) snapshots: Snapshots,
}

impl Expire {
    /// One pass; how many snapshots it deleted.
    ///
    /// # Errors
    /// Storage failures.
    pub(crate) async fn pass(&self) -> Result<usize, OneError> {
        let mut deleted = 0;
        for row in self.snapshots.due().await? {
            let Ok(placed) = self.lookup.placed(None, &row.volume_id).await else {
                continue;
            };
            if Through::new(&placed).delete(&row.snapshot).await.is_ok() {
                self.snapshots.forget(&row.snapshot.id).await?;
                deleted += 1;
            }
        }
        Ok(deleted)
    }
}

#[async_trait]
impl JobHandler for Expire {
    fn kind(&self) -> &'static str {
        EXPIRE_JOB
    }

    async fn run(&self, _payload: serde_json::Value) -> JobOutcome {
        match self.pass().await {
            Ok(_) => JobOutcome::Done,
            Err(e) => e.into(),
        }
    }
}
