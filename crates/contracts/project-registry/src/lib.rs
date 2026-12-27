//! `ever-one-project-registry-api` — the seam other plugins use to resolve a project (rule R70: one
//! resolver, slug validated first, not-found outside the workspace).
//!
//! `projects` provides the implementation and installs it into the shared [`ProjectDirectory`]
//! slot at `init`; `console`, `deployments`, `logs`, `secrets`… resolve through it and never
//! depend on the `projects` plugin itself (constitution I).

use std::sync::{Arc, PoisonError, RwLock};

use async_trait::async_trait;
use ever_one_core::{AccountId, OneError, Principal, SlotBinding, WorkspaceId};
use serde::Serialize;
use serde_json::Value;

/// What other plugins may know about a project.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ProjectRef {
    /// Id.
    pub id: String,
    /// Workspace.
    pub workspace: WorkspaceId,
    /// Slug.
    pub slug: String,
    /// Name.
    pub name: String,
    /// Git host.
    pub provider: String,
    /// Repo owner.
    pub owner: String,
    /// Repo name.
    pub repo: String,
    /// Tracked branch.
    pub branch: String,
    /// `active`, `dangling`, `archived`, `provisioning`.
    pub status: String,
    /// The account that created the project: platform-initiated work on its repository (a
    /// re-bake from the watch) reads it as this person.
    pub created_by: Option<AccountId>,
    /// `zero` (bound to a data repo; every project before spec 022) or `app` (no data repo: its
    /// resources name their own sources, spec 022 / H01 decision 3).
    pub kind: String,
    /// `key=value` labels (spec 044 / H23 decision 7): what `project.labels.<key>` in an access
    /// condition reads.
    pub labels: std::collections::BTreeMap<String, String>,
}

impl ProjectRef {
    /// Whether the project is bound to an Ever Zero data repo (Git-first, constitution III).
    #[must_use]
    pub fn is_zero(&self) -> bool {
        self.kind != "app"
    }

    /// The project's access scope (spec 044 / H23 decision 9): what a role binding on the
    /// project, or a condition on its labels, is checked against for an object that belongs to
    /// the project as a whole (a domain attached to it, its logs).
    #[must_use]
    pub fn access_scope(&self) -> ever_one_core::AccessScope {
        ever_one_core::AccessScope {
            project: Some(self.id.clone()),
            project_slug: Some(self.slug.clone()),
            labels: self.labels.clone(),
            project_labels: self.labels.clone(),
            ..ever_one_core::AccessScope::default()
        }
    }
}

/// A configuration file the platform reads and writes, in Git, as the person (R56).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ConfigFile {
    /// The workspace registry's `ever.yml` (team defaults).
    Workspace,
    /// A project's entry in the workspace registry, `projects/<name>.yml` (`deploy.domains`).
    ProjectEntry,
    /// The project data repository's own `ever.yml` (`secrets.provider`, `sandbox`, `plugins`):
    /// the file the framework reads.
    ProjectConfig,
}

/// What a config write did.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(tag = "status", rename_all = "kebab-case")]
pub enum ConfigWrite {
    /// Committed as this sha.
    Committed {
        /// The commit.
        sha: String,
    },
    /// The file already said this.
    Unchanged,
    /// Not written now (no registry connected, no Git connection, entry missing); the platform's
    /// copy is the record until the next sync.
    Deferred {
        /// `not-provisioned`, `no-token`, `entry-missing`.
        reason: String,
    },
}

/// Resolves projects.
#[async_trait]
pub trait Projects: Send + Sync {
    /// The project `slug` in `workspace`, `None` when there is none (never one from elsewhere).
    ///
    /// # Errors
    /// Storage failures.
    async fn resolve(
        &self,
        workspace: WorkspaceId,
        slug: &str,
    ) -> Result<Option<ProjectRef>, OneError>;

    /// A project by id, whatever its workspace (for jobs that carry an id).
    ///
    /// # Errors
    /// Storage failures.
    async fn by_id(&self, id: &str) -> Result<Option<ProjectRef>, OneError>;

    /// Every project of a workspace (archived included), for team-wide views.
    ///
    /// # Errors
    /// Storage failures.
    async fn list(&self, workspace: WorkspaceId) -> Result<Vec<ProjectRef>, OneError>;

