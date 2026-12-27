//! The `database` source of backups (spec 036 / H15 decision 1, its; reviewed by H14):
//! what a dump run of a database needs, answered when the run starts. The `backups` plugin calls
//! it through the `BackupSources` registry of `ever-one-backup-api`; this plugin depends on that
//! contract only.
//!
//! The dump connects as the engine's admin ([`DatabaseEngine::backup_login`]). Its password is
//! resolved just in time through the plugin's `ConfigResolver`, from the database's own slot in
//! the backend that holds it ([`backend_of`]), and goes only to the dump's standard input (H15); it
//! is never stored or serialized.
//!
//! Only a database that runs its node workload is dumped this way ([`dumpable`], H14's review):
//! an attached one is a logical database on the fleet's shared cluster, which has no admin login
//! of its own and which the fleet backs up itself (H14); one an operator runs on a cluster
//! or a `GitOps` target has no superuser login and answers at another address, and
//! its backup is the operator's.

use async_trait::async_trait;
use ever_one_backup_api::{BackupSource, DumpSource, SourceMethod};
use ever_one_core::{OneError, WorkspaceId};
use ever_one_database_engine_api::{DatabaseEngine, DbSpec, EngineOp, Mode, OpRole};
use ever_one_deploy_api::workload::SecretRef;
use ever_one_deploy_api::workload_target::{TargetDirectory, TargetKind};
use ever_one_resources_api::ResourceSpecs;
use ever_one_resources_api::slots::ResourceSnapshot;
use ever_one_secrets_api::config::ConfigResolver;
use serde_json::json;

use crate::credentials::{ADMIN, Place, backend_of};

/// The reference of `snapshot`'s admin password, in the backend that holds its credentials.
#[must_use]
pub(crate) fn admin_ref(snapshot: &ResourceSnapshot, spec: &DbSpec) -> SecretRef {
    Place {
        workspace: snapshot.workspace,
        project: &snapshot.project_id,
        environment: &snapshot.environment,
        resource: &snapshot.name,
        cluster_namespace: None,
        backend: backend_of(spec),
    }
    .pinned("BACKUP_PASSWORD", ADMIN)
}

/// Whether a database is dumped by a system run here: its node workload runs, and it holds the
/// admin login the dump connects as. `target`: its placement target's kind, when it has one.
///
/// # Errors
/// Why not, in words that name what does back it up.
pub(crate) fn dumpable(spec: &DbSpec, target: Option<TargetKind>) -> Result<(), String> {
    if spec.mode == Mode::Attach {
        return Err(
            "an attached database lives on the fleet's shared cluster, which the fleet backs up"
                .into(),
        );
    }
    match target {
        None => Err("the database is not placed".into()),
        Some(TargetKind::Kubernetes | TargetKind::Gitops) => {
            Err("a database an operator runs on a cluster is backed up by the operator".into())
        }
        Some(_) => Ok(()),
    }
}

/// The process a driver's ops run in: the dump's system run takes its image and network.
fn process(driver: &dyn DatabaseEngine, spec: &DbSpec) -> Option<String> {
    driver
        .op_exec(
            spec,
            &EngineOp::Sql {
                statements: Vec::new(),
                as_role: OpRole::Admin,
                database: None,
                env_refs: std::collections::BTreeMap::new(),
            },
        )
        .ok()
        .map(|exec| exec.process)
}

/// The `database` source.
pub(crate) struct DatabaseSource {
    pub(crate) specs: ResourceSpecs,
    pub(crate) config: ConfigResolver,
    pub(crate) directory: TargetDirectory,
}

impl DatabaseSource {
    async fn snapshot(
        &self,
        workspace: Option<WorkspaceId>,
        subject: &str,
    ) -> Result<(ResourceSnapshot, DbSpec), OneError> {
        let snapshot = self
            .specs
            .get(subject)
            .await?
            .filter(|s| !s.deleted && s.kind == crate::kind::DATABASE.id)
            .filter(|s| workspace.is_none_or(|w| w == s.workspace))
            .ok_or_else(|| OneError::not_found("unknown-database"))?;
        let spec: DbSpec = serde_json::from_value(snapshot.spec.clone())
            .map_err(|e| OneError::invalid(format!("the database's spec does not read: {e}")))?;
        Ok((snapshot, spec))
    }

    /// Its placement target's kind, when it is placed on a known target.
    async fn target_kind(
        &self,
        snapshot: &ResourceSnapshot,
    ) -> Result<Option<TargetKind>, OneError> {
        let Some(target) = snapshot.placement.as_ref().map(|p| p.target.clone()) else {
            return Ok(None);
        };
        Ok(self
            .directory
            .resolve(&target)
            .await
            .map_err(|e| OneError::Internal(e.to_string()))?
            .map(|row| row.kind))
    }
}

