//! The `gitops` workload target (spec 028 / H07 decisions 27–29): a release becomes a change
//! request on the target's repository instead of objects applied to a cluster.
//!
//! - **plan** renders the workload through `k8s-render` (the same refusals as on a cluster) and
//!   diffs it against what the target last proposed.
//! - **apply** proposes it: the resource's objects as files of the `flat` layout
//!   ([`ever_one_k8s_render::layout`]) in `<path>/<namespace>/`, with the namespace's objects and
//!   its marked `kustomization.yaml`; a branch `ever-one/<environment>/<resource>-<release>`, one
//!   commit of only Ever One's own files (never a force-push), and one change request whose body
//!   is the plan's summary, never a value. A release that changes no file opens nothing. A row of
//!   `p_kubernetes.proposals` is written before the repository is touched and completed step by
//!   step, so an apply cut short resumes under its key. While another release's change request is
//!   open, an apply waits (`Transient`): one open proposal per resource (decision 28's queue).
//!   On a target with the `fleet-v1` layout the files are spec 021's render of the
//!   registered app the resource is, byte for byte what `ever-one apps render` writes, under the
//!   command's ownership rule; nothing is removed, and a removal is refused.
//! - **observe** reads the latest proposal: open → `pending`, condition `proposed`; merged → with
//!   an observer, verify the release label and actual container images of a flat workload's
//!   Deployment and replica set against the proposal; without one, `unknown` with condition
//!   `delivered` (merged at its commit): Ever One never marks it running on faith (decision 29).
//! - **destroy** proposes the removal of the resource's files the same way.
//! - **withdraw** (a rollout canceled or failed before its change request was merged) closes the
//!   open change request with the reason and marks the proposal `superseded`; the next release's
//!   change request names it ("Supersedes #N").
//!
//! Logs, exec and metrics are the observer cluster's; the target itself claims none of them.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::{Arc, OnceLock};

use async_trait::async_trait;
use ever_one_core::OneError;
use ever_one_deploy_api::workload::{SecretAddress, SecretPiece, SecretRef, Workload};
use ever_one_deploy_api::workload_target::{
    Applied, Artifact, ArtifactContent, ArtifactKind, Capabilities, Condition, DELIVERED,
    ExecRequest, ExecSession, ExportArtifacts, IdempotencyKey, LogQuery, LogStream, MetricSeries,
    MetricsQuery, Observed, PROPOSED, PartObserved, Plan, PlanAction, ProcessObserved,
    ProcessState, Subject, TargetCx, TargetError, TargetKind, TargetRow, WorkloadTarget,
};
use ever_one_k8s_render::fleet_v1;
use ever_one_k8s_render::fleet_v1::json::pretty;
use ever_one_k8s_render::routes::RouteApi;
use ever_one_k8s_render::tls::Tls;
use ever_one_k8s_render::{layout, names, policy, standard};
use ever_one_resources_api::fleet::fleet_env;
use ever_one_vcs_api::{FileChange, RepoRef, RepoWriteProvider, TreeKind, WriteCx};
use sqlx::Row;

use crate::gitops::{self, GitopsTarget};
use crate::{Deps, fleet_attach, operator_export, store};

/// The layout of spec 021's fleet: a release proposes the render of a registered app.
const FLEET_V1: &str = "fleet-v1";

/// A `fleet-v1` target proposes no removal: an app leaves the fleet by hand (spec 021).
const FLEET_NO_REMOVAL: &str = "a `fleet-v1` target never proposes a removal: an app leaves the \
     fleet's repository by a change written by hand (spec 021)";

/// `path` under a `fleet-v1` target's `root` (`""` = the repository's root).
fn fleet_path(root: &str, path: &str) -> String {
    let root = root.trim_matches('/');
    if root.is_empty() {
        path.to_owned()
    } else {
        format!("{root}/{path}")
    }
}

/// The adapter.
pub(crate) struct GitopsAdapter(pub(crate) Arc<OnceLock<Deps>>);

/// One subject's place on a `GitOps` target.
struct Place {
    target: GitopsTarget,
    repo: RepoRef,
    wcx: WriteCx,
    cx: standard::Context,
    folder: String,
    writer: Arc<dyn RepoWriteProvider>,
}

/// One proposal, as stored.
#[derive(Debug, Clone)]
struct Proposal {
    id: String,
    key: String,
    workload: String,
    /// The platform release ID for a flat rollout. Earlier rows, operations without a platform
    /// release, fleet and operator proposals use the short workload hash (or `removal`).
    release: String,
    branch: String,
    commit_sha: Option<String>,
    number: Option<i64>,
    url: Option<String>,
    state: String,
    merge_sha: Option<String>,
}

fn transient(e: impl std::fmt::Display) -> TargetError {
    TargetError::Transient(e.to_string())
}

/// A repository refusal, typed for the caller: a conflict or an outage may pass, the rest is a
/// person's to fix.
fn host(e: OneError) -> TargetError {
    match e {
        OneError::Conflict(m) => TargetError::Transient(m),
        OneError::TooMany(m) => TargetError::Unreachable(m),
        e @ OneError::Upstream { .. } => TargetError::Unreachable(e.to_string()),
        other => TargetError::Invalid(other.to_string()),
    }
}

const PROPOSAL_COLUMNS: &str =
    "id, idempotency_key, workload, release, branch, commit_sha, number, url, state, merge_sha";

fn proposal(r: &sqlx::postgres::PgRow) -> Result<Proposal, sqlx::Error> {
    Ok(Proposal {
        id: r.try_get("id")?,
        key: r.try_get("idempotency_key")?,
        workload: r.try_get("workload")?,
        release: r.try_get("release")?,
        branch: r.try_get("branch")?,
        commit_sha: r.try_get("commit_sha")?,
        number: r.try_get("number")?,
        url: r.try_get("url")?,
        state: r.try_get("state")?,
        merge_sha: r.try_get("merge_sha")?,
    })
}

/// A proposal's id, `gop_<ulid>`, as every other id of the server. It is the row's key, so it never
/// comes from the time alone: of two proposals written in the same instant, one would be refused.
fn proposal_id() -> String {
    format!("gop_{}", ulid::Ulid::new().to_string().to_lowercase())
}

fn instance(subject: &Subject) -> &str {
    subject.instance.as_deref().unwrap_or("")
}

impl GitopsAdapter {
    fn deps(&self) -> Result<&Deps, TargetError> {
        self.0
            .get()
            .ok_or_else(|| TargetError::Transient("the kubernetes plugin is not started".into()))
    }

