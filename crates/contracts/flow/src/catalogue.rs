//! Which plugin is expected to register each planned kind (spec 082 decisions 4 and 5, plan
//! §14), so a document that uses a kind nobody registered says which plugin it needs ("needs
//! plugin backups") instead of only "unknown".
//!
//! This is a list of names, not behaviour: `flows` runs a kind only through its registration, and
//! a registration's own `owner` wins over this list. A kind outside the list is reported as
//! unknown, with no owner.

/// One planned kind: its id, the plugin expected to register it, and the spec that plans it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Planned {
    /// The kind id.
    pub id: &'static str,
    /// The plugin expected to register it.
    pub owner: &'static str,
    /// The spec (H-number) that plans it.
    pub spec: &'static str,
}

const fn planned(id: &'static str, owner: &'static str, spec: &'static str) -> Planned {
    Planned { id, owner, spec }
}

/// The step kinds the program plans (`snake_case` ids, plan D2).
pub const STEPS: &[Planned] = &[
    planned("deploy", "deployments", "H10"),
    planned("rollback", "deployments", "H10"),
    planned("promote", "environments", "H49"),
    planned("copy_data", "environments", "H49"),
    planned("backup", "backups", "H15"),
    planned("restore", "backups", "H15"),
    planned("restart", "resources", "H05"),
    planned("start", "resources", "H05"),
    planned("stop", "resources", "H05"),
    planned("reload", "resources", "H05"),
    planned("run_command", "terminal", "H18"),
    planned("check", "flow-steps-core", "H61"),
    planned("wait", "flow-steps-core", "H61"),
    planned("notify", "flow-steps-core", "H61"),
    planned("http_request", "flow-steps-core", "H61"),
    planned("if", "flows", "H61"),
    planned("run_workflow", "flows", "H61"),
    planned("approve", "flows", "H61"),
    planned("ask_operator", "operator", "H52"),
    planned("agent_task", "operator", "H52"),
    planned("install_updates", "maintenance", "H64"),
    planned("reboot", "maintenance", "H64"),
    planned("enter_maintenance", "maintenance", "H64"),
];

/// The trigger kinds the program plans.
pub const TRIGGERS: &[Planned] = &[
    planned("push", "sources", "H08"),
    planned("tag", "sources", "H08"),
    planned("schedule", "flows", "H61"),
    planned("manual", "flows", "H61"),
    planned("webhook", "flows", "H61"),
    planned("deployment.finished", "deployments", "H10"),
    planned("service.down", "observability", "H16"),
    planned("service.crash_loop", "observability", "H16"),
    planned("monitor.down", "observability", "H16"),
    planned("monitor.up", "observability", "H16"),
    planned("node.disk_full", "observability", "H16"),
    planned("node.offline", "compute", "H04"),
    planned("backup.failed", "backups", "H15"),
    planned("discovery.item.found", "discovery", "H59"),
    planned("discovery.item.gone", "discovery", "H59"),
    planned("certificate.expiring", "discovery", "H59"),
    planned("fake.event", "flow-steps-fake", "H61"),
    planned("updates.security_pending", "maintenance", "H64"),
    planned("reboot.required", "maintenance", "H64"),
];

/// The planned step kind `id`.
#[must_use]
pub fn step(id: &str) -> Option<Planned> {
    STEPS.iter().find(|p| p.id == id).copied()
}

/// The planned trigger kind `id`.
#[must_use]
pub fn trigger(id: &str) -> Option<Planned> {
    TRIGGERS.iter().find(|p| p.id == id).copied()
}

#[cfg(test)]
mod tests {
    use super::{STEPS, TRIGGERS};
    use crate::step::valid_id;
    use crate::trigger::valid_trigger_id;

    #[test]
    fn planned_ids_are_well_formed_and_unique() {
        for (i, p) in STEPS.iter().enumerate() {
            assert!(valid_id(p.id), "{}", p.id);
            assert!(STEPS[i + 1..].iter().all(|q| q.id != p.id), "{}", p.id);
        }
        for (i, p) in TRIGGERS.iter().enumerate() {
            assert!(valid_trigger_id(p.id), "{}", p.id);
            assert!(TRIGGERS[i + 1..].iter().all(|q| q.id != p.id), "{}", p.id);
        }
        assert_eq!(super::step("backup").unwrap().owner, "backups");
        assert!(super::step("teleport").is_none());
    }
}