    /// A page of every project of the installation, ordered by id, after `after` (for backfills
    /// in other plugins). The default answers nothing, so a provider written before it compiles.
    ///
    /// # Errors
    /// Storage failures.
    async fn page(&self, after: Option<&str>, limit: usize) -> Result<Vec<ProjectRef>, OneError> {
        let _ = (after, limit);
        Ok(Vec::new())
    }

    /// The project of `workspace` whose slug `name` makes, created as an app project (no
    /// repository, spec 022 / H01 decision 3) when there is none, as `principal` (spec 080 / H59:
    /// adopted things go to "Imported"). Two callers at once get the same project. Not provided by
    /// default.
    ///
    /// # Errors
    /// [`OneError::NotConfigured`] by default; the provider's: a name without letters or digits,
    /// a principal that is not a signed-in account or not a member of the workspace (forbidden),
    /// storage failures.
    async fn ensure_app(
        &self,
        workspace: WorkspaceId,
        name: &str,
        principal: &Principal,
    ) -> Result<ProjectRef, OneError> {
        let _ = (workspace, name, principal);
        Err(OneError::NotConfigured(
            "this project registry cannot create projects for other plugins".into(),
        ))
    }

    /// Reads a config file as JSON, `None` when it does not exist (or there is no registry).
    ///
    /// # Errors
    /// Host failures; a file that is not valid YAML.
    async fn read_config(
        &self,
        workspace: WorkspaceId,
        project: Option<&ProjectRef>,
        file: ConfigFile,
        actor: AccountId,
    ) -> Result<Option<Value>, OneError>;

    /// Deep-merges `patch` into a config file and commits it as `actor` (read-merge, R8: keys the
    /// patch does not name are kept; a JSON `null` removes a key). A concurrent change is retried
    /// once, then reported as a conflict — never overwritten.
    ///
    /// # Errors
    /// Host failures, conflicts.
    async fn patch_config(
        &self,
        workspace: WorkspaceId,
        project: Option<&ProjectRef>,
        file: ConfigFile,
        actor: AccountId,
        patch: &Value,
    ) -> Result<ConfigWrite, OneError>;
}

/// The shared slot the provider fills. The server binds each plugin's copy
/// ([`ProjectDirectory::bound_to`]); only the root's copy and the providing plugin's install the
/// provider.
#[derive(Clone, Default)]
pub struct ProjectDirectory {
    inner: Arc<RwLock<Option<Arc<dyn Projects>>>>,
    binding: SlotBinding,
}

impl std::fmt::Debug for ProjectDirectory {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ProjectDirectory").finish_non_exhaustive()
    }
}

impl ProjectDirectory {
    /// An empty slot.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// A copy of this slot (the same provider, installed or not) bound to `plugin`, which does
    /// not provide it: its `install` is refused. The server binds each plugin's copy from the
    /// root's.
    ///
    /// # Errors
    /// `not-the-root` (forbidden) when this copy is bound already.
    pub fn bound_to(&self, plugin: &'static str) -> Result<Self, OneError> {
        Ok(Self {
            inner: Arc::clone(&self.inner),
            binding: self.binding.bind("project directory", plugin, false)?,
        })
    }

    /// [`Self::bound_to`] for the plugin that provides the project directory: its copy may also
    /// install the provider.
    ///
    /// # Errors
    /// `not-the-root` (forbidden) when this copy is bound already.
    pub fn bound_as_provider(&self, plugin: &'static str) -> Result<Self, OneError> {
        Ok(Self {
            inner: Arc::clone(&self.inner),
            binding: self.binding.bind("project directory", plugin, true)?,
        })
    }

    /// Installs the provider, through the root's copy or the providing plugin's only: every copy
    /// shares it, so any other plugin's would replace it for every plugin.
    ///
    /// # Errors
    /// `not-the-provider` (forbidden) through another plugin's copy; the provider is unchanged.
    pub fn install(&self, projects: Arc<dyn Projects>) -> Result<(), OneError> {
        self.binding.may_install("project directory")?;
        *self.inner.write().unwrap_or_else(PoisonError::into_inner) = Some(projects);
        Ok(())
    }

    /// Whether a provider is installed.
    #[must_use]
    pub fn is_installed(&self) -> bool {
        self.inner
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .is_some()
    }