    async fn place(&self, target: &TargetRow, subject: &Subject) -> Result<Place, TargetError> {
        let deps = self.deps()?;
        let found = gitops::by_target(&deps.pool, &target.id)
            .await
            .map_err(transient)?
            .ok_or_else(|| TargetError::Invalid(format!("`{}` is no GitOps target", target.id)))?;
        let namespace = names::namespace_name(
            &subject.project,
            &subject.environment,
            subject.instance.as_deref(),
            None,
        );
        let mut cx = standard::Context::new(namespace.clone(), crate::adapter::owner(subject));
        // What a cluster behind a GitOps controller offers is not discovered: routes are Ingresses
        // of the default class and TLS ends in front of the cluster (as in the fleet).
        cx.route_api = RouteApi::Ingress {
            class: None,
            nginx: false,
        };
        cx.tls = Tls::UpstreamTerminated;
        let (owner, name) = found
            .repository
            .split_once('/')
            .unwrap_or((found.repository.as_str(), ""));
        Ok(Place {
            repo: RepoRef {
                host: found.host.clone(),
                owner: owner.to_owned(),
                repo: name.to_owned(),
            },
            // A platform target writes through the connection of the workspace that attached it
            // (decision 30); a workspace's own target, through its own.
            wcx: WriteCx {
                workspace: found.writer_workspace().unwrap_or(subject.workspace),
                connection: found.connection.clone(),
            },
            folder: layout::folder(&found.path, &namespace),
            cx,
            target: found,
            writer: deps.writer.provider().map_err(host)?,
        })
    }

    async fn by_key(&self, target: &str, key: &str) -> Result<Option<Proposal>, TargetError> {
        let row = sqlx::query(sqlx::AssertSqlSafe(format!(
            "SELECT {PROPOSAL_COLUMNS} FROM p_kubernetes.proposals
              WHERE target_id = $1 AND idempotency_key = $2"
        )))
        .bind(target)
        .bind(key)
        .fetch_optional(&self.deps()?.pool)
        .await
        .map_err(transient)?;
        row.as_ref().map(proposal).transpose().map_err(transient)
    }

    /// The subject's proposals, newest first (a no-change one says nothing new and is left out).
    async fn history(&self, target: &str, subject: &Subject) -> Result<Vec<Proposal>, TargetError> {
        let rows = sqlx::query(sqlx::AssertSqlSafe(format!(
            "SELECT {PROPOSAL_COLUMNS} FROM p_kubernetes.proposals
              WHERE target_id = $1 AND resource_id = $2 AND instance = $3 AND state <> 'no-change'
              ORDER BY created_at DESC LIMIT 50"
        )))
        .bind(target)
        .bind(&subject.resource)
        .bind(instance(subject))
        .fetch_all(&self.deps()?.pool)
        .await
        .map_err(transient)?;
        rows.iter()
            .map(proposal)
            .collect::<Result<_, _>>()
            .map_err(transient)
    }

    async fn update(&self, id: &str, set: &str, value: Option<&str>) -> Result<(), TargetError> {
        sqlx::query(sqlx::AssertSqlSafe(format!(
            "UPDATE p_kubernetes.proposals SET {set} = $2 WHERE id = $1"
        )))
        .bind(id)
        .bind(value)
        .execute(&self.deps()?.pool)
        .await
        .map(|_| ())
        .map_err(transient)
    }

    async fn opened(&self, id: &str, number: u64, url: &str) -> Result<(), TargetError> {
        sqlx::query("UPDATE p_kubernetes.proposals SET number = $2, url = $3 WHERE id = $1")
            .bind(id)
            .bind(i64::try_from(number).unwrap_or(i64::MAX))
            .bind(url)
            .execute(&self.deps()?.pool)
            .await
            .map(|_| ())
            .map_err(transient)
    }

    /// Where an open proposal stands on the host now; a merge or a close is recorded.
    async fn refresh(&self, p: &Place, row: &mut Proposal) -> Result<(), TargetError> {
        let Some(number) = row.number.and_then(|n| u64::try_from(n).ok()) else {
            return Ok(());
        };
        if row.state != "open" {
            return Ok(());
        }
        let Some(now) = p
            .writer
            .change_request(&p.wcx, &p.repo, number)
            .await
            .map_err(host)?
        else {
            return Ok(());
        };
        if now.state == "open" {
            return Ok(());
        }
        sqlx::query(
            "UPDATE p_kubernetes.proposals SET state = $2, merge_sha = $3, ended_at = now()
              WHERE id = $1 AND state = 'open'",
        )
        .bind(&row.id)
        .bind(&now.state)
        .bind(&now.merge_sha)
        .execute(&self.deps()?.pool)
        .await
        .map_err(transient)?;
        row.state.clone_from(&now.state);
        row.merge_sha = now.merge_sha;
        Ok(())
    }

    /// What the folder holds now of `names` and the kustomization, at `commit`.
    async fn folder_now(
        &self,
        p: &Place,
        commit: &str,
    ) -> Result<(BTreeMap<String, String>, BTreeSet<String>), TargetError> {
        let entries = p
            .writer
            .tree(&p.wcx, &p.repo, commit, &p.folder, 5_000)
            .await
            .map_err(host)?;
        let prefix = format!("{}/", p.folder);
        let present: BTreeSet<String> = entries
            .iter()
            .filter(|e| e.kind == TreeKind::File)
            .filter_map(|e| e.path.strip_prefix(&prefix))
            .filter(|rest| !rest.contains('/'))
            .map(str::to_owned)
            .collect();
        let mut current = BTreeMap::new();
        for name in &present {
            if let Some(bytes) = p
                .writer
                .blob(&p.wcx, &p.repo, commit, &format!("{prefix}{name}"), 1 << 20)
                .await
                .map_err(host)?
            {
                current.insert(name.clone(), String::from_utf8_lossy(&bytes).into_owned());
            }
        }
        Ok((current, present))
    }

