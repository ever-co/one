//! The `destroy` preconditions of provisioning spec §3.2 that need no state, shared by the provisioner
//! (which also asks the export gate whether the named export is verified) and every backend (defence in
//! depth: a backend refuses a destroy the rules forbid even if a caller bug reached it).

use std::collections::BTreeSet;

use crate::{DestroyReason, DestroyRequest, ProvisionError, ProvisionResult};

/// Whether this reason destroys a machine that held a client workspace, so a verified export must
/// exist first (export before destroy; PS A12, §3.2).
#[must_use]
pub const fn needs_export(reason: DestroyReason) -> bool {
    matches!(
        reason,
        DestroyReason::Hibernate
            | DestroyReason::Offboarding
            | DestroyReason::Trial
            | DestroyReason::Incident
    )
}

/// How many distinct approval references a destroy needs in `env` (PS §3.2): none in dev/stage and for
/// machines that never held a workspace; two for the archive destroys of prod; one otherwise.
#[must_use]
pub const fn approvals_needed(reason: DestroyReason, env: &str) -> usize {
    if !is_prod(env) {
        return 0;
    }
    match reason {
        DestroyReason::ProvisionFailed
        | DestroyReason::EvalRunner
        | DestroyReason::UpgradeOldMachine
        | DestroyReason::Hibernate => 0,
        DestroyReason::Offboarding | DestroyReason::Trial | DestroyReason::Incident => 2,
        DestroyReason::Wipe => 1,
    }
}

/// Anything that is not exactly `dev` or `stage` gets prod's rule (fail closed).
const fn is_prod(env: &str) -> bool {
    !matches!(env.as_bytes(), b"dev" | b"stage")
}

/// PS §3.2: refuses a destroy without the export its reason needs, or with too few distinct approvals.
///
/// # Errors
/// [`ProvisionError::Protected`] with `export_not_verified` or `second_approval_required`.
pub fn destroy_preconditions(req: &DestroyRequest, env: &str) -> ProvisionResult<()> {
    if needs_export(req.reason) && req.export_ref.as_deref().is_none_or(str::is_empty) {
        return Err(ProvisionError::protected(
            "export_not_verified",
            "this destroy needs a verified workspace export first (export before destroy, PS §3.2)",
        ));
    }
    let distinct: BTreeSet<&str> = req
        .approval_ids
        .iter()
        .map(|a| a.trim())
        .filter(|a| !a.is_empty())
        .collect();
    let needed = approvals_needed(req.reason, env);
    if distinct.len() < needed {
        return Err(ProvisionError::protected(
            "second_approval_required",
            &format!(
                "this destroy needs {needed} distinct approval_refs in {env}, it has {}",
                distinct.len()
            ),
        ));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::{approvals_needed, destroy_preconditions};
    use crate::{DestroyReason, DestroyRequest, DestroyTarget, ProviderKind};

    fn req(reason: DestroyReason, export: Option<&str>, approvals: &[&str]) -> DestroyRequest {
        DestroyRequest {
            target: DestroyTarget::Machine(crate::MachineRef {
                provider: ProviderKind::Hetzner,
                provider_id: "1".into(),
                machine_id: "mch_1".into(),
            }),
            reason,
            approval_ids: approvals.iter().map(|s| (*s).to_owned()).collect(),
            export_ref: export.map(str::to_owned),
        }
    }

    #[test]
    fn archive_destroys_need_an_export_everywhere() {
        for reason in [
            DestroyReason::Hibernate,
            DestroyReason::Offboarding,
            DestroyReason::Trial,
            DestroyReason::Incident,
        ] {
            let e = destroy_preconditions(&req(reason, None, &["a", "b"]), "dev").unwrap_err();
            assert_eq!(
                e.protected_reason(),
                Some("export_not_verified"),
                "{reason:?}"
            );
        }
        for reason in [DestroyReason::ProvisionFailed, DestroyReason::EvalRunner] {
            assert!(destroy_preconditions(&req(reason, None, &[]), "prod").is_ok());
        }
    }

    #[test]
    fn prod_archive_destroys_need_two_distinct_approvals() {
        let one = req(
            DestroyReason::Offboarding,
            Some("exp_1"),
            &["apr-1", "apr-1", " "],
        );
        let e = destroy_preconditions(&one, "prod").unwrap_err();
        assert_eq!(e.protected_reason(), Some("second_approval_required"));
        assert!(destroy_preconditions(&one, "stage").is_ok());
        let two = req(
            DestroyReason::Offboarding,
            Some("exp_1"),
            &["apr-1", "apr-2"],
        );
        assert!(destroy_preconditions(&two, "prod").is_ok());
        assert_eq!(approvals_needed(DestroyReason::Wipe, "prod"), 1);
        assert_eq!(approvals_needed(DestroyReason::Hibernate, "prod"), 0);
        assert_eq!(
            approvals_needed(DestroyReason::Offboarding, "production"),
            2,
            "unknown envs fail closed"
        );
        assert_eq!(approvals_needed(DestroyReason::Offboarding, ""), 2);
    }
}
