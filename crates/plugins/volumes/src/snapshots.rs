//! Snapshots of a volume (spec 034 / H13 decision 25).
//!
//! A snapshot is taken through the volume's target ([`SnapshotTarget`]: the node's copy by
//! reference, a CSI snapshot, an archive) and recorded in `p_volumes.snapshots`, kept to decision
//! 25's limits: at most [`MAX_PER_VOLUME`] per volume; an automatic one (before a grow, a restore,
//! a move, a reset or a release that touches a consumer's mounts) expires after
//! [`AUTOMATIC_DAYS`] days, a manual one stays until it is deleted; a new one over the limit makes
//! room by deleting the oldest automatic one, and a full set of manual ones refuses it.
//!
//! The limit holds when several snapshots are asked for at once: a short transaction locks the
//! volume's row, counts, sets aside the snapshot that makes room, and reserves the new one's row
//! (`creating`); the target's work happens after it, outside any transaction, and fills the row
//! in (`available`) or removes it. The snapshot set aside goes only once the new one is taken: a
//! refused snapshot puts it back. One set aside is `deleting` until its target has deleted it;
//! [`Snapshots::due`] hands those (and the expired ones) to whoever retries.

use async_trait::async_trait;
use ever_one_core::{OneError, WorkspaceId};
use ever_one_deploy_api::volume_target::{
    Consistency, Snapshot, SnapshotKind, SnapshotLocation, SnapshotReason, SnapshotSpec, VolumeRef,
};
use sqlx::PgPool;

/// At most this many snapshots per volume (decision 25).
pub const MAX_PER_VOLUME: i64 = 10;

/// An automatic snapshot's life, in days (decision 25).
pub const AUTOMATIC_DAYS: i32 = 30;

/// The volume's target, as a snapshot needs it: take one, delete one.
#[async_trait]
pub trait SnapshotTarget: Send + Sync {
    /// Takes the snapshot `spec` asks for.
    ///
    /// # Errors
    /// The target's refusal or failure, in words.
    async fn snapshot(&self, spec: &SnapshotSpec) -> Result<Snapshot, String>;

    /// Deletes `snapshot`; one already gone is a success.
    ///
    /// # Errors
    /// The target's failure, in words.
    async fn delete(&self, snapshot: &Snapshot) -> Result<(), String>;
}

/// A snapshot as One records it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SnapshotRow {
    /// Its volume (the `volume` resource, `res_…`).
    pub volume_id: String,
    /// The snapshot.
    pub snapshot: Snapshot,
    /// Why it was taken.
    pub reason: SnapshotReason,
    /// Asked for by a person (kept until deleted), not by an operation.
    pub manual: bool,
    /// `creating`, `available` or `deleting`.
    pub state: String,
}

/// `p_volumes.snapshots`.
#[derive(Clone)]
pub struct Snapshots {
    pool: PgPool,
    /// A snapshot never set aside to make room (the one a restore reads).
    spare: Option<String>,
}

/// A new snapshot's id: `snap_` and a lowercase ULID (what the node's paths accept).
#[must_use]
pub fn new_id() -> String {
    format!("snap_{}", ulid::Ulid::new().to_string().to_lowercase())
}

/// What a reservation found.
enum Reservation {
    /// A new snapshot's row, with the one set aside to make room.
    New(Option<SnapshotRow>),
    /// The snapshot is being taken already: ask the target again.
    Again,
    /// The snapshot is taken.
    Taken(Box<SnapshotRow>),
}

fn storage(e: impl std::fmt::Display) -> OneError {
    OneError::internal(format!("volume snapshots: {e}"))
}

/// The database's word for `value` (its serde name).
fn word<T: serde::Serialize>(value: T) -> String {
    serde_json::to_value(value)
        .ok()
        .and_then(|v| v.as_str().map(str::to_owned))
        .unwrap_or_default()
}

fn parse<T: serde::de::DeserializeOwned>(word: &str) -> Result<T, OneError> {
    serde_json::from_value(serde_json::Value::String(word.to_owned())).map_err(storage)
}

