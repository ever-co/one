use std::time::Duration;

use ever_one_backup_api::{PhysicalProof, ProofLevel, Proven};

use crate::keys::recipients;
use crate::proofs::{Counted, decide};

const NOW: i64 = 1_800_000_000;
const HOUR: i64 = 3600;

fn counted(age_h: i64, mode: &str) -> Counted {
    Counted {
        id: "bk_1".into(),
        taken_at: NOW - age_h * HOUR,
        key_mode: mode.into(),
    }
}

fn needs(p: &Proven) -> bool {
    matches!(p, Proven::NeedsBackup { .. })
}

/// Decision 22: a counted backup within `max_age` and a restore proven within 8 days is a proof;
/// either missing is not (each control flips one fact).
#[test]
fn a_proof_needs_a_recent_backup_and_a_recent_proven_restore() {
    let day = Duration::from_hours(24);
    let proven = decide(
        NOW,
        day,
        Some(&counted(3, "ever")),
        Some(NOW - 2 * 24 * HOUR),
        None,
    );
    let Proven::Proof(proof) = proven else {
        panic!("{proven:?}")
    };
    assert_eq!(
        (proof.backup_id.as_str(), proof.level),
        ("bk_1", ProofLevel::Restore)
    );
    assert!(needs(&decide(NOW, day, None, Some(NOW), None)), "no backup");
    assert!(
        needs(&decide(
            NOW,
            day,
            Some(&counted(25, "ever")),
            Some(NOW),
            None
        )),
        "a backup older than max_age"
    );
    assert!(
        needs(&decide(NOW, day, Some(&counted(3, "ever")), None, None)),
        "no proven restore"
    );
    assert!(
        needs(&decide(
            NOW,
            day,
            Some(&counted(3, "dual")),
            Some(NOW - 9 * 24 * HOUR),
            None
        )),
        "a proven restore older than 8 days"
    );
}

/// A `customer` key's backup cannot be test-restored by One: its integrity suffices, and the
/// proof says so.
#[test]
fn a_customer_keys_backup_proves_integrity_only() {
    let p = decide(
        NOW,
        Duration::from_hours(24),
        Some(&counted(1, "customer")),
        None,
        None,
    );
    let Proven::Proof(proof) = p else {
        panic!("{p:?}")
    };
    assert_eq!(proof.level, ProofLevel::Integrity);
}

/// A healthy point-in-time archive with a base backup within 26 h proves a database without a
/// logical backup; an unhealthy or stale one does not.
#[test]
fn a_healthy_archive_with_a_recent_base_backup_is_a_physical_proof() {
    let archive = |healthy, age_h: i64| PhysicalProof {
        archive: "pitr-main".into(),
        base_backup_at: NOW - age_h * HOUR,
        healthy,
    };
    let day = Duration::from_hours(24);
    let Proven::Proof(proof) = decide(NOW, day, None, None, Some(&archive(true, 20))) else {
        panic!("a healthy archive proves")
    };
    assert_eq!(proof.level, ProofLevel::Physical);
    assert!(needs(&decide(
        NOW,
        day,
        None,
        None,
        Some(&archive(false, 1))
    )));
    assert!(needs(&decide(
        NOW,
        day,
        None,
        None,
        Some(&archive(true, 27))
    )));
}

/// Decision 16's modes: `ever` is One's recipient alone, `dual` adds the customer's, `customer`
/// is the customer's alone; a mode missing the customer's recipient, or given a bad one, is
/// refused.
#[test]
fn key_modes_take_the_recipients_they_need() {
    let ones = ever_one_workspace_export::generate().recipient;
    let theirs = ever_one_workspace_export::generate().recipient;
    assert_eq!(
        recipients("ever", Some(&ones), None).unwrap(),
        std::slice::from_ref(&ones)
    );
    assert_eq!(
        recipients("dual", Some(&ones), Some(&theirs)).unwrap(),
        [ones.clone(), theirs.clone()]
    );
    assert_eq!(
        recipients("customer", None, Some(&theirs)).unwrap(),
        std::slice::from_ref(&theirs)
    );
    assert!(recipients("dual", Some(&ones), None).is_err());
    assert!(recipients("customer", None, None).is_err());
    assert!(recipients("ever", Some(&ones), Some(&theirs)).is_err());
    assert!(recipients("dual", Some(&ones), Some("not-a-recipient")).is_err());
    assert!(recipients("other", Some(&ones), None).is_err());
}