    /// Proposes `workload` (`None`: the removal of the subject's files) under `key`.
    async fn propose(
        &self,
        target: &TargetRow,
        subject: &Subject,
        workload: Option<&Workload>,
        release_id: Option<&str>,
        key: &IdempotencyKey,
        summary: &str,
    ) -> Result<bool, TargetError> {
        let mut p = self.place(target, subject).await?;
        let resumed = self.by_key(&target.id, key.as_str()).await?;
        if let Some(row) = &resumed
            && (row.number.is_some() || row.state == "no-change")
        {
            return Ok(true);
        }
        self.wait_for_open(&p, target, subject, key).await?;
        let base = self.head(&p).await?;
        let fleet = p.target.layout == FLEET_V1;
        // A flat rollout names its platform release on the Deployment and route objects.
        // Reuse the proposal's original identity on retries. Fleet files remain the registered
        // app's exact render, and operator objects follow their own readiness contract.
        if !fleet && workload.is_some_and(|w| w.cluster_objects.is_empty()) {
            p.cx.release = resumed
                .as_ref()
                .map_or(release_id, |r| Some(r.release.as_str()))
                .filter(|id| id.starts_with("rel_"))
                .map(str::to_owned);
        }
        // An attached database is its files in the fleet's databases folder.
        let attach = workload.filter(|w| fleet && fleet_attach::cluster_of(w).is_some());
        let ours = match workload {
            Some(_) if attach.is_some() => BTreeMap::new(),
            Some(w) if fleet => {
                operator_free(w, &p.cx)?;
                self.fleet_files(&p, subject, Some(&base)).await?
            }
            Some(w) => {
                // The values the store reads go there before the files that read them.
                let (files, copies) = self.flat_files(&p, target, subject, w).await?;
                self.copy_into_store(subject, &copies).await?;
                files
            }
            None if fleet => return Err(TargetError::Invalid(FLEET_NO_REMOVAL.into())),
            None => BTreeMap::new(),
        };
        let mut hand_step = None;
        let files = if let Some(w) = attach {
            let (files, step) = self.attach_change(&p, target, &base, w).await?;
            hand_step = step;
            files
        } else if fleet {
            self.fleet_change(&p, &base, ours).await?
        } else {
            self.flat_change(&p, &base, subject, &ours).await?
        };
        // The workload hash without its algorithm (`sha256:`), which a branch name cannot hold.
        let fallback = workload.map_or_else(
            || "removal".to_owned(),
            |w| {
                w.hash()
                    .trim_start_matches("sha256:")
                    .chars()
                    .take(12)
                    .collect()
            },
        );
        let release = p.cx.release.as_deref().unwrap_or(&fallback);
        let fresh = resumed.is_none();
        let row = match resumed {
            Some(row) => row,
            None => {
                self.insert(target, subject, key, workload, release, files.is_empty())
                    .await?
            }
        };
        if files.is_empty() {
            return Ok(false);
        }
        // The change request this one follows when that one's rollout ended before it was merged
        // (decision 28: "superseded").
        let summary = match self
            .history(&target.id, subject)
            .await?
            .into_iter()
            .find(|r| r.id != row.id)
        {
            Some(before) if before.state == "superseded" && before.number.is_some() => format!(
                "Supersedes #{}, whose rollout ended in Ever One before it was merged.\n\n{summary}",
                before.number.unwrap_or_default()
            ),
            _ => summary.to_owned(),
        };
        // What the merge leaves to a person goes with the change request.
        let summary = match hand_step {
            Some(step) => format!("{summary}\n\n{step}"),
            None => summary,
        };
        self.commit_and_open(&p, &row, fresh, &base, &files, release, &summary)
            .await?;
        Ok(false)
    }

    /// The `flat` layout's change: the resource's files in its namespace's folder, written over
    /// what the folder's marked kustomization lists as the resource's, and its files that are gone
    /// removed.
    async fn flat_change(
        &self,
        p: &Place,
        base: &str,
        subject: &Subject,
        ours: &BTreeMap<String, String>,
    ) -> Result<Vec<FileChange>, TargetError> {
        let (current, present) = self.folder_now(p, base).await?;
        let owner = names::resource_name(&subject.resource);
        let change = layout::change(&current, &owner, ours).map_err(TargetError::Invalid)?;
        if change.is_empty() {
            return Ok(Vec::new());
        }
        Ok(change
            .write
            .iter()
            .map(|(name, content)| FileChange {
                path: format!("{}/{name}", p.folder),
                content: Some(content.clone()),
            })
            .chain(
                change
                    .delete
                    .iter()
                    .filter(|n| present.contains(*n))
                    .map(|name| FileChange {
                        path: format!("{}/{name}", p.folder),
                        content: None,
                    }),
            )
            .collect())
    }

    /// The files a `fleet-v1` target proposes for `subject`: spec 021's render of the app
    /// the resource is (its name: spec 022's import names an app's default process group after
    /// the manifest), in the fleet environment its environment is (`development` → `dev`,
    /// `staging` → `stage`, `production` → `prod`), under the target's path. These are
    /// the files `ever-one apps render` writes: the release's workload adds nothing to them, since
    /// dev and stage follow their branch's build, and production runs the digests its folder pins
    /// at `base` (`None`: the branch as it is now), and a release that finds none is refused
    /// (spec 021).
    async fn fleet_files(
        &self,
        p: &Place,
        subject: &Subject,
        base: Option<&str>,
    ) -> Result<BTreeMap<String, String>, TargetError> {
        if subject.instance.is_some() {
            return Err(TargetError::Invalid(
                "a `fleet-v1` target has dev, stage and prod, never a preview".into(),
            ));
        }
        let deps = self.deps()?;
        let resource = deps
            .specs
            .get(&subject.resource)
            .await
            .map_err(host)?
            .ok_or_else(|| {
                TargetError::Invalid(format!("there is no resource `{}`", subject.resource))
            })?;
        let env = fleet_env(&resource.environment).ok_or_else(|| {
            TargetError::Invalid(format!(
                "a `fleet-v1` target has dev, stage and prod: the environment `{}` is none of \
                 development, staging and production",
                resource.environment
            ))
        })?;
        let folder = if env == "prod" {
            let now = match base {
                Some(base) => base.to_owned(),
                None => self.head(p).await?,
            };
            self.pin_files(p, &now, &resource.name, env).await?
        } else {
            BTreeMap::new()
        };
        let files = deps
            .fleet
            .files(&resource.name, env, &folder)
            .await
            .map_err(host)?
            .ok_or_else(|| {
                TargetError::Invalid(format!(
                    "`{}` is no registered app: a `fleet-v1` target proposes spec 021's render \
                     of an app registered with `admin:apps`, named as the resource is",
                    resource.name
                ))
            })?;
        Ok(files
            .into_iter()
            .map(|(path, text)| (fleet_path(&p.target.path, &path), text))
            .collect())
    }

    /// The files of the app folder `apps/<app>-<env>/` at `base` that can pin an image.
    async fn pin_files(
        &self,
        p: &Place,
        base: &str,
        app: &str,
        env: &str,
    ) -> Result<BTreeMap<String, String>, TargetError> {
        let prefix = format!(
            "{}/",
            fleet_path(&p.target.path, &format!("apps/{app}-{env}"))
        );
        let entries = p
            .writer
            .tree(&p.wcx, &p.repo, base, prefix.trim_end_matches('/'), 5_000)
            .await
            .map_err(host)?;
        let mut files = BTreeMap::new();
        for entry in entries.iter().filter(|e| e.kind == TreeKind::File) {
            let Some(name) = entry.path.strip_prefix(&prefix) else {
                continue;
            };
            if fleet_v1::pins::is_pin_file(name)
                && let Some(text) = self.blob(p, base, &entry.path).await?
            {
                files.insert(name.to_owned(), text);
            }
        }
        Ok(files)
    }