    /// Resolves a slug in a workspace.
    ///
    /// # Errors
    /// [`OneError::NotConfigured`] without a provider; [`OneError::NotFound`] when absent.
    pub async fn resolve(
        &self,
        workspace: WorkspaceId,
        slug: &str,
    ) -> Result<ProjectRef, OneError> {
        if !valid_slug(slug) {
            return Err(OneError::not_found("project"));
        }
        let provider = self.provider()?;
        provider
            .resolve(workspace, slug)
            .await?
            .ok_or_else(|| OneError::not_found("project"))
    }

    /// A project by id.
    ///
    /// # Errors
    /// As [`ProjectDirectory::resolve`].
    pub async fn by_id(&self, id: &str) -> Result<ProjectRef, OneError> {
        self.provider()?
            .by_id(id)
            .await?
            .ok_or_else(|| OneError::not_found("project"))
    }

    /// Every project of a workspace.
    ///
    /// # Errors
    /// As [`Projects::list`]; [`OneError::NotConfigured`] without a provider.
    pub async fn list(&self, workspace: WorkspaceId) -> Result<Vec<ProjectRef>, OneError> {
        self.provider()?.list(workspace).await
    }

    /// A page of every project of the installation (see [`Projects::page`]).
    ///
    /// # Errors
    /// As [`Projects::page`]; [`OneError::NotConfigured`] without a provider.
    pub async fn page(
        &self,
        after: Option<&str>,
        limit: usize,
    ) -> Result<Vec<ProjectRef>, OneError> {
        self.provider()?.page(after, limit).await
    }

    /// The app project `name` makes, created when missing (see [`Projects::ensure_app`]).
    ///
    /// # Errors
    /// As [`Projects::ensure_app`]; [`OneError::NotConfigured`] without a provider.
    pub async fn ensure_app(
        &self,
        workspace: WorkspaceId,
        name: &str,
        principal: &Principal,
    ) -> Result<ProjectRef, OneError> {
        self.provider()?
            .ensure_app(workspace, name, principal)
            .await
    }

    /// Reads a config file (see [`Projects::read_config`]).
    ///
    /// # Errors
    /// As [`Projects::read_config`]; [`OneError::NotConfigured`] without a provider.
    pub async fn read_config(
        &self,
        workspace: WorkspaceId,
        project: Option<&ProjectRef>,
        file: ConfigFile,
        actor: AccountId,
    ) -> Result<Option<Value>, OneError> {
        self.provider()?
            .read_config(workspace, project, file, actor)
            .await
    }

    /// Patches a config file (see [`Projects::patch_config`]).
    ///
    /// # Errors
    /// As [`Projects::patch_config`]; [`OneError::NotConfigured`] without a provider.
    pub async fn patch_config(
        &self,
        workspace: WorkspaceId,
        project: Option<&ProjectRef>,
        file: ConfigFile,
        actor: AccountId,
        patch: &Value,
    ) -> Result<ConfigWrite, OneError> {
        self.provider()?
            .patch_config(workspace, project, file, actor, patch)
            .await
    }

    fn provider(&self) -> Result<Arc<dyn Projects>, OneError> {
        self.inner
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
            .ok_or_else(|| OneError::NotConfigured("no project registry is installed".into()))
    }
}

/// What a project still holds for one plugin: how many live things, by kind. Counts only, never
/// names: the person deleting the project may not be allowed to read them.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct Holding {
    /// What is held, one of them (`resource`).
    pub noun: &'static str,
    /// How many of each kind (`app` → 2), by kind.
    pub kinds: std::collections::BTreeMap<String, u64>,
}

impl Holding {
    /// How many things in all.
    #[must_use]
    pub fn total(&self) -> u64 {
        self.kinds.values().sum()
    }

    /// For a person: `3 resources (2 app, 1 postgres)`.
    #[must_use]
    pub fn phrase(&self) -> String {
        let total = self.total();
        let kinds: Vec<String> = self
            .kinds
            .iter()
            .map(|(kind, n)| format!("{n} {kind}"))
            .collect();
        format!(
            "{total} {}{} ({})",
            self.noun,
            if total == 1 { "" } else { "s" },
            kinds.join(", ")
        )
    }
}