type Row = (
    String,
    String,
    String,
    String,
    String,
    Option<i64>,
    String,
    String,
    bool,
    String,
    Option<i32>,
);

/// A snapshot's columns, as [`Row`] reads them (a macro, so every query stays a literal).
macro_rules! columns {
    () => {
        "id, volume_id, kind, location, location_ref, size_bytes, consistency, reason, manual, \
         state, key_version"
    };
    (s) => {
        "s.id, s.volume_id, s.kind, s.location, s.location_ref, s.size_bytes, s.consistency, \
         s.reason, s.manual, s.state, s.key_version"
    };
}

fn row_of(r: Row) -> Result<SnapshotRow, OneError> {
    let (id, volume_id, kind, location, location_ref, size, consistency, reason, manual, state, kv) =
        r;
    Ok(SnapshotRow {
        volume_id,
        snapshot: Snapshot {
            id,
            kind: parse(&kind)?,
            location: parse(&location)?,
            location_ref,
            size_bytes: size.and_then(|s| u64::try_from(s).ok()),
            consistency: parse(&consistency)?,
            key_version: kv.and_then(|v| u32::try_from(v).ok()),
        },
        reason: parse(&reason)?,
        manual,
        state,
    })
}

impl Snapshots {
    /// The snapshots in `pool`'s `p_volumes`.
    #[must_use]
    pub const fn new(pool: PgPool) -> Self {
        Self { pool, spare: None }
    }

    /// These snapshots, taking new ones without ever setting `id` aside to make room: the
    /// snapshot a restore reads stays while the snapshot before the restore is taken.
    #[must_use]
    pub fn sparing(&self, id: &str) -> Self {
        Self {
            pool: self.pool.clone(),
            spare: Some(id.to_owned()),
        }
    }