    /// The `fleet-v1` change: every file of the render that differs from the branch, under
    /// spec 021's ownership rule (an environment whose folder, Application or database exists
    /// without the render's marker is refused, as `ever-one apps render` refuses it). Like the
    /// command, it removes nothing.
    async fn fleet_change(
        &self,
        p: &Place,
        base: &str,
        ours: BTreeMap<String, String>,
    ) -> Result<Vec<FileChange>, TargetError> {
        let root = p.target.path.trim_matches('/');
        let relative: BTreeMap<String, String> = ours
            .iter()
            .map(|(path, text)| {
                let path = if root.is_empty() {
                    path.as_str()
                } else {
                    path.strip_prefix(root)
                        .and_then(|rest| rest.strip_prefix('/'))
                        .unwrap_or(path)
                };
                (path.to_owned(), text.clone())
            })
            .collect();
        let ns = fleet_v1::render::namespace_of(&relative)
            .ok_or_else(|| TargetError::Invalid("the render has no app folder".into()))?
            .to_owned();
        let folder = fleet_path(root, &format!("apps/{ns}"));
        let in_folder = p
            .writer
            .tree(&p.wcx, &p.repo, base, &folder, 5_000)
            .await
            .map_err(host)?
            .iter()
            .any(|e| e.kind == TreeKind::File);
        let mut claimed = false;
        for path in fleet_v1::render::claimed_paths(&ns) {
            claimed |= self
                .blob(p, base, &fleet_path(root, &path))
                .await?
                .is_some();
        }
        let kustomization = self
            .blob(p, base, &format!("{folder}/kustomization.yaml"))
            .await?;
        if let Some(why) =
            fleet_v1::render::foreign_folder(&ns, in_folder || claimed, kustomization.as_deref())
        {
            return Err(TargetError::Invalid(format!(
                "{why}: Ever One does not write over files its render did not write (another \
                 app's, or the fleet's own)"
            )));
        }
        let mut files = Vec::new();
        for (path, text) in ours {
            if self.blob(p, base, &path).await?.as_deref() != Some(text.as_str()) {
                files.push(FileChange {
                    path,
                    content: Some(text),
                });
            }
        }
        Ok(files)
    }

    /// The commit the target's branch is at.
    async fn head(&self, p: &Place) -> Result<String, TargetError> {
        p.writer
            .resolve_ref(&p.wcx, &p.repo, &p.target.branch)
            .await
            .map_err(host)?
            .ok_or_else(|| {
                TargetError::Invalid(format!(
                    "the repository has no branch `{}`",
                    p.target.branch
                ))
            })
    }

    /// Spec 035 / H14: an attached database's change, its files in the fleet's databases
    /// folder read against every file of that folder at `base` ([`fleet_attach::changes`]), and
    /// the hand step it leaves. Like the render's change, it removes nothing.
    async fn attach_change(
        &self,
        p: &Place,
        target: &TargetRow,
        base: &str,
        workload: &Workload,
    ) -> Result<(Vec<FileChange>, Option<String>), TargetError> {
        let (store, location) = self.store_of(target, "attach_secret_store")?;
        let folder = fleet_path(&p.target.path, fleet_attach::FOLDER);
        let prefix = format!("{folder}/");
        let entries = p
            .writer
            .tree(&p.wcx, &p.repo, base, &folder, 5_000)
            .await
            .map_err(host)?;
        let mut files = BTreeMap::new();
        for entry in entries.iter().filter(|e| e.kind == TreeKind::File) {
            let Some(name) = entry.path.strip_prefix(&prefix) else {
                continue;
            };
            if let Some(text) = self.blob(p, base, &entry.path).await? {
                files.insert(name.to_owned(), text);
            }
        }
        let store = fleet_attach::Store {
            name: &store,
            location: &location,
        };
        let change =
            fleet_attach::changes(workload, &files, &store).map_err(TargetError::Invalid)?;
        let files = change
            .write
            .into_iter()
            .map(|(name, text)| FileChange {
                path: format!("{prefix}{name}"),
                content: Some(text),
            })
            .collect();
        Ok((files, change.hand_step))
    }

    /// Spec 035 / H14: the store the target's `ExternalSecret`s read through (its
    /// `external_store`, `openbao` unless it names another) and where the installation's `openbao`
    /// backend keeps its values in it, which must be the target's `external_store_mount` (`kv`
    /// unless it names another). That the backend's address is the store's is the target's
    /// statement: the repository cannot show it. A refusal starts with `code`.
    fn store_of(
        &self,
        target: &TargetRow,
        code: &str,
    ) -> Result<(String, ever_one_secrets_api::KvLocation), TargetError> {
        let setting = |key: &str, default: &str| {
            target.config[key]
                .as_str()
                .filter(|v| !v.is_empty())
                .unwrap_or(default)
                .to_owned()
        };
        let store = setting(gitops::EXTERNAL_STORE_KEY, gitops::DEFAULT_EXTERNAL_STORE);
        let mount = setting(
            gitops::EXTERNAL_STORE_MOUNT_KEY,
            gitops::DEFAULT_EXTERNAL_STORE_MOUNT,
        );
        let backend = ever_one_secrets_api::ids::OPENBAO;
        let refused = |why: String| {
            TargetError::Invalid(format!(
                "{code}: {why}; the store `{store}` reads a database's passwords from the installation's `{backend}` secrets backend (spec 035 / H14)"
            ))
        };
        let Some(location) = self
            .deps()?
            .backends
            .get(backend)
            .and_then(|b| b.kv_location())
        else {
            return Err(refused(format!(
                "this installation has no `{backend}` secrets backend: configure `secrets-openbao` against the OpenBao the store reads, in its KV mount `{mount}`"
            )));
        };
        if location.mount.trim_matches('/') != mount.trim_matches('/') {
            return Err(refused(format!(
                "the `{backend}` backend keeps its values in the KV mount `{}`, and the store reads `{mount}` (the target's `external_store_mount`)",
                location.mount
            )));
        }
        Ok((store, location))
    }

    /// Spec 035 / H14: a flat target's files for `workload`: its processes', or, for a
    /// workload an operator runs, the operator's objects with their `Secret`s through the store
    /// and their instances' policy; with the values the store must be given first.
    async fn flat_files(
        &self,
        p: &Place,
        target: &TargetRow,
        subject: &Subject,
        workload: &Workload,
    ) -> Result<(BTreeMap<String, String>, Vec<SecretAddress>), TargetError> {
        if workload.cluster_objects.is_empty() || fleet_attach::cluster_of(workload).is_some() {
            return Ok((files_for(workload, &p.cx)?, Vec::new()));
        }
        let (store, location) = self.store_of(target, "operator_secret_store")?;
        let api = self.operator_api(p, target, subject).await?;
        let store = fleet_attach::Store {
            name: &store,
            location: &location,
        };
        let export =
            operator_export::export(workload, &p.cx, &store, &api).map_err(TargetError::Invalid)?;
        let mut files = export.files;
        files.extend(namespace_files(&p.cx));
        Ok((files, export.copies))
    }

