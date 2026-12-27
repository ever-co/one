//! The `volume` resource kind (spec 034 / H13 decision 2).
//!
//! It replaces the `resources` plugin's provisional registration (which knew only a size) and
//! compiles a volume to a workload holding one named [`WorkloadVolume`], rolled out by H03 like
//! any resource: creating and growing a volume is desired state. Its other fields (`backup`,
//! `content`, `adopt`, `hooks`, `auto_grow`) stay in the spec for the programs that read them.

use ever_one_deploy_api::volume_target::VolumeAccess;
use ever_one_deploy_api::workload::{Encryption, IoLimits, Workload, WorkloadVolume};
use ever_one_resources_api::kinds::{CompileError, EnvCtx, KindRegistration, Resolver, Spec};
use ever_one_resources_api::schema::Problem;
use serde::Deserialize;

/// The kind's spec schema.
pub const SCHEMA: &str = include_str!("../schema/volume.schema.json");

/// The size of a volume that names none.
pub const DEFAULT_SIZE_GIB: u32 = 1;

/// The `volume` kind.
pub const VOLUME: KindRegistration =
    KindRegistration::new("volume", SCHEMA, compile).data_bearing();

/// `encrypted`: `false`, `true` or `"required"`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(untagged)]
enum Encrypted {
    Flag(bool),
    Word(Required),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
enum Required {
    Required,
}

#[derive(Debug, Clone, Copy, Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct AutoGrow {
    #[serde(default)]
    max_gib: u32,
}

/// The spec, as far as compiling reads it; the schema has already checked its shape.
#[derive(Debug, Default, Deserialize)]
struct VolumeSpec {
    #[serde(default)]
    size_gib: Option<u32>,
    #[serde(default)]
    size_mib: Option<u32>,
    #[serde(default)]
    class: Option<String>,
    #[serde(default)]
    access: Option<VolumeAccess>,
    #[serde(default)]
    per_replica: bool,
    #[serde(default)]
    encrypted: Option<Encrypted>,
    #[serde(default)]
    io_limits: Option<IoLimits>,
    #[serde(default)]
    auto_grow: Option<AutoGrow>,
}

impl VolumeSpec {
    /// The size in MiB: `size_gib`, else the legacy `size_mib` as given, else the default.
    fn size_mib(&self) -> u32 {
        match (self.size_gib, self.size_mib) {
            (Some(gib), _) => gib.saturating_mul(1024),
            (None, Some(mib)) => mib,
            (None, None) => DEFAULT_SIZE_GIB * 1024,
        }
    }

    /// The size in whole GiB, rounded up.
    fn size_gib(&self) -> u32 {
        self.size_mib().div_ceil(1024)
    }

    fn encryption(&self) -> Option<Encryption> {
        match self.encrypted {
            None | Some(Encrypted::Flag(false)) => None,
            Some(Encrypted::Flag(true)) => Some(Encryption::Wanted),
            Some(Encrypted::Word(Required::Required)) => Some(Encryption::Required),
        }
    }

    /// What the schema cannot say: rules between fields.
    fn problems(&self) -> Vec<Problem> {
        let mut out = Vec::new();
        if self.per_replica && self.access == Some(VolumeAccess::Shared) {
            out.push(Problem::new(
                "/per_replica",
                "a per-replica volume gives each replica its own volume, so it is not `shared`",
            ));
        }
        if let Some(grow) = self.auto_grow
            && grow.max_gib < self.size_gib()
        {
            out.push(Problem::new(
                "/auto_grow/max_gib",
                format!(
                    "auto_grow's ceiling ({} GiB) is below the volume's size ({} GiB): volumes never shrink",
                    grow.max_gib,
                    self.size_gib()
                ),
            ));
        }
        out
    }
}

/// What a volume's verbs need of its spec (the `VolumeRef` the plugin's programs hand a target).
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Settings {
    /// Its size, in whole GiB.
    pub(crate) size_gib: u32,
    /// The node pool or the storage class.
    pub(crate) class: Option<String>,
    /// Who may mount it at once.
    pub(crate) access: VolumeAccess,
    /// Encrypted at rest (`true` or `"required"`).
    pub(crate) encrypted: bool,
}

/// The settings of a volume's `spec`; a spec that does not read (never one the kind accepted)
/// has the defaults.
pub(crate) fn settings(spec: &serde_json::Value) -> Settings {
    let volume: VolumeSpec = serde_json::from_value(spec.clone()).unwrap_or_default();
    let (size_gib, encrypted) = (volume.size_gib(), volume.encryption().is_some());
    Settings {
        size_gib,
        class: volume.class,
        access: volume.access.unwrap_or_default(),
        encrypted,
    }
}

fn compile(spec: &Spec, cx: &EnvCtx<'_>, _refs: &dyn Resolver) -> Result<Workload, CompileError> {
    let volume: VolumeSpec =
        serde_json::from_value(spec.clone()).map_err(|e| vec![Problem::new("", e.to_string())])?;
    let problems = volume.problems();
    if !problems.is_empty() {
        return Err(problems);
    }
    let mut compiled = WorkloadVolume::named(cx.resource.to_owned(), None, Some(volume.size_mib()));
    compiled.class.clone_from(&volume.class);
    compiled.access = volume.access;
    compiled.per_replica = volume.per_replica;
    compiled.encryption = volume.encryption();
    compiled.io_limits = volume.io_limits.filter(IoLimits::any);
    let mut workload = Workload::empty();
    workload.volumes.push(compiled);
    let problems: Vec<Problem> = workload
        .problems()
        .into_iter()
        .map(|p| Problem::new(p.pointer, p.message))
        .collect();
    if problems.is_empty() {
        Ok(workload)
    } else {
        Err(problems)
    }
}

