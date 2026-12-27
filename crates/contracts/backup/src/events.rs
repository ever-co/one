//! The backups events (decision 35; H17's `backups` category, H36's webhooks) and the only fields
//! they carry: never a secret, an object URL or a presigned link.

/// A backup reached `verified` (off by default).
pub const SUCCEEDED: &str = "backup.succeeded";
/// A backup run failed.
pub const FAILED: &str = "backup.failed";
/// `BackupMissing` was raised (a skipped occurrence among the causes).
pub const MISSING: &str = "backup.missing";
/// Integrity or restore verification failed (`level`).
pub const VERIFICATION_FAILED: &str = "backup.verification_failed";
/// A restore ended well.
pub const RESTORE_SUCCEEDED: &str = "restore.succeeded";
/// A restore failed.
pub const RESTORE_FAILED: &str = "restore.failed";
/// The audit found an object gone or resized.
pub const OBJECT_MISSING: &str = "backup.object_missing";
/// A destination's check failed.
pub const DESTINATION_UNHEALTHY: &str = "backup.destination_unhealthy";
/// A source's backups stay on its own node.
pub const NOT_OFFSITE: &str = "backup.not_offsite";
/// One's own backup failed (operators).
pub const INSTANCE_FAILED: &str = "backup.instance_failed";

/// Every event, in the order of decision 35.
pub const ALL: [&str; 10] = [
    SUCCEEDED,
    FAILED,
    MISSING,
    VERIFICATION_FAILED,
    RESTORE_SUCCEEDED,
    RESTORE_FAILED,
    OBJECT_MISSING,
    DESTINATION_UNHEALTHY,
    NOT_OFFSITE,
    INSTANCE_FAILED,
];

/// The fields an event may carry (A-H15-16 checks every emitted event against them).
pub const FIELDS: [&str; 7] = [
    "resource",
    "policy",
    "destination",
    "error_class",
    "backup_id",
    "level",
    "restore_id",
];

/// Whether `payload` carries only allow-listed fields.
#[must_use]
pub fn allowed(payload: &serde_json::Value) -> bool {
    payload
        .as_object()
        .is_some_and(|o| o.keys().all(|k| FIELDS.contains(&k.as_str())))
}