    /// Spec 035 / H14: the API server's addresses the policy of an operator's
    /// instances lets them reach: what the target's observer cluster reads, else what its
    /// settings state.
    async fn operator_api(
        &self,
        p: &Place,
        target: &TargetRow,
        subject: &Subject,
    ) -> Result<Vec<(String, u16)>, TargetError> {
        if let Some(observer) = &p.target.observer_target_id {
            let deps = self.deps()?;
            let cluster = store::by_target(&deps.pool, observer)
                .await
                .map_err(transient)?
                .ok_or_else(|| {
                    TargetError::Invalid(format!("the observer `{observer}` is gone"))
                })?;
            let row = TargetRow::new(&cluster.target_id, TargetKind::Kubernetes, &cluster.name);
            return crate::adapter::KubernetesTarget::new(Arc::new(crate::connection::Attached(
                self.0.clone(),
            )))
            .api_server(&row, subject)
            .await;
        }
        let stated: Vec<(String, u16)> = target.config[gitops::API_SERVER_ADDRESSES_KEY]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|a| a.as_str().and_then(gitops::api_address))
            .collect();
        if stated.is_empty() {
            return Err(TargetError::Invalid(format!(
                "operator_policy: the policy of a database's instances lets them reach the API server, whose addresses `{}` cannot read: give it an observer cluster, or state them (`api_server_addresses`) (spec 035 / H14)",
                target.name
            )));
        }
        Ok(stated)
    }

    /// Spec 035 / H14: the values the target's store must hold, copied into the `openbao`
    /// backend from where they live, each at its own address, before the change that reads them
    /// is proposed. Each is read just in time and never logged; one already there is left alone.
    async fn copy_into_store(
        &self,
        subject: &Subject,
        copies: &[SecretAddress],
    ) -> Result<(), TargetError> {
        if copies.is_empty() {
            return Ok(());
        }
        let deps = self.deps()?;
        let backend = deps.backends.get(operator_export::BACKEND).ok_or_else(|| {
            TargetError::Invalid(format!(
                "operator_secret_store: this installation has no `{}` secrets backend",
                operator_export::BACKEND
            ))
        })?;
        let written = |e: ever_one_secrets_api::SecretsError| {
            TargetError::Transient(format!(
                "operator_secret_store: the store could not be written now: {e}"
            ))
        };
        for at in copies {
            let Some((slot, environment, name)) = operator_export::slot_of(&at.address)
                .filter(|(slot, ..)| slot.workspace == subject.workspace)
            else {
                return Err(TargetError::Invalid(format!(
                    "operator_secret_store: `{}` is no address of this workspace's values",
                    at.address
                )));
            };
            let reference = SecretRef {
                name: name.clone(),
                pinned: vec![SecretPiece::Secret(at.clone())],
            };
            let value = ever_one_secrets_api::SecretValue::new(
                crate::adapter::read_value(&deps.config, subject, &reference, "the store's copy")
                    .await?,
            );
            let held = backend
                .resolve(&slot, &environment, std::slice::from_ref(&name))
                .await
                .map_err(written)?;
            if held
                .get(&name)
                .is_some_and(|v| v.expose() == value.expose())
            {
                continue;
            }
            backend
                .set(&slot, &environment, &name, &value)
                .await
                .map_err(written)?;
        }
        Ok(())
    }

    /// A file of the repository at `commit`, as text; `None` when there is none.
    async fn blob(
        &self,
        p: &Place,
        commit: &str,
        path: &str,
    ) -> Result<Option<String>, TargetError> {
        Ok(p.writer
            .blob(&p.wcx, &p.repo, commit, path, 1 << 20)
            .await
            .map_err(host)?
            .map(|bytes| String::from_utf8_lossy(&bytes).into_owned()))
    }

    /// The proposal's branch, created from `base`. A resumed proposal finds its own branch; a fresh
    /// one whose name an earlier proposal of the same release already took gets the next free
    /// `-2`, `-3`, … (never another proposal's branch).
    async fn branch(
        &self,
        p: &Place,
        row: &Proposal,
        fresh: bool,
        base: &str,
    ) -> Result<String, TargetError> {
        let mut branch = row.branch.clone();
        for n in 2..=10 {
            match p.writer.create_branch(&p.wcx, &p.repo, &branch, base).await {
                Ok(()) => break,
                Err(OneError::Conflict(_)) if !fresh => break,
                Err(OneError::Conflict(_)) if n < 10 => branch = format!("{}-{n}", row.branch),
                Err(e) => return Err(host(e)),
            }
        }
        if branch != row.branch {
            self.update(&row.id, "branch", Some(&branch)).await?;
        }
        Ok(branch)
    }

    /// Another release's proposal for the subject still open: this one waits (decision 28).
    async fn wait_for_open(
        &self,
        p: &Place,
        target: &TargetRow,
        subject: &Subject,
        key: &IdempotencyKey,
    ) -> Result<(), TargetError> {
        for mut row in self.history(&target.id, subject).await? {
            if row.state != "open" || row.key == key.as_str() {
                continue;
            }
            self.refresh(p, &mut row).await?;
            if row.state == "open" {
                return Err(TargetError::Transient(format!(
                    "proposal-open: #{} ({}) waits to be merged or closed; this release follows it",
                    row.number.unwrap_or_default(),
                    row.url.as_deref().unwrap_or(&row.branch)
                )));
            }
        }
        Ok(())
    }

    async fn insert(
        &self,
        target: &TargetRow,
        subject: &Subject,
        key: &IdempotencyKey,
        workload: Option<&Workload>,
        release: &str,
        nothing: bool,
    ) -> Result<Proposal, TargetError> {
        let id = proposal_id();
        // ULIDs share their timestamp prefix. Use the random suffix for a platform release.
        let suffix = if release.starts_with("rel_") {
            release
                .get(release.len().saturating_sub(8)..)
                .unwrap_or(release)
        } else {
            &release[..release.len().min(8)]
        };
        let branch = format!(
            "ever-one/{}/{}-{}",
            names::label_value(&subject.environment),
            names::resource_name(&subject.resource),
            names::label_value(suffix)
        );
        let workload = workload.map(Workload::canonical_json).unwrap_or_default();
        let state = if nothing { "no-change" } else { "open" };
        sqlx::query(
            "INSERT INTO p_kubernetes.proposals
                (id, target_id, workspace_id, project_id, environment_id, resource_id, instance,
                 idempotency_key, workload, release, branch, state)
             VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12)",
        )
        .bind(&id)
        .bind(&target.id)
        .bind(subject.workspace.to_string())
        .bind(&subject.project)
        .bind(&subject.environment)
        .bind(&subject.resource)
        .bind(instance(subject))
        .bind(key.as_str())
        .bind(&workload)
        .bind(release)
        .bind(&branch)
        .bind(state)
        .execute(&self.deps()?.pool)
        .await
        .map_err(transient)?;
        Ok(Proposal {
            id,
            key: key.as_str().to_owned(),
            workload,
            release: release.to_owned(),
            branch,
            commit_sha: None,
            number: None,
            url: None,
            state: state.to_owned(),
            merge_sha: None,
        })
    }

    /// The branch, the one commit and the change request, each skipped when an earlier try of
    /// the same key got that far.
    #[allow(
        clippy::too_many_arguments,
        reason = "one step of the proposal with what the steps before it found"
    )]
    async fn commit_and_open(
        &self,
        p: &Place,
        row: &Proposal,
        fresh: bool,
        base: &str,
        files: &[FileChange],
        release: &str,
        summary: &str,
    ) -> Result<(), TargetError> {
        let branch = self.branch(p, row, fresh, base).await?;
        if row.commit_sha.is_none() {
            let head = p
                .writer
                .resolve_ref(&p.wcx, &p.repo, &branch)
                .await
                .map_err(host)?
                .unwrap_or_else(|| base.to_owned());
            // A head past the base is the commit an earlier try made before it could record it.
            let sha = if head == base {
                let message = format!(
                    "Release {release} of {}\n\nRequested-by: Ever One (proposal {})",
                    p.cx.resource_name(),
                    row.id
                );
                p.writer
                    .commit_files(&p.wcx, &p.repo, &branch, base, files, &message)
                    .await
                    .map_err(host)?
            } else {
                head
            };
            self.update(&row.id, "commit_sha", Some(&sha)).await?;
        }
        let title = format!("Release {release}: {}", p.cx.resource_name());
        let body = format!(
            "Ever One proposes this release of `{}` (proposal `{}`).\n\n{summary}\n",
            p.cx.resource_name(),
            row.id
        );
        let opened = p
            .writer
            .open_change_request(&p.wcx, &p.repo, &branch, &p.target.branch, &title, &body)
            .await
            .map_err(host)?;
        self.opened(&row.id, opened.number, &opened.url).await?;
        if p.target.auto_merge {
            self.auto_merge(p, &row.id, opened.number).await;
        }
        Ok(())
    }

    /// Merges a change request just opened on a target that opted in (`auto_merge`). A host that
    /// will not merge it now (checks pending, its rules, no merge support) leaves it open for a
    /// person; the rollout then waits as for any open one.
    async fn auto_merge(&self, p: &Place, id: &str, number: u64) {
        let merged = match p.writer.merge_change_request(&p.wcx, &p.repo, number).await {
            Ok(sha) => sha,
            Err(e) => {
                tracing::warn!(proposal = id, number, error = %e,
                    "kubernetes: the change request stays open for a person to merge");
                return;
            }
        };
        let recorded = match self.deps() {
            Ok(deps) => sqlx::query(
                "UPDATE p_kubernetes.proposals SET state = 'merged', merge_sha = $2, ended_at = now()
                  WHERE id = $1 AND state = 'open'",
            )
            .bind(id)
            .bind(&merged)
            .execute(&deps.pool)
            .await
            .map(|_| ())
            .map_err(|e| e.to_string()),
            Err(e) => Err(e.to_string()),
        };
        // Not recorded here, the next look at the host records it.
        if let Err(error) = recorded {
            tracing::warn!(
                proposal = id,
                error,
                "kubernetes: a merged proposal is recorded later"
            );
        }
    }
}