    /// Takes a snapshot of `volume` (of `workspace`) for `reason` through `target`, as `kind` at
    /// `location` (what the target holds), and records it. Over the limit it first deletes the
    /// oldest automatic snapshot; with only manual ones it refuses.
    ///
    /// # Errors
    /// The volume is another workspace's (`not_found`); a full set of manual snapshots
    /// (`conflict`); the target's refusal or failure (`conflict`, the reservation undone);
    /// storage failures.
    #[expect(
        clippy::too_many_arguments,
        reason = "one snapshot's whole ask: whose, of what, why, how, by whom, and where it goes"
    )]
    pub async fn take(
        &self,
        workspace: WorkspaceId,
        volume: &VolumeRef,
        reason: SnapshotReason,
        consistency: Consistency,
        by: Option<&str>,
        (kind, location): (SnapshotKind, SnapshotLocation),
        target: &dyn SnapshotTarget,
    ) -> Result<SnapshotRow, OneError> {
        self.take_as(
            &new_id(),
            workspace,
            volume,
            reason,
            consistency,
            by,
            (kind, location),
            target,
        )
        .await
    }

    /// [`Snapshots::take`] under the id `id` (a program's, made when it was asked for), so a
    /// step run again takes it once: a snapshot of that id already taken is answered as it is,
    /// one still being taken is asked of the target again (which answers one it took under the
    /// same id), and the limits are not counted twice.
    ///
    /// # Errors
    /// As [`Snapshots::take`]; a snapshot of that id being deleted (`conflict`).
    #[expect(
        clippy::too_many_arguments,
        reason = "one snapshot's whole ask, under its id: whose, of what, why, how, by whom, where"
    )]
    pub async fn take_as(
        &self,
        id: &str,
        workspace: WorkspaceId,
        volume: &VolumeRef,
        reason: SnapshotReason,
        consistency: Consistency,
        by: Option<&str>,
        (kind, location): (SnapshotKind, SnapshotLocation),
        target: &dyn SnapshotTarget,
    ) -> Result<SnapshotRow, OneError> {
        let manual = reason == SnapshotReason::Manual;
        let id = id.to_owned();
        let evicted = match self
            .reserve(
                workspace,
                volume,
                &id,
                reason,
                consistency,
                by,
                (kind, location),
            )
            .await?
        {
            Reservation::Taken(row) => return Ok(*row),
            Reservation::Again => None,
            Reservation::New(evicted) => evicted,
        };
        let spec = SnapshotSpec {
            id: id.clone(),
            consistency,
            reason,
        };
        let taken = match target.snapshot(&spec).await {
            Ok(taken) => taken,
            Err(why) => {
                // Nothing was taken, so nothing makes room: the snapshot set aside stays.
                self.forget(&id).await?;
                if let Some(old) = &evicted {
                    self.keep(&old.snapshot.id).await?;
                }
                return Err(OneError::Conflict(format!(
                    "volume-snapshot: `{}` was not snapshotted: {why}",
                    volume.id
                )));
            }
        };
        // An automatic snapshot's 30 days run from when it was taken, not from its reservation.
        sqlx::query(
            "UPDATE p_volumes.snapshots SET kind = $2, location = $3, location_ref = $4, \
                 size_bytes = $5, consistency = $6, key_version = $7, state = 'available', \
                 expires_at = CASE WHEN manual THEN NULL \
                                   ELSE now() + make_interval(days => $8) END \
             WHERE id = $1",
        )
        .bind(&id)
        .bind(word(taken.kind))
        .bind(word(taken.location))
        .bind(&taken.location_ref)
        .bind(taken.size_bytes.and_then(|s| i64::try_from(s).ok()))
        .bind(word(taken.consistency))
        .bind(taken.key_version.and_then(|v| i32::try_from(v).ok()))
        .bind(AUTOMATIC_DAYS)
        .execute(&self.pool)
        .await
        .map_err(storage)?;
        // Taken: the snapshot set aside goes now, or stays `deleting` for the next pass.
        if let Some(old) = evicted
            && target.delete(&old.snapshot).await.is_ok()
        {
            self.forget(&old.snapshot.id).await?;
        }
        Ok(SnapshotRow {
            volume_id: volume.id.clone(),
            snapshot: Snapshot { id, ..taken },
            reason,
            manual,
            state: "available".to_owned(),
        })
    }

    /// The transaction of [`Snapshots::take`]: the volume's row made if it is missing and locked,
    /// the room made (the oldest automatic snapshot set aside, `deleting`), the new snapshot's row
    /// reserved (`creating`), with the snapshot set aside, if any. A snapshot of `id` the volume
    /// holds already is answered instead.
    #[expect(
        clippy::too_many_arguments,
        reason = "the reservation of one snapshot's whole ask"
    )]
    async fn reserve(
        &self,
        workspace: WorkspaceId,
        volume: &VolumeRef,
        id: &str,
        reason: SnapshotReason,
        consistency: Consistency,
        by: Option<&str>,
        (kind, location): (SnapshotKind, SnapshotLocation),
    ) -> Result<Reservation, OneError> {
        let workspace = workspace.to_string();
        let mut tx = self.pool.begin().await.map_err(storage)?;
        sqlx::query(
            "INSERT INTO p_volumes.volumes \
                 (resource_id, workspace_id, driver, size_gib, encrypted, key_version, \
                  external_name) \
             VALUES ($1, $2, $3, $4, $5, $6, $7) ON CONFLICT (resource_id) DO NOTHING",
        )
        .bind(&volume.id)
        .bind(&workspace)
        .bind(volume.driver.as_str())
        .bind(i32::try_from(volume.size_gib.clamp(1, 16_384)).unwrap_or(1))
        .bind(volume.encrypted)
        .bind(i32::try_from(volume.key_version).unwrap_or(0))
        .bind(&volume.external_name)
        .execute(&mut *tx)
        .await
        .map_err(storage)?;
        let owner: Option<String> = sqlx::query_scalar(
            "SELECT workspace_id FROM p_volumes.volumes WHERE resource_id = $1 FOR UPDATE",
        )
        .bind(&volume.id)
        .fetch_optional(&mut *tx)
        .await
        .map_err(storage)?;
        if owner.as_deref() != Some(workspace.as_str()) {
            return Err(OneError::not_found("volume"));
        }
        // Asked again (a program's step run twice): as far as it went.
        if let Some(row) = reserved(&mut tx, id, &volume.id).await? {
            tx.commit().await.map_err(storage)?;
            return match row.state.as_str() {
                "available" => Ok(Reservation::Taken(Box::new(row))),
                "creating" => Ok(Reservation::Again),
                _ => Err(OneError::Conflict(format!(
                    "volume-snapshot: `{id}` is being deleted"
                ))),
            };
        }
        let held: Vec<Row> = sqlx::query_as(concat!(
            "SELECT ",
            columns!(),
            " FROM p_volumes.snapshots \
             WHERE volume_id = $1 AND state <> 'deleting' ORDER BY created_at, id"
        ))
        .bind(&volume.id)
        .fetch_all(&mut *tx)
        .await
        .map_err(storage)?;
        let mut evicted = None;
        if i64::try_from(held.len()).unwrap_or(i64::MAX) >= MAX_PER_VOLUME {
            let rows = held
                .into_iter()
                .map(row_of)
                .collect::<Result<Vec<_>, _>>()?;
            let spare = self.spare.as_deref();
            let Some(oldest) = rows.into_iter().find(|r| {
                !r.manual && r.state == "available" && Some(r.snapshot.id.as_str()) != spare
            }) else {
                let what = spare.map_or_else(
                    || "manual snapshots".to_owned(),
                    |s| format!("snapshots (manual ones and `{s}`, which the restore reads)"),
                );
                return Err(OneError::Conflict(format!(
                    "volume-snapshot: `{}` holds {MAX_PER_VOLUME} {what}: delete one before \
                     taking another",
                    volume.id
                )));
            };
            sqlx::query("UPDATE p_volumes.snapshots SET state = 'deleting' WHERE id = $1")
                .bind(&oldest.snapshot.id)
                .execute(&mut *tx)
                .await
                .map_err(storage)?;
            evicted = Some(oldest);
        }
        let manual = reason == SnapshotReason::Manual;
        sqlx::query(
            "INSERT INTO p_volumes.snapshots \
                 (id, volume_id, kind, location, location_ref, consistency, reason, manual, \
                  state, created_by) \
             VALUES ($1, $2, $3, $4, '', $5, $6, $7, 'creating', $8)",
        )
        .bind(id)
        .bind(&volume.id)
        .bind(word(kind))
        .bind(word(location))
        .bind(word(consistency))
        .bind(word(reason))
        .bind(manual)
        .bind(by)
        .execute(&mut *tx)
        .await
        .map_err(storage)?;
        tx.commit().await.map_err(storage)?;
        Ok(Reservation::New(evicted))
    }

    /// The snapshots of `volume_id` (of `workspace`), oldest first, those being taken and set
    /// aside included.
    ///
    /// # Errors
    /// Storage failures.
    pub async fn list(
        &self,
        workspace: WorkspaceId,
        volume_id: &str,
    ) -> Result<Vec<SnapshotRow>, OneError> {
        let rows: Vec<Row> = sqlx::query_as(concat!(
            "SELECT ",
            columns!(s),
            " FROM p_volumes.snapshots s \
             JOIN p_volumes.volumes v ON v.resource_id = s.volume_id \
             WHERE s.volume_id = $1 AND v.workspace_id = $2 ORDER BY s.created_at, s.id"
        ))
        .bind(volume_id)
        .bind(workspace.to_string())
        .fetch_all(&self.pool)
        .await
        .map_err(storage)?;
        rows.into_iter().map(row_of).collect()
    }

    /// Deletes the snapshot `id` of `volume_id` (of `workspace`) through `target`: set aside
    /// first, so it no longer counts, then forgotten once the target deleted it. `false` when
    /// there is no such snapshot.
    ///
    /// # Errors
    /// The target's failure (the snapshot stays `deleting` for the next pass); storage failures.
    pub async fn delete(
        &self,
        workspace: WorkspaceId,
        volume_id: &str,
        id: &str,
        target: &dyn SnapshotTarget,
    ) -> Result<bool, OneError> {
        let row: Option<Row> = sqlx::query_as(concat!(
            "UPDATE p_volumes.snapshots s SET state = 'deleting' \
             FROM p_volumes.volumes v \
             WHERE s.id = $1 AND s.volume_id = $2 AND v.resource_id = s.volume_id \
               AND v.workspace_id = $3 AND s.state <> 'creating' \
             RETURNING ",
            columns!(s)
        ))
        .bind(id)
        .bind(volume_id)
        .bind(workspace.to_string())
        .fetch_optional(&self.pool)
        .await
        .map_err(storage)?;
        let Some(row) = row else {
            return Ok(false);
        };
        let row = row_of(row)?;
        target.delete(&row.snapshot).await.map_err(|why| {
            OneError::Conflict(format!(
                "volume-snapshot: `{id}` was not deleted ({why}); it is deleted on the next pass"
            ))
        })?;
        self.forget(id).await?;
        Ok(true)
    }

    /// What a pass deletes through the targets (decision 25's expiry): every automatic snapshot
    /// past its life (set aside now), every one already set aside, and every one still being
    /// taken a day after it was reserved (One stopped between the reservation and the target's
    /// answer; whatever the target made of it goes, by its id). Each one the target deleted is
    /// then [`Snapshots::forget`]-ten.
    ///
    /// # Errors
    /// Storage failures.
    pub async fn due(&self) -> Result<Vec<SnapshotRow>, OneError> {
        let rows: Vec<Row> = sqlx::query_as(concat!(
            "UPDATE p_volumes.snapshots SET state = 'deleting' \
             WHERE state = 'deleting' \
                OR (state = 'available' AND NOT manual AND expires_at <= now()) \
                OR (state = 'creating' AND created_at <= now() - interval '1 day') \
             RETURNING ",
            columns!()
        ))
        .fetch_all(&self.pool)
        .await
        .map_err(storage)?;
        rows.into_iter().map(row_of).collect()
    }

    /// Puts back the snapshot `id` that was set aside to make room for one that was not taken.
    async fn keep(&self, id: &str) -> Result<(), OneError> {
        sqlx::query(
            "UPDATE p_volumes.snapshots SET state = 'available' WHERE id = $1 AND state = 'deleting'",
        )
        .bind(id)
        .execute(&self.pool)
        .await
        .map_err(storage)?;
        Ok(())
    }

    /// Forgets the snapshot `id`: its target deleted it (or never made it).
    ///
    /// # Errors
    /// Storage failures.
    pub async fn forget(&self, id: &str) -> Result<(), OneError> {
        sqlx::query("DELETE FROM p_volumes.snapshots WHERE id = $1")
            .bind(id)
            .execute(&self.pool)
            .await
            .map_err(storage)?;
        Ok(())
    }

    /// Keeps the snapshot `id` while a restore reads it: an automatic one lives at
    /// least `restore` longer (the restore's deadline), so no expiry pass deletes it under the
    /// restore. False when it is no longer available (an expiry pass set it aside first).
    ///
    /// # Errors
    /// Storage failures.
    pub async fn hold(
        tx: &mut sqlx::PgConnection,
        id: &str,
        restore: std::time::Duration,
    ) -> Result<bool, OneError> {
        let held = sqlx::query(
            "UPDATE p_volumes.snapshots \
             SET expires_at = CASE WHEN manual THEN expires_at \
                 ELSE GREATEST(expires_at, now() + make_interval(secs => $2)) END \
             WHERE id = $1 AND state = 'available'",
        )
        .bind(id)
        .bind(restore.as_secs_f64())
        .execute(&mut *tx)
        .await
        .map_err(storage)?;
        Ok(held.rows_affected() == 1)
    }
}

/// The snapshot `id` of the volume `volume_id`, if it is reserved already (a program's step run
/// twice).
async fn reserved(
    tx: &mut sqlx::PgConnection,
    id: &str,
    volume_id: &str,
) -> Result<Option<SnapshotRow>, OneError> {
    let row: Option<Row> = sqlx::query_as(concat!(
        "SELECT ",
        columns!(),
        " FROM p_volumes.snapshots WHERE id = $1 AND volume_id = $2"
    ))
    .bind(id)
    .bind(volume_id)
    .fetch_optional(tx)
    .await
    .map_err(storage)?;
    row.map(row_of).transpose()
}
