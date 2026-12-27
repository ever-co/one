//! The backups-first gate's answer (decision 22): the [`Prover`] the plugin installs in
//! [`ever_one_backup_api::BackupProofs`].
//!
//! A subject is proven when the catalogue holds a counted backup (`verified` or
//! `restore-verified`) taken within `max_age` **and** a restore of the subject proven within
//! [`RESTORE_WINDOW`]; a backup encrypted for the customer alone (`customer` key mode) cannot be
//! test-restored by One, so its integrity suffices and the proof says so. A database with a
//! point-in-time archive is proven by the archive instead, when H29 reports it healthy with a
//! base backup within [`BASE_BACKUP_WINDOW`]. Otherwise the answer names what is missing.

use std::time::Duration;

use async_trait::async_trait;
use ever_one_backup_api::{
    PhysicalProof, PhysicalProofs, Proof, ProofLevel, ProofSubject, Proven, Prover,
};
use ever_one_core::OneError;
use sqlx::PgPool;

/// How recent a proven restore must be (decision 22: 8 days).
pub const RESTORE_WINDOW: Duration = Duration::from_hours(8 * 24);

/// How recent a point-in-time archive's base backup must be (decision 22: 26 h).
pub const BASE_BACKUP_WINDOW: Duration = Duration::from_hours(26);

/// The newest counted backup of a subject, as the catalogue holds it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Counted {
    /// `bk_…`.
    pub id: String,
    /// When it was taken (Unix seconds).
    pub taken_at: i64,
    /// Its key's mode (`ever`, `dual`, `customer`).
    pub key_mode: String,
}

fn secs(d: Duration) -> i64 {
    i64::try_from(d.as_secs()).unwrap_or(i64::MAX)
}

/// The gate's decision from what the catalogue and H29 hold at `now` (Unix seconds).
#[must_use]
pub fn decide(
    now: i64,
    max_age: Duration,
    newest: Option<&Counted>,
    restore_verified_at: Option<i64>,
    physical: Option<&PhysicalProof>,
) -> Proven {
    if let Some(p) = physical
        && p.healthy
        && now - p.base_backup_at <= secs(BASE_BACKUP_WINDOW)
    {
        return Proven::Proof(Proof {
            backup_id: p.archive.clone(),
            taken_at: p.base_backup_at,
            restore_verified_at,
            level: ProofLevel::Physical,
        });
    }
    let Some(newest) = newest else {
        return Proven::NeedsBackup {
            reason: "no verified backup of it yet".into(),
        };
    };
    if now - newest.taken_at > secs(max_age) {
        return Proven::NeedsBackup {
            reason: format!(
                "its newest verified backup ({}) is older than {} h",
                newest.id,
                max_age.as_secs() / 3600
            ),
        };
    }
    if newest.key_mode == "customer" {
        return Proven::Proof(Proof {
            backup_id: newest.id.clone(),
            taken_at: newest.taken_at,
            restore_verified_at,
            level: ProofLevel::Integrity,
        });
    }
    match restore_verified_at {
        Some(at) if now - at <= secs(RESTORE_WINDOW) => Proven::Proof(Proof {
            backup_id: newest.id.clone(),
            taken_at: newest.taken_at,
            restore_verified_at: Some(at),
            level: ProofLevel::Restore,
        }),
        _ => Proven::NeedsBackup {
            reason: "no restore of it was proven in the last 8 days".into(),
        },
    }
}

/// The catalogue's prover.
pub struct CatalogProver {
    pub(crate) pool: PgPool,
    pub(crate) physical: PhysicalProofs,
}

#[async_trait]
impl Prover for CatalogProver {
    async fn prove(&self, subject: &ProofSubject, max_age: Duration) -> Result<Proven, OneError> {
        let workspace = subject.workspace.map(|w| w.to_string());
        let newest: Option<(String, i64, Option<String>)> = sqlx::query_as(
            "SELECT b.id, extract(epoch FROM b.started_at)::bigint, k.mode
               FROM p_backups.backups b
               LEFT JOIN p_backups.keys k ON k.id = b.key_id
              WHERE b.subject_kind = $1 AND b.subject_id = $2
                AND b.workspace_id IS NOT DISTINCT FROM $3
                AND b.status IN ('verified', 'restore-verified') AND b.deleted_at IS NULL
              ORDER BY b.started_at DESC LIMIT 1",
        )
        .bind(&subject.kind)
        .bind(&subject.id)
        .bind(&workspace)
        .fetch_optional(&self.pool)
        .await
        .map_err(OneError::internal)?;
        let restore_verified_at: Option<i64> = sqlx::query_scalar(
            "SELECT extract(epoch FROM max(restore_verified_at))::bigint FROM p_backups.backups
              WHERE subject_kind = $1 AND subject_id = $2
                AND workspace_id IS NOT DISTINCT FROM $3 AND status = 'restore-verified'",
        )
        .bind(&subject.kind)
        .bind(&subject.id)
        .bind(&workspace)
        .fetch_one(&self.pool)
        .await
        .map_err(OneError::internal)?;
        let physical = self.physical.physical(subject).await?;
        let newest = newest.map(|(id, taken_at, mode)| Counted {
            id,
            taken_at,
            key_mode: mode.unwrap_or_else(|| "ever".to_owned()),
        });
        Ok(decide(
            time::OffsetDateTime::now_utc().unix_timestamp(),
            max_age,
            newest.as_ref(),
            restore_verified_at,
            physical.as_ref(),
        ))
    }
}
