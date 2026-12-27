//! Which running resources read a value (spec 035 / H14; the `ConfigDrift` slot of
//! `ever_one_secrets_api::drift`).
//!
//! A running resource reads a stored value when its release references the value's address
//! (H09's references, resolved into the release). A reference without a version (a database's
//! outputs) is read just in time when a replica starts: once a new value is stored,
//! the replicas that run still hold the old one, and replacing them gives them the new one. Its
//! configuration hash does not move (it covers addresses and versions, not values), so H09's
//! drift says nothing of it: the release is what tells. A reference pinned to a version never
//! moves, and the resource loses its value when that version goes; a resource on a `GitOps`
//! target takes it through its cluster's store on its own refresh: the caller stops before
//! taking the old value away from either.

use async_trait::async_trait;
use ever_one_core::{OneError, WorkspaceId};
use ever_one_deploy_api::workload::{SecretAddress, SecretPiece, SecretRef, Workload};
use ever_one_deploy_api::workload_target::TargetKind;
use ever_one_resources_api::slots::CatalogScope;
use ever_one_secrets_api::drift::{DriftCheck, DriftedBy};

use crate::Deps;

/// How a release reads a value.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Reads {
    /// Not at all.
    No,
    /// Through a reference without a version: its replicas hold the value they started with.
    Current,
    /// Through a reference pinned to a version.
    Pinned,
}

/// How `workload` reads the value at `address`: every process's and job's environment and files
/// (a job runs in its process's image with its files). A release that reads it both pinned and
/// current counts as pinned: the caller stops there rather than replace replicas that would keep
/// a pinned copy.
fn reads(workload: &Workload, address: &SecretAddress) -> Reads {
    let refs = workload
        .processes
        .iter()
        .flat_map(|p| {
            p.env
                .iter()
                .filter_map(|v| v.secret_ref.as_ref())
                .chain(p.files.iter().filter_map(|f| f.secret_ref.as_ref()))
        })
        .chain(
            workload
                .jobs
                .iter()
                .flat_map(|j| j.env_overrides.iter().filter_map(|v| v.secret_ref.as_ref())),
        );
    let mut out = Reads::No;
    for reference in refs {
        match of(reference, address) {
            Reads::Pinned => return Reads::Pinned,
            Reads::Current => out = Reads::Current,
            Reads::No => {}
        }
    }
    out
}

/// How one reference reads the value at `address`.
fn of(reference: &SecretRef, address: &SecretAddress) -> Reads {
    let mut out = Reads::No;
    for piece in &reference.pinned {
        if let SecretPiece::Secret(at) = piece
            && at.backend == address.backend
            && at.address == address.address
        {
            if at.version.is_some() {
                return Reads::Pinned;
            }
            out = Reads::Current;
        }
    }
    out
}

/// The slot's provider.
pub(crate) struct Readers(pub(crate) Deps);

impl Readers {
    /// Whether `resource` runs on a `GitOps` target, whose store delivers a value on its own
    /// refresh (spec 035 / H14).
    async fn on_gitops(&self, workspace: WorkspaceId, resource: &str) -> Result<bool, OneError> {
        let Some(place) = self.0.namespaces.place(workspace, resource).await? else {
            return Ok(false);
        };
        Ok(self
            .0
            .directory
            .resolve(&place.target)
            .await?
            .is_some_and(|t| t.kind == TargetKind::Gitops))
    }
}

#[async_trait]
impl DriftCheck for Readers {
    async fn changed_by(
        &self,
        workspace: WorkspaceId,
        address: &SecretAddress,
    ) -> Result<DriftedBy, OneError> {
        let deps = &self.0;
        let mut out = DriftedBy::default();
        let running = deps
            .catalog
            .resources(workspace, CatalogScope::Workspace)
            .await?
            .into_iter()
            .filter(|r| r.current_release_id.is_some());
        for resource in running {
            let Some(release_id) = &resource.current_release_id else {
                continue;
            };
            let Some(release) = deps.catalog.release(workspace, release_id).await? else {
                continue;
            };
            match reads(&release.workload, address) {
                Reads::No => {}
                Reads::Pinned => out.pinned.push(resource.id.clone()),
                Reads::Current if self.on_gitops(workspace, &resource.id).await? => {
                    out.manual.push(resource.id.clone());
                }
                Reads::Current => out.changed.push(resource.id.clone()),
            }
        }
        Ok(out)
    }
}

#[cfg(test)]
mod tests {
    use ever_one_deploy_api::workload::{SecretAddress, Workload};
    use serde_json::json;

    use super::{Reads, reads};

    fn address() -> SecretAddress {
        SecretAddress {
            backend: "ever".into(),
            address: "ws1/db_p.production.main/_/MAIN_APP_URL".into(),
            version: None,
        }
    }

    fn workload(version: Option<&str>, address: &str) -> Workload {
        let mut piece = json!({ "backend": "ever", "address": address });
        if let Some(v) = version {
            piece["version"] = json!(v);
        }
        serde_json::from_value(json!({ "processes": [{
            "name": "web",
            "image": { "registry": "r.test", "repository": "w",
                       "digest": format!("sha256:{}", "a".repeat(64)) },
            "env": [
                { "name": "PLAIN", "value": "x" },
                { "name": "DATABASE_URL",
                  "secret_ref": { "name": "DATABASE_URL", "pinned": [{ "secret": piece }] } }
            ] }] }))
        .unwrap()
    }

    /// A reference without a version reads the value as it is stored; one pinned to a
    /// version reads it pinned; another value, or the same address in another backend, is not
    /// read (the controls).
    #[test]
    fn a_release_reads_a_value_current_pinned_or_not() {
        let at = address();
        assert_eq!(reads(&workload(None, &at.address), &at), Reads::Current);
        assert_eq!(reads(&workload(Some("3"), &at.address), &at), Reads::Pinned);
        assert_eq!(
            reads(&workload(None, "ws1/db_p.production.main/_/OTHER"), &at),
            Reads::No
        );
        let mut other = at.clone();
        other.backend = "openbao".into();
        assert_eq!(reads(&workload(None, &at.address), &other), Reads::No);
    }
}