#[async_trait]
impl BackupSource for DatabaseSource {
    fn kind(&self) -> &'static str {
        crate::kind::DATABASE.id
    }

    async fn methods(
        &self,
        workspace: Option<WorkspaceId>,
        subject: &str,
    ) -> Result<Vec<SourceMethod>, OneError> {
        let (snapshot, spec) = self.snapshot(workspace, subject).await?;
        let dumped = dumpable(&spec, self.target_kind(&snapshot).await?).is_ok()
            && crate::drivers()
                .get(&spec.engine)
                .is_some_and(|d| d.backup_login(&spec).is_some());
        Ok(if dumped {
            vec![SourceMethod {
                name: "dump".to_owned(),
                streams: true,
                needs_scratch_bytes: 0,
                detail: json!({ "engine": spec.engine }),
            }]
        } else {
            Vec::new()
        })
    }

    async fn plan(
        &self,
        workspace: Option<WorkspaceId>,
        subject: &str,
    ) -> Result<DumpSource, OneError> {
        let (snapshot, spec) = self.snapshot(workspace, subject).await?;
        dumpable(&spec, self.target_kind(&snapshot).await?).map_err(OneError::invalid)?;
        let driver = crate::drivers().get(&spec.engine).ok_or_else(|| {
            OneError::invalid(format!("no driver of `{}` is installed here", spec.engine))
        })?;
        let user = driver.backup_login(&spec).ok_or_else(|| {
            OneError::invalid(format!("a `{}` database is not dumped here", spec.engine))
        })?;
        let process = process(driver.as_ref(), &spec)
            .ok_or_else(|| OneError::invalid("the driver names no process to dump from"))?;
        let target = snapshot
            .placement
            .as_ref()
            .map(|p| p.target.clone())
            .ok_or_else(|| OneError::invalid("the database is not placed"))?;
        let place = Place {
            workspace: snapshot.workspace,
            project: &snapshot.project_id,
            environment: &snapshot.environment,
            resource: &snapshot.name,
            cluster_namespace: None,
            backend: backend_of(&spec),
        };
        let endpoint = crate::kind::context(&spec, place).endpoint;
        let reference = admin_ref(&snapshot, &spec);
        let password = self
            .config
            .materialize(snapshot.workspace, &reference.pinned)
            .await?;
        Ok(DumpSource {
            target,
            project: snapshot.project_id.clone(),
            environment: snapshot.environment_id.clone(),
            resource: snapshot.id.clone(),
            process,
            engine: spec.engine.clone(),
            version: spec.version.clone().unwrap_or_default(),
            host: endpoint.host,
            port: endpoint.port,
            user,
            databases: spec
                .logical(&snapshot.name)
                .into_iter()
                .map(|l| l.name)
                .collect(),
            password,
        })
    }
}

#[cfg(test)]
mod tests {
    use ever_one_core::WorkspaceId;
    use ever_one_database_engine_api::DbSpec;
    use ever_one_deploy_api::workload::SecretPiece;
    use ever_one_resources_api::slots::ResourceSnapshot;
    use serde_json::json;

    use ever_one_deploy_api::workload_target::TargetKind;

    use super::{admin_ref, dumpable};

    fn snapshot(spec: serde_json::Value) -> (ResourceSnapshot, DbSpec) {
        let snapshot = ResourceSnapshot {
            id: "res_1".into(),
            workspace: WorkspaceId::new(),
            project_id: "prj_1".into(),
            environment_id: "env_1".into(),
            environment: "production".into(),
            kind: "database".into(),
            name: "main-db".into(),
            spec: spec.clone(),
            generation: 1,
            deleted: false,
            placement: None,
            current_release_id: None,
            ref_key: String::new(),
            untrusted: false,
        };
        (snapshot, serde_json::from_value(spec).unwrap())
    }

    /// The dump's password reference is the admin's, in the database's own slot, in the
    /// backend that holds its credentials: the default one, or `openbao` for an attached database
    /// (H14), which is then refused (the next test).
    #[test]
    fn the_dumps_password_comes_from_the_backend_its_mode_names() {
        for (spec, backend) in [
            (json!({ "engine": "postgres" }), "ever"),
            (
                json!({ "engine": "postgres", "mode": "attach", "attach_cluster": "pg" }),
                "openbao",
            ),
        ] {
            let (s, spec) = snapshot(spec);
            let reference = admin_ref(&s, &spec);
            let [SecretPiece::Secret(address)] = reference.pinned.as_slice() else {
                panic!("{reference:?}")
            };
            assert_eq!(address.backend, backend, "{spec:?}");
            assert!(
                address
                    .address
                    .ends_with("db_prj_1.production.main-db/_/ADMIN"),
                "{}",
                address.address
            );
        }
    }

    /// H14's review: a database on a node is dumped; an attached one, one an operator runs on a
    /// cluster or a `GitOps` target, and one not placed are refused.
    #[test]
    fn only_a_database_running_its_node_workload_is_dumped() {
        let (_, node) = snapshot(json!({ "engine": "postgres" }));
        assert!(
            dumpable(&node, Some(TargetKind::Node)).is_ok(),
            "the control"
        );
        let (_, attached) =
            snapshot(json!({ "engine": "postgres", "mode": "attach", "attach_cluster": "pg" }));
        assert!(dumpable(&attached, Some(TargetKind::Node)).is_err());
        for kind in [TargetKind::Kubernetes, TargetKind::Gitops] {
            assert!(dumpable(&node, Some(kind)).is_err(), "{kind:?}");
        }
        assert!(dumpable(&node, None).is_err());
    }
}