#[cfg(test)]
mod tests {
    use ever_one_core::WorkspaceId;
    use ever_one_resources_api::kinds::{NoReferences, ResourceKinds};
    use ever_one_resources_api::model::EnvironmentKind;
    use serde_json::json;

    use super::*;

    #[expect(
        clippy::needless_pass_by_value,
        reason = "the callers write the JSON inline"
    )]
    fn compiled(spec: serde_json::Value) -> Result<Workload, CompileError> {
        let cx = EnvCtx {
            workspace: WorkspaceId::new(),
            project_id: "prj_1",
            environment: "production",
            environment_kind: EnvironmentKind::Production,
            resource: "data",
            cluster_namespace: None,
        };
        compile(&spec, &cx, &NoReferences)
    }

    #[test]
    fn a_volume_compiles_to_one_named_volume_with_its_settings() {
        let workload = compiled(json!({
            "size_gib": 10, "class": "fast", "access": "exclusive", "encrypted": "required",
            "io_limits": { "read_mbps": 100 }, "backup": false, "content": "sqlite",
            "hooks": { "pre_snapshot": ["sqlite3", "/data/app.db", ".backup /data/snap.db"] },
            "auto_grow": { "max_gib": 50 }
        }))
        .unwrap();
        assert!(workload.processes.is_empty() && workload.routes.is_empty());
        let [volume] = workload.volumes.as_slice() else {
            panic!("{workload:?}")
        };
        assert_eq!(volume.name, "data");
        assert_eq!(volume.size_mib, Some(10 * 1024));
        assert_eq!(volume.class.as_deref(), Some("fast"));
        assert_eq!(volume.access, Some(VolumeAccess::Exclusive));
        assert_eq!(volume.encryption, Some(Encryption::Required));
        assert_eq!(volume.io_limits.and_then(|l| l.read_mbps), Some(100));
        assert!(!volume.per_replica && volume.resource.is_none());
    }

    #[test]
    fn sizes_and_encryption_read_every_spelling() {
        let size = |spec| compiled(spec).unwrap().volumes[0].size_mib;
        assert_eq!(size(json!({})), Some(1024), "the default");
        assert_eq!(
            size(json!({ "size_mib": 1500 })),
            Some(1500),
            "a size from before H13"
        );
        assert_eq!(size(json!({ "size_mib": 1500, "size_gib": 2 })), Some(2048));
        let encryption = |spec| compiled(spec).unwrap().volumes[0].encryption;
        assert_eq!(
            encryption(json!({ "encrypted": true })),
            Some(Encryption::Wanted)
        );
        assert_eq!(encryption(json!({ "encrypted": false })), None);
        assert_eq!(encryption(json!({})), None);
    }

    /// A volume from before H13 compiles to what the provisional kind made of it, so its workload
    /// keeps its hash.
    #[test]
    fn a_volume_from_before_h13_keeps_its_workload() {
        let workload = compiled(json!({ "size_mib": 4096 })).unwrap();
        let mut before = Workload::empty();
        before
            .volumes
            .push(WorkloadVolume::named("data", None, Some(4096)));
        assert_eq!(workload.hash(), before.hash());
    }

    #[test]
    fn rules_between_fields_are_refused_with_their_pointer() {
        let problems = compiled(json!({ "per_replica": true, "access": "shared" })).unwrap_err();
        assert_eq!(problems[0].pointer, "/per_replica");
        let problems =
            compiled(json!({ "size_gib": 100, "auto_grow": { "max_gib": 50 } })).unwrap_err();
        assert_eq!(problems[0].pointer, "/auto_grow/max_gib");
        // Control: a ceiling at the size is fine.
        assert!(compiled(json!({ "size_gib": 50, "auto_grow": { "max_gib": 50 } })).is_ok());
    }

    #[test]
    fn the_schema_refuses_what_decision_2_does_not_allow() {
        let kinds = ResourceKinds::new();
        kinds.register(VOLUME).unwrap();
        let kind = kinds.get("volume").unwrap();
        assert!(!kind.provisional && kind.data_bearing);
        for (spec, why) in [
            (json!({ "size_gib": 0 }), "too small"),
            (json!({ "size_gib": 16385 }), "too large"),
            (json!({ "access": "everyone" }), "an unknown access mode"),
            (json!({ "encrypted": "maybe" }), "an unknown encryption"),
            (
                json!({ "class": "Fast Disks" }),
                "a class that is not a name",
            ),
            (json!({ "io_limits": { "read_mbps": 0 } }), "a zero limit"),
            (
                json!({ "auto_grow": { "step_gib": 5 } }),
                "a growth without a ceiling",
            ),
            (json!({ "teleport": true }), "an unknown field"),
        ] {
            assert!(
                !kinds.validate("volume", &spec).unwrap().is_empty(),
                "{why}: {spec}"
            );
        }
        // Control: every field of decision 2.
        let full = json!({
            "size_gib": 10, "class": "local-path", "access": "node", "per_replica": true,
            "encrypted": true, "io_limits": { "write_iops": 500 }, "backup": true,
            "content": "generic", "adopt": { "name": "shop_pgdata" },
            "hooks": { "process": "db", "post_snapshot": ["true"] },
            "auto_grow": { "threshold_pct": 85, "step_gib": 5, "max_gib": 100 }
        });
        assert_eq!(kinds.validate("volume", &full).unwrap(), Vec::new());
    }
}