/// The files of `workload` in its namespace's folder: its objects, and the namespace's own.
fn files_for(
    workload: &Workload,
    cx: &standard::Context,
) -> Result<BTreeMap<String, String>, TargetError> {
    operator_free(workload, cx)?;
    let objects = standard::render(workload, cx)
        .map_err(|refused| TargetError::Invalid(refused.join("; ")))?;
    let mut files = layout::files(&objects);
    files.extend(namespace_files(cx));
    Ok(files)
}

/// The namespace's own files: the namespace with its policy objects, shared by every resource of
/// the environment.
fn namespace_files(cx: &standard::Context) -> BTreeMap<String, String> {
    let ns = &cx.namespace;
    [
        standard::namespace(ns, &cx.owner, cx.security),
        policy::network_policy(ns, &[], &[]),
        policy::limit_range(ns),
    ]
    .iter()
    .map(|object| {
        let kind = object["kind"].as_str().unwrap_or_default();
        let name = object["metadata"]["name"].as_str().unwrap_or_default();
        (layout::file_name(kind, name), pretty(object))
    })
    .collect()
}

/// Spec 035 / H14: a workload an operator runs is its objects, never its processes.
/// A flat target writes them ([`GitopsAdapter::flat_files`]); a `fleet-v1` target's render takes
/// nothing from the workload, so it would propose the app's render in the database's place, and
/// the fleet's databases join its shared cluster.
fn operator_free(workload: &Workload, cx: &standard::Context) -> Result<(), TargetError> {
    if workload.cluster_objects.is_empty() {
        Ok(())
    } else {
        Err(TargetError::Invalid(operator_refused(workload, cx)))
    }
}

/// Why a target does not write `workload`, which an operator runs, as its processes or the
/// fleet's render. What the operator's render refuses comes first.
fn operator_refused(workload: &Workload, cx: &standard::Context) -> String {
    // A database attached into the fleet's shared cluster is written only through the
    // fleet's target, as files of its own.
    if let Some(cluster) = fleet_attach::cluster_of(workload) {
        return format!(
            "attach_refused: a database attached into `{cluster}` is written only through the platform's fleet target (`fleet-v1`), as its `Database` files in `{}` (spec 035 / H14)",
            fleet_attach::FOLDER
        );
    }
    if let Err(refused) = standard::operator(workload, cx) {
        return refused.join("; ");
    }
    "operator_on_fleet: a workload an operator runs is written as the operator's objects, and a `fleet-v1` target writes the registered app's render, whose databases join the fleet's shared cluster; use `mode: attach`, or place it on a flat `GitOps` target, an attached cluster or a node target (spec 035 / H14)".to_owned()
}

/// What a proposed workload looks like from outside: its processes at `state`, with `conditions`.
fn seen(
    subject: &Subject,
    workload: &str,
    state: ProcessState,
    conditions: &[Condition],
) -> Observed {
    let Ok(workload) = serde_json::from_str::<Workload>(workload) else {
        return Observed::absent(subject.clone());
    };
    let hashes = workload.process_hashes();
    let mut observed = Observed::absent(subject.clone());
    observed.processes = workload
        .processes
        .iter()
        .map(|p| ProcessObserved {
            name: p.name.clone(),
            spec_hash: hashes.get(&p.name).cloned(),
            template_hash: None,
            desired_replicas: p.replicas,
            ready_replicas: 0,
            previous: None,
            image_digest: Some(p.image.digest.clone()),
            restarts: 0,
            last_exit: None,
            state,
            conditions: conditions.to_vec(),
        })
        .collect();
    observed.routes = workload
        .routes
        .iter()
        .map(|r| PartObserved {
            name: r.name.clone(),
            hash: Some(ever_one_k8s_render::routes::route_hash(r)),
        })
        .collect();
    observed
}

fn condition(kind: &str, message: String) -> Condition {
    Condition {
        kind: kind.to_owned(),
        status: true,
        reason: None,
        message: Some(message),
    }
}

#[async_trait]
impl WorkloadTarget for GitopsAdapter {
    fn kind(&self) -> TargetKind {
        TargetKind::Gitops
    }

    fn capabilities(&self, target: &TargetRow) -> Capabilities {
        let mut caps = target.capabilities.clone();
        // A flat workload exposes a TCP port through a ClusterIP Service. HTTP alone
        // does not satisfy placement for that port, even on an internal-only App.
        if target.config[gitops::LAYOUT_KEY] == "flat" && !target.fleet_layout() {
            caps.protocols.tcp = true;
        }
        caps.protocols.http = true;
        caps.public_ingress = true;
        caps.route_api = Some("ingress".into());
        caps.logs = false;
        caps.exec = false;
        caps.metrics = false;
        caps.jobs = false;
        caps
    }