/// Something that keeps things in projects and can say what a project still holds for it (the
/// `resources` plugin: its live resources).
#[async_trait]
pub trait ProjectHolder: Send + Sync {
    /// What this plugin still keeps live in `project` of `workspace`; empty kinds when nothing.
    /// An early answer: nothing stops a new thing from being added right after it.
    ///
    /// # Errors
    /// Storage failures.
    async fn holds(&self, workspace: WorkspaceId, project: &str) -> Result<Holding, OneError>;

    /// The same count, taken once nothing new can be added to `project` in this plugin, and kept
    /// so until the returned [`ProjectHold`] is released (in a transaction of the holder's own,
    /// so the deleting plugin waits for no connection of this plugin's while it holds it).
    /// Whatever was being added when this was asked is counted; whatever is added after the
    /// release asks the project again, and finds it gone if its deletion committed first.
    ///
    /// # Errors
    /// Storage failures.
    async fn hold(
        &self,
        workspace: WorkspaceId,
        project: &str,
    ) -> Result<(Holding, Box<dyn ProjectHold>), OneError>;
}

/// A project held by one [`ProjectHolder`] against new things. Dropped without
/// [`release`](ProjectHold::release), it is let go when its connection goes back to its pool.
#[async_trait]
pub trait ProjectHold: Send {
    /// Lets new things be added again (they ask the project first).
    async fn release(self: Box<Self>);
}

/// Every holder's [`ProjectHold`] on one project, with what each holds ([`ProjectHolders::hold`]).
pub struct ProjectHolds {
    held: Vec<Holding>,
    holds: Vec<Box<dyn ProjectHold>>,
}

impl std::fmt::Debug for ProjectHolds {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ProjectHolds")
            .field("held", &self.held)
            .finish_non_exhaustive()
    }
}

impl ProjectHolds {
    /// One entry per holder that holds something; empty when the project holds nothing.
    #[must_use]
    pub fn held(&self) -> &[Holding] {
        &self.held
    }

    /// Lets every holder go (after the project's deletion committed, or was refused).
    pub async fn release(self) {
        for hold in self.holds {
            hold.release().await;
        }
    }
}

/// Who keeps things in projects: every plugin that does registers here, and the plugin that
/// deletes a project asks before it does (spec 022 / H01, Q-H01-9: a project is not deleted from
/// under what it holds). Nobody registered: nothing is held.
#[derive(Clone, Default)]
pub struct ProjectHolders {
    inner: Arc<RwLock<Vec<Arc<dyn ProjectHolder>>>>,
}

impl std::fmt::Debug for ProjectHolders {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ProjectHolders").finish_non_exhaustive()
    }
}

impl ProjectHolders {
    /// Nobody registered.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Adds a plugin that keeps things in projects.
    pub fn register(&self, holder: Arc<dyn ProjectHolder>) {
        self.inner
            .write()
            .unwrap_or_else(PoisonError::into_inner)
            .push(holder);
    }

    /// How many plugins registered (a composition test checks the resource model's is there, since
    /// a registry nobody fills answers "holds nothing").
    #[must_use]
    pub fn len(&self) -> usize {
        self.inner
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .len()
    }

    /// Whether nobody registered.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// What `project` still holds, one entry per holder that holds something; empty when it holds
    /// nothing.
    ///
    /// # Errors
    /// A holder's storage failure: an unknown answer is never read as "empty".
    pub async fn of(
        &self,
        workspace: WorkspaceId,
        project: &str,
    ) -> Result<Vec<Holding>, OneError> {
        let holders = self
            .inner
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .clone();
        let mut held = Vec::new();
        for holder in holders {
            let holding = holder.holds(workspace, project).await?;
            if holding.total() > 0 {
                held.push(holding);
            }
        }
        Ok(held)
    }

    /// Holds `project` in every holder ([`ProjectHolder::hold`]) and says what it holds then. The
    /// deleting plugin removes the project only when [`ProjectHolds::held`] is empty, commits, and
    /// then releases; a refusal releases at once.
    ///
    /// # Errors
    /// A holder's storage failure (the holds already taken are released first).
    pub async fn hold(
        &self,
        workspace: WorkspaceId,
        project: &str,
    ) -> Result<ProjectHolds, OneError> {
        let holders = self
            .inner
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .clone();
        let mut taken = ProjectHolds {
            held: Vec::new(),
            holds: Vec::new(),
        };
        for holder in holders {
            match holder.hold(workspace, project).await {
                Ok((holding, hold)) => {
                    if holding.total() > 0 {
                        taken.held.push(holding);
                    }
                    taken.holds.push(hold);
                }
                Err(error) => {
                    taken.release().await;
                    return Err(error);
                }
            }
        }
        Ok(taken)
    }
}