    async fn plan(
        &self,
        _cx: &TargetCx,
        target: &TargetRow,
        desired: &Workload,
        observed: &Observed,
    ) -> Result<Plan, TargetError> {
        let p = self.place(target, &observed.subject).await?;
        let mut hand_step = None;
        if p.target.layout == FLEET_V1 && fleet_attach::cluster_of(desired).is_some() {
            let base = self.head(&p).await?;
            hand_step = self.attach_change(&p, target, &base, desired).await?.1;
        } else if p.target.layout == FLEET_V1 {
            operator_free(desired, &p.cx)?;
            self.fleet_files(&p, &observed.subject, None).await?;
        } else {
            self.flat_files(&p, target, &observed.subject, desired)
                .await?;
        }
        let mut plan = Plan::diff(desired, observed);
        crate::adapter::warn_stop_first(desired, &mut plan);
        // The roles the shared cluster lacks, which a person adds once the change is merged.
        plan.warnings.extend(hand_step);
        Ok(plan)
    }

    async fn apply(
        &self,
        cx: &TargetCx,
        target: &TargetRow,
        plan: &Plan,
        key: IdempotencyKey,
    ) -> Result<Applied, TargetError> {
        let replayed = self
            .propose(
                target,
                &plan.subject,
                Some(&plan.desired),
                cx.release.as_deref(),
                &key,
                &plan.summary(),
            )
            .await?;
        Ok(Applied {
            changed: if replayed {
                Vec::new()
            } else {
                plan.lines()
                    .filter(|c| c.action != PlanAction::Noop)
                    .map(|c| c.name.clone())
                    .collect()
            },
            replayed,
        })
    }

    /// Spec 035 / H14: a flat target's files go to the namespace of the resource's
    /// environment, where a database it writes answers; the fleet's layout says nothing.
    async fn service_namespace(
        &self,
        target: &TargetRow,
        subject: &Subject,
    ) -> Result<Option<String>, TargetError> {
        let deps = self.deps()?;
        let found = gitops::by_target(&deps.pool, &target.id)
            .await
            .map_err(transient)?;
        Ok(found.filter(|t| t.layout != FLEET_V1).map(|_| {
            names::namespace_name(
                &subject.project,
                &subject.environment,
                subject.instance.as_deref(),
                None,
            )
        }))
    }

    async fn observe(
        &self,
        cx: &TargetCx,
        target: &TargetRow,
        subject: &Subject,
    ) -> Result<Observed, TargetError> {
        let p = self.place(target, subject).await?;
        for mut row in self.history(&target.id, subject).await? {
            self.refresh(&p, &mut row).await?;
            // A rollout must not fall through to a previously merged proposal of the same
            // workload after the reviewer closes this one. Ordinary observations still find
            // what is live. Older proposals, operator and fleet files carry a workload hash.
            if let Some(expected) = &cx.release
                && row.release.starts_with("rel_")
            {
                if &row.release != expected {
                    return Err(TargetError::Invalid(format!(
                        "the latest GitOps proposal names a different release than {expected}"
                    )));
                }
                if !matches!(row.state.as_str(), "open" | "merged") {
                    return Err(TargetError::Invalid(format!(
                        "the GitOps proposal for {expected} was {} and not merged",
                        row.state
                    )));
                }
            }
            match row.state.as_str() {
                "open" if !row.workload.is_empty() => {
                    let message = format!(
                        "#{} {}",
                        row.number.unwrap_or_default(),
                        row.url.as_deref().unwrap_or(&row.branch)
                    );
                    return Ok(seen(
                        subject,
                        &row.workload,
                        ProcessState::Pending,
                        &[condition(PROPOSED, message)],
                    ));
                }
                "merged" if row.workload.is_empty() => {
                    return Ok(Observed::absent(subject.clone()));
                }
                "merged" => return self.merged(&p, subject, &row).await,
                // A closed or superseded proposal changed nothing: look further back.
                _ => {}
            }
        }
        Ok(Observed::absent(subject.clone()))
    }

    async fn logs(
        &self,
        _cx: &TargetCx,
        _target: &TargetRow,
        _subject: &Subject,
        _query: LogQuery,
    ) -> Result<LogStream, TargetError> {
        Err(TargetError::unsupported("logs"))
    }

    async fn exec(
        &self,
        _cx: &TargetCx,
        _target: &TargetRow,
        _subject: &Subject,
        _request: ExecRequest,
    ) -> Result<ExecSession, TargetError> {
        Err(TargetError::unsupported("exec"))
    }

    async fn metrics(
        &self,
        _cx: &TargetCx,
        _target: &TargetRow,
        _subject: &Subject,
        _query: MetricsQuery,
    ) -> Result<MetricSeries, TargetError> {
        Err(TargetError::unsupported("metrics"))
    }

    async fn destroy(
        &self,
        _cx: &TargetCx,
        target: &TargetRow,
        subject: &Subject,
        key: IdempotencyKey,
    ) -> Result<(), TargetError> {
        self.propose(
            target,
            subject,
            None,
            None,
            &key,
            "Remove the resource's files.",
        )
        .await
        .map(|_| ())
    }

    /// Closes the subject's open change request with `why` and marks its proposal `superseded`
    /// (decision 28): its rollout ended before it was merged. A proposal merged meanwhile was
    /// delivered and is left to the rollout's undo (`false`).
    async fn withdraw(
        &self,
        cx: &TargetCx,
        target: &TargetRow,
        subject: &Subject,
        why: &str,
    ) -> Result<bool, TargetError> {
        let p = self.place(target, subject).await?;
        let Some(mut row) = self
            .history(&target.id, subject)
            .await?
            .into_iter()
            .find(|r| r.state == "open" || cx.release.as_ref() == Some(&r.release))
        else {
            return Ok(false);
        };
        self.refresh(&p, &mut row).await?;
        // A reviewer already rejected this proposal, or a later rollout has taken its place.
        // Do not close another release or propose an undo for files that never reached main.
        if let Some(expected) = &cx.release
            && row.release.starts_with("rel_")
            && (&row.release != expected || matches!(row.state.as_str(), "closed" | "superseded"))
        {
            return Ok(true);
        }
        if row.state != "open" {
            return Ok(false);
        }
        if let Some(number) = row.number.and_then(|n| u64::try_from(n).ok()) {
            // A change request merged between the look and the close is a conflict: the step
            // runs again and finds it merged.
            p.writer
                .close_change_request(&p.wcx, &p.repo, number, why)
                .await
                .map_err(host)?;
        }
        sqlx::query(
            "UPDATE p_kubernetes.proposals SET state = 'superseded', ended_at = now()
              WHERE id = $1 AND state = 'open'",
        )
        .bind(&row.id)
        .execute(&self.deps()?.pool)
        .await
        .map_err(transient)?;
        Ok(true)
    }

    async fn export(
        &self,
        _cx: &TargetCx,
        target: &TargetRow,
        subject: &Subject,
    ) -> Result<ExportArtifacts, TargetError> {
        let mut p = self.place(target, subject).await?;
        let latest = self
            .history(&target.id, subject)
            .await?
            .into_iter()
            .find(|r| !r.workload.is_empty())
            .ok_or_else(|| TargetError::Invalid("nothing was proposed for this resource".into()))?;
        let workload: Workload = serde_json::from_str(&latest.workload).map_err(transient)?;
        if latest.release.starts_with("rel_") {
            p.cx.release = Some(latest.release);
        }
        // A `fleet-v1` target's files are the render's, named from the repository's root.
        let (files, folder) =
            if p.target.layout == FLEET_V1 && fleet_attach::cluster_of(&workload).is_some() {
                let root = fleet_path(&p.target.path, fleet_attach::FOLDER);
                let (store, location) = self.store_of(target, "attach_secret_store")?;
                let files = fleet_attach::files(
                    &workload,
                    &fleet_attach::Store {
                        name: &store,
                        location: &location,
                    },
                )
                .map_err(TargetError::Invalid)?;
                (
                    files
                        .into_iter()
                        .map(|(name, text)| (format!("{root}/{name}"), text))
                        .collect(),
                    None,
                )
            } else if p.target.layout == FLEET_V1 {
                operator_free(&workload, &p.cx)?;
                (self.fleet_files(&p, subject, None).await?, None)
            } else {
                let (files, _) = self.flat_files(&p, target, subject, &workload).await?;
                (files, Some(p.folder.as_str()))
            };
        let mut artifacts = vec![ExportArtifacts::workload_artifact(&workload)];
        artifacts.extend(files.into_iter().map(|(name, content)| Artifact {
            name: folder.map_or_else(|| name.clone(), |folder| format!("{folder}/{name}")),
            kind: ArtifactKind::Manifest,
            media_type: "application/yaml".to_owned(),
            content: ArtifactContent::Inline(content),
        }));
        Ok(ExportArtifacts { artifacts })
    }
}

impl GitopsAdapter {
    /// A merged proposal: what the observer cluster runs, or `unknown` + `delivered`.
    async fn merged(
        &self,
        p: &Place,
        subject: &Subject,
        row: &Proposal,
    ) -> Result<Observed, TargetError> {
        let delivered = condition(
            DELIVERED,
            format!("merged {}", row.merge_sha.as_deref().unwrap_or("")),
        );
        // A `fleet-v1` app runs in the fleet's own namespace (`<id>-<env>`), which an observer of
        // Ever One's namespaces does not read: it is delivered.
        let observer = p
            .target
            .observer_target_id
            .as_ref()
            .filter(|_| p.target.layout != FLEET_V1);
        let Some(observer) = observer else {
            return Ok(seen(
                subject,
                &row.workload,
                ProcessState::Unknown,
                &[delivered],
            ));
        };
        let deps = self.deps()?;
        let cluster = store::by_target(&deps.pool, observer)
            .await
            .map_err(transient)?
            .ok_or_else(|| TargetError::Invalid(format!("the observer `{observer}` is gone")))?;
        let target = TargetRow::new(&cluster.target_id, TargetKind::Kubernetes, &cluster.name);
        let adapter = crate::adapter::KubernetesTarget::new(Arc::new(crate::connection::Attached(
            self.0.clone(),
        )));
        let mut live = if row.release.starts_with("rel_") {
            let desired = serde_json::from_str(&row.workload).map_err(transient)?;
            adapter
                .observe_proposal(&target, subject, &p.cx.namespace, &row.release, &desired)
                .await?
        } else {
            adapter.observe(&TargetCx::new(), &target, subject).await?
        };
        for process in &mut live.processes {
            process.conditions.push(delivered.clone());
        }
        Ok(live)
    }
}

#[cfg(test)]
mod tests {
    use super::{files_for, host, proposal_id};
    use ever_one_core::OneError;
    use ever_one_deploy_api::workload::{SECRET_REFS_ANNOTATION, Workload};
    use ever_one_deploy_api::workload_target::TargetError;
    use ever_one_k8s_render::standard;
    use serde_json::json;

    /// Proposals written in the same instant get ids of their own, in the form the table documents.
    #[test]
    fn a_proposals_id_is_never_the_time_alone() {
        let ids: std::collections::BTreeSet<String> = (0..10_000).map(|_| proposal_id()).collect();
        assert_eq!(ids.len(), 10_000);
        for id in &ids {
            let ulid = id.strip_prefix("gop_").unwrap();
            assert_eq!(ulid, ulid.to_lowercase(), "{id}");
            assert!(ulid.parse::<ulid::Ulid>().is_ok(), "{id}");
        }
    }

    /// Spec 035 / H14: a workload an operator runs is never written as processes, nor as
    /// the fleet's render: refused there, a render refusal of its objects first.
    #[test]
    fn an_operators_workload_is_never_its_processes() {
        let cx = standard::Context::new(
            "ever-p-production",
            standard::Owner {
                workspace: "ws".into(),
                project: "p".into(),
                environment: "production".into(),
                resource: "res_main".into(),
                instance: None,
            },
        );
        let refs = json!({ "password": { "name": "DB_MAIN_APP_PASSWORD" } }).to_string();
        let workload = Workload {
            cluster_objects: vec![
                json!({ "apiVersion": "postgresql.cnpg.io/v1", "kind": "Cluster",
                        "metadata": { "name": "main" }, "spec": { "instances": 1 } }),
                json!({ "apiVersion": "v1", "kind": "Secret",
                        "metadata": { "name": "main-app",
                                      "annotations": { SECRET_REFS_ANNOTATION: refs } } }),
            ],
            ..Workload::default()
        };
        let Err(TargetError::Invalid(why)) = files_for(&workload, &cx) else {
            panic!("an operator's workload is refused");
        };
        assert!(
            why.starts_with("operator_on_fleet:") && why.contains("mode: attach"),
            "{why}"
        );
        let mut foreign = workload.clone();
        foreign.cluster_objects[0]["metadata"]["namespace"] = json!("elsewhere");
        let Err(TargetError::Invalid(why)) = files_for(&foreign, &cx) else {
            panic!("a render refusal");
        };
        assert!(why.starts_with("cluster_objects/0:"), "{why}");

        // An attached database names the cluster it joins.
        let mut attached = workload.clone();
        for object in &mut attached.cluster_objects {
            object["metadata"]["annotations"][ever_one_deploy_api::workload::ATTACH_ANNOTATION] =
                json!("pg");
        }
        let Err(TargetError::Invalid(why)) = files_for(&attached, &cx) else {
            panic!("an attached database is written only through the fleet's target");
        };
        assert!(
            why.starts_with("attach_refused:") && why.contains("`pg`") && why.contains("fleet-v1"),
            "{why}"
        );
    }

    #[test]
    fn a_moved_branch_may_pass_a_refusal_does_not() {
        assert!(matches!(
            host(OneError::Conflict("moved".into())),
            TargetError::Transient(_)
        ));
        assert!(matches!(
            host(OneError::forbidden("no")),
            TargetError::Invalid(_)
        ));
    }
}