/// Project names no project may take while One's dev and stage share the sites zone with
/// production (`ever.app`, with Ever Works' managed Apps): production's hosts are
/// `one-<project>.<zone>` and `one-<project>-<ref>.<zone>`, dev's and stage's
/// `one-dev-<project>…` and `one-stage-<project>…`. So `dev` and `stage` are refused, every name
/// starting `dev-` or `stage-` ([`ZONE_RESERVED_PREFIXES`]), and `www` (a zone's own website).
pub const ZONE_RESERVED_NAMES: [&str; 3] = ["www", "dev", "stage"];

/// The label prefixes of One's own dev and stage installations ([`ZONE_RESERVED_NAMES`]).
pub const ZONE_RESERVED_PREFIXES: [&str; 2] = ["dev-", "stage-"];

/// Whether a project name would take a host of another installation on the shared zone: as a
/// DNS label (lower case, every run of other characters one `-`), it is one of
/// [`ZONE_RESERVED_NAMES`] or starts with one of [`ZONE_RESERVED_PREFIXES`].
#[must_use]
pub fn zone_clash(name: &str) -> bool {
    let mut label = String::with_capacity(name.len());
    for c in name.chars() {
        if c.is_ascii_alphanumeric() {
            label.push(c.to_ascii_lowercase());
        } else if !label.is_empty() && !label.ends_with('-') {
            label.push('-');
        }
    }
    let label = label.trim_end_matches('-');
    ZONE_RESERVED_NAMES.contains(&label)
        || ZONE_RESERVED_PREFIXES.iter().any(|p| label.starts_with(p))
}

/// R70: a slug is checked before any query.
#[must_use]
pub fn valid_slug(slug: &str) -> bool {
    !slug.is_empty()
        && slug.len() <= 120
        && slug
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'.' | b'_'))
}

#[cfg(test)]
#[allow(clippy::unwrap_used, reason = "assertions in tests are the point")]
mod tests {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};

    use async_trait::async_trait;
    use ever_one_core::{AccountId, OneError, WorkspaceId};
    use serde_json::Value;

    use super::{ConfigFile, ConfigWrite, ProjectDirectory, ProjectRef, Projects};

    /// A provider that knows no project.
    struct Nobody;

    #[async_trait]
    impl Projects for Nobody {
        async fn resolve(&self, _: WorkspaceId, _: &str) -> Result<Option<ProjectRef>, OneError> {
            Ok(None)
        }

        async fn by_id(&self, _: &str) -> Result<Option<ProjectRef>, OneError> {
            Ok(None)
        }

        async fn list(&self, _: WorkspaceId) -> Result<Vec<ProjectRef>, OneError> {
            Ok(Vec::new())
        }

        async fn read_config(
            &self,
            _: WorkspaceId,
            _: Option<&ProjectRef>,
            _: ConfigFile,
            _: AccountId,
        ) -> Result<Option<Value>, OneError> {
            Ok(None)
        }

        async fn patch_config(
            &self,
            _: WorkspaceId,
            _: Option<&ProjectRef>,
            _: ConfigFile,
            _: AccountId,
            _: &Value,
        ) -> Result<ConfigWrite, OneError> {
            Err(OneError::NotConfigured("nobody".into()))
        }
    }

    /// A bound copy of the project directory is never bound again, another plugin's copy cannot
    /// install, and the providing plugin's copy and the root's can.
    #[test]
    fn the_directory_is_bound_once_and_filled_by_its_provider_only() {
        let not = |got: Result<(), OneError>, code: &str| {
            assert!(
                matches!(&got, Err(OneError::Forbidden(why)) if why.starts_with(code)),
                "{code}: {got:?}"
            );
        };
        let root = ProjectDirectory::new();
        let teams = root.bound_to("teams").unwrap();
        let projects = root.bound_as_provider("projects").unwrap();
        for copy in [&teams, &projects] {
            not(copy.bound_to("discovery").map(|_| ()), "not-the-root");
            not(copy.bound_as_provider("teams").map(|_| ()), "not-the-root");
        }
        not(teams.install(Arc::new(Nobody)), "not-the-provider");
        assert!(
            !root.is_installed(),
            "another plugin's copy installed nothing"
        );
        projects.install(Arc::new(Nobody)).unwrap();
        assert!(teams.is_installed(), "the provider's, for every copy");
        root.install(Arc::new(Nobody)).unwrap();
    }

    /// A holder with a fixed answer, or a failure; it counts the holds it let go.
    struct Fixed(Result<super::Holding, String>, Arc<AtomicUsize>);

    struct Counted(Arc<AtomicUsize>);

    #[async_trait]
    impl super::ProjectHold for Counted {
        async fn release(self: Box<Self>) {
            self.0.fetch_add(1, Ordering::SeqCst);
        }
    }

    #[async_trait]
    impl super::ProjectHolder for Fixed {
        async fn holds(&self, _: WorkspaceId, _: &str) -> Result<super::Holding, OneError> {
            self.0.clone().map_err(OneError::internal)
        }

        async fn hold(
            &self,
            workspace: WorkspaceId,
            project: &str,
        ) -> Result<(super::Holding, Box<dyn super::ProjectHold>), OneError> {
            let holding = self.holds(workspace, project).await?;
            Ok((holding, Box::new(Counted(self.1.clone()))))
        }
    }

    fn holding(kinds: &[(&str, u64)]) -> super::Holding {
        super::Holding {
            noun: "resource",
            kinds: kinds.iter().map(|(k, n)| ((*k).to_owned(), *n)).collect(),
        }
    }

    /// Spec 022 / H01, Q-H01-9: what a project holds is said in counts by kind; a holder that
    /// holds nothing is left out, and one that cannot answer fails the question (never "empty").
    #[tokio::test]
    async fn a_projects_holders_answer_counts_by_kind_and_a_failure_is_not_empty() {
        let ws = WorkspaceId::new();
        let released = Arc::new(AtomicUsize::new(0));
        let holders = super::ProjectHolders::new();
        assert!(holders.is_empty());
        assert!(holders.of(ws, "prj_1").await.unwrap().is_empty(), "nobody");
        assert!(holders.hold(ws, "prj_1").await.unwrap().held().is_empty());
        holders.register(Arc::new(Fixed(Ok(holding(&[])), released.clone())));
        assert_eq!(holders.len(), 1, "one registered");
        assert_eq!(holders.clone().len(), 1, "a clone shares the registry");
        assert!(holders.of(ws, "prj_1").await.unwrap().is_empty(), "empty");
        holders.register(Arc::new(Fixed(
            Ok(holding(&[("postgres", 1), ("app", 2)])),
            released.clone(),
        )));
        let held = holders.of(ws, "prj_1").await.unwrap();
        assert_eq!(held.len(), 1);
        assert_eq!(held[0].phrase(), "3 resources (2 app, 1 postgres)");
        assert_eq!(holding(&[("app", 1)]).phrase(), "1 resource (1 app)");

        // Held: the same answer, and every holder's hold, the empty one's too, is let go.
        let holds = holders.hold(ws, "prj_1").await.unwrap();
        assert_eq!(holds.held(), held.as_slice());
        holds.release().await;
        assert_eq!(released.load(Ordering::SeqCst), 2);

        // A holder that cannot answer fails both, and the holds taken before it are let go.
        holders.register(Arc::new(Fixed(Err("down".into()), released.clone())));
        assert!(holders.of(ws, "prj_1").await.is_err());
        assert!(holders.hold(ws, "prj_1").await.is_err());
        assert_eq!(released.load(Ordering::SeqCst), 4);
    }

    #[test]
    fn slugs_are_checked_first() {
        assert!(super::valid_slug("acme-careers"));
        assert!(!super::valid_slug("../x"));
        assert!(!super::valid_slug(""));
        assert!(!super::valid_slug("a b"));
    }

    #[test]
    fn names_that_clash_on_the_shared_zone() {
        for name in [
            "www", "dev", "stage", "Dev", "dev-shop", "dev_shop", "stage-x", "DEV.site",
        ] {
            assert!(super::zone_clash(name), "{name}");
        }
        for name in [
            "devtools",
            "staged",
            "my-dev",
            "wwww",
            "acme-careers",
            "stage2",
        ] {
            assert!(!super::zone_clash(name), "{name}");
        }
    }
}
