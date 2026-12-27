//! `vcs-conformance` (spec 029 / H08 decision 6, A-H08-2): the scenarios every Git host provider
//! runs, against the fake first and then against each real host (CI containers, recorded
//! fixtures, the live tier).
//!
//! A provider crate implements [`ScriptedHost`] for its host: something that can create
//! repositories, commit and tag on it directly (an in-memory host for the fake, the host's API for
//! a container) and hand out a [`SourceCx`] whose credential reads them. Then it expands
//! [`vcs_conformance!`](crate::vcs_conformance) in its tests, which generates one test per
//! scenario; a factory that answers `None` (no container, no credentials) skips them with a
//! notice (R144).
//!
//! Scenarios answer `Err(why)` instead of panicking, so a failure names the provider and the step.

pub mod model;

use std::sync::Arc;

use async_trait::async_trait;
use time::OffsetDateTime;

use crate::source::{CLONE_TTL_MAX, CloneAuth, CommitState, CommitStatus, SourceCx, TreeKind};
use crate::{RepoRef, VcsProvider};

/// What a scenario failed with.
pub type Outcome = Result<(), String>;

/// A host a scenario can script.
#[async_trait]
pub trait ScriptedHost: Send + Sync {
    /// The provider under test.
    fn provider(&self) -> Arc<dyn VcsProvider>;

    /// A context whose credential reads every repository this host creates.
    fn cx(&self) -> SourceCx;

    /// Creates a repository whose default branch `main` holds `files` (path, content) in one
    /// commit. Names are unique per call (the scenario adds a random suffix).
    async fn create_repo(&self, name: &str, files: &[(&str, &str)]) -> Result<RepoRef, String>;

    /// Commits `changes` (`None` deletes the path) with `message` on `branch` (created from
    /// `main` when absent); the new head.
    async fn commit(
        &self,
        repo: &RepoRef,
        branch: &str,
        changes: &[(&str, Option<&str>)],
        message: &str,
    ) -> Result<String, String>;

    /// Creates the tag `name` at `sha`.
    async fn tag(&self, repo: &RepoRef, name: &str, sha: &str) -> Result<(), String>;

    /// Opens a pull request from `head` into `main`, written by someone other than the
    /// provider's account; its number. [`UNSCRIPTED`] when this host cannot (the feedback
    /// scenario then has nothing to comment on, and passes).
    async fn open_pull(&self, _repo: &RepoRef, _head: &str) -> Result<u64, String> {
        Err(UNSCRIPTED.to_owned())
    }

    /// The newest status per context on commit `sha`, as `(context, state, target_url)` with the
    /// state as the contract says it (`pending`, `success`, `failure`, `error`).
    async fn statuses(
        &self,
        _repo: &RepoRef,
        _sha: &str,
    ) -> Result<Vec<(String, String, Option<String>)>, String> {
        Err(UNSCRIPTED.to_owned())
    }

    /// The bodies of pull request `number`'s comments, oldest first.
    async fn comments(&self, _repo: &RepoRef, _number: u64) -> Result<Vec<String>, String> {
        Err(UNSCRIPTED.to_owned())
    }
}

/// What a [`ScriptedHost`] answers for something it cannot script.
pub const UNSCRIPTED: &str = "this host does not script it";

/// A provider that does not propose changes answers `unsupported` (`NotConfigured`).
fn unsupported_here(e: &ever_one_core::OneError) -> bool {
    matches!(e, ever_one_core::OneError::NotConfigured(_))
}

/// A name's end no other name has: the time keeps runs apart, the count the names of one run.
fn suffix() -> String {
    static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let nanos = OffsetDateTime::now_utc().unix_timestamp_nanos();
    let count = NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    format!("{:010x}{count:x}", nanos.rem_euclid(1 << 40))
}

fn fail(provider: &str, step: &str, why: impl std::fmt::Display) -> String {
    format!("[{provider}] {step}: {why}")
}

/// Branches and tags resolve to their commits; an unknown ref resolves to nothing.
///
/// # Errors
/// What the provider got wrong.
pub async fn resolves_refs(host: &dyn ScriptedHost) -> Outcome {
    let p = host.provider();
    let id = p.id().to_owned();
    let cx = host.cx();
    let repo = host
        .create_repo(&format!("refs-{}", suffix()), &[("README.md", "# hi\n")])
        .await
        .map_err(|e| fail(&id, "create repo", e))?;
    let first = p
        .resolve_ref(&cx, &repo, "main")
        .await
        .map_err(|e| fail(&id, "resolve main", e))?
        .ok_or_else(|| fail(&id, "resolve main", "no commit"))?;
    let head = host
        .commit(&repo, "main", &[("a.txt", Some("a"))], "add a")
        .await
        .map_err(|e| fail(&id, "commit", e))?;
    for spelling in ["main", "refs/heads/main"] {
        let got = p
            .resolve_ref(&cx, &repo, spelling)
            .await
            .map_err(|e| fail(&id, "resolve after commit", e))?;
        if got.as_deref() != Some(head.as_str()) {
            return Err(fail(&id, spelling, format!("{got:?}, want {head}")));
        }
    }
    host.tag(&repo, "v1.0.0", &first)
        .await
        .map_err(|e| fail(&id, "tag", e))?;
    let tag = p
        .resolve_ref(&cx, &repo, "refs/tags/v1.0.0")
        .await
        .map_err(|e| fail(&id, "resolve tag", e))?;
    if tag.as_deref() != Some(first.as_str()) {
        return Err(fail(&id, "resolve tag", format!("{tag:?}, want {first}")));
    }
    let by_sha = p
        .resolve_ref(&cx, &repo, &first)
        .await
        .map_err(|e| fail(&id, "resolve a commit id", e))?;
    if by_sha.as_deref() != Some(first.as_str()) {
        return Err(fail(&id, "resolve a commit id", format!("{by_sha:?}")));
    }
    let none = p
        .resolve_ref(&cx, &repo, "no-such-branch")
        .await
        .map_err(|e| fail(&id, "resolve unknown", e))?;
    if none.is_some() {
        return Err(fail(&id, "resolve unknown", format!("{none:?}")));
    }
    Ok(())
}

/// Branch and tag listings name what exists.
///
/// # Errors
/// What the provider got wrong.
pub async fn lists_branches_and_tags(host: &dyn ScriptedHost) -> Outcome {
    let p = host.provider();
    let id = p.id().to_owned();
    let cx = host.cx();
    let repo = host
        .create_repo(&format!("list-{}", suffix()), &[("README.md", "x")])
        .await
        .map_err(|e| fail(&id, "create repo", e))?;
    let head = host
        .commit(&repo, "feature/x", &[("f.txt", Some("f"))], "feature")
        .await
        .map_err(|e| fail(&id, "commit on a branch", e))?;
    host.tag(&repo, "v2", &head)
        .await
        .map_err(|e| fail(&id, "tag", e))?;
    let branches = p
        .source_branches(&cx, &repo)
        .await
        .map_err(|e| fail(&id, "branches", e))?;
    for want in ["main", "feature/x"] {
        if !branches.iter().any(|b| b.name == want) {
            return Err(fail(
                &id,
                "branches",
                format!("{want} missing: {branches:?}"),
            ));
        }
    }
    if !branches
        .iter()
        .any(|b| b.name == "feature/x" && b.sha == head)
    {
        return Err(fail(
            &id,
            "branches",
            "feature/x does not point at its head",
        ));
    }
    let tags = p
        .tags(&cx, &repo, 1)
        .await
        .map_err(|e| fail(&id, "tags", e))?;
    if !tags.iter().any(|t| t.name == "v2" && t.sha == head) {
        return Err(fail(&id, "tags", format!("v2 missing: {tags:?}")));
    }
    Ok(())
}

/// The tree lists files and directories under a path, honours the limit, and blobs read back
/// (and refuse past `max_bytes`).
///
/// # Errors
/// What the provider got wrong.
pub async fn lists_trees_and_reads_blobs(host: &dyn ScriptedHost) -> Outcome {
    let p = host.provider();
    let id = p.id().to_owned();
    let cx = host.cx();
    let repo = host
        .create_repo(
            &format!("tree-{}", suffix()),
            &[
                ("README.md", "readme"),
                ("apps/web/package.json", "{}"),
                ("apps/api/Cargo.toml", "[package]"),
            ],
        )
        .await
        .map_err(|e| fail(&id, "create repo", e))?;
    let all = p
        .list_tree(&cx, &repo, "main", "", 100)
        .await
        .map_err(|e| fail(&id, "tree", e))?;
    for (path, kind) in [
        ("README.md", TreeKind::File),
        ("apps", TreeKind::Dir),
        ("apps/web/package.json", TreeKind::File),
    ] {
        if !all.iter().any(|e| e.path == path && e.kind == kind) {
            return Err(fail(
                &id,
                "tree",
                format!("{path} ({kind:?}) missing: {all:?}"),
            ));
        }
    }
    let web = p
        .list_tree(&cx, &repo, "main", "apps/web", 100)
        .await
        .map_err(|e| fail(&id, "tree under a path", e))?;
    if web.iter().any(|e| !e.path.starts_with("apps/web/")) || web.is_empty() {
        return Err(fail(&id, "tree under a path", format!("{web:?}")));
    }
    let capped = p
        .list_tree(&cx, &repo, "main", "", 2)
        .await
        .map_err(|e| fail(&id, "tree limit", e))?;
    if capped.len() > 2 {
        return Err(fail(&id, "tree limit", format!("{} entries", capped.len())));
    }
    let blob = p
        .read_blob(&cx, &repo, "main", "README.md", 1024)
        .await
        .map_err(|e| fail(&id, "blob", e))?;
    if blob.as_deref() != Some(b"readme".as_slice()) {
        return Err(fail(&id, "blob", format!("{blob:?}")));
    }
    match p.read_blob(&cx, &repo, "main", "README.md", 3).await {
        Err(e) if crate::is_too_large(&e) => {}
        other => return Err(fail(&id, "blob over max_bytes", format!("{other:?}"))),
    }
    let absent = p
        .read_blob(&cx, &repo, "main", "nope.txt", 1024)
        .await
        .map_err(|e| fail(&id, "absent blob", e))?;
    if absent.is_some() {
        return Err(fail(&id, "absent blob", "found"));
    }
    Ok(())
}

/// Commits carry their messages; compare names the paths a range touched.
///
/// # Errors
/// What the provider got wrong.
pub async fn reads_commits_and_compares(host: &dyn ScriptedHost) -> Outcome {
    let p = host.provider();
    let id = p.id().to_owned();
    let cx = host.cx();
    let repo = host
        .create_repo(&format!("commits-{}", suffix()), &[("a.txt", "a")])
        .await
        .map_err(|e| fail(&id, "create repo", e))?;
    let base = p
        .resolve_ref(&cx, &repo, "main")
        .await
        .map_err(|e| fail(&id, "resolve", e))?
        .ok_or_else(|| fail(&id, "resolve", "no head"))?;
    let head = host
        .commit(
            &repo,
            "main",
            &[("b.txt", Some("b")), ("a.txt", None)],
            "add b [skip deploy]",
        )
        .await
        .map_err(|e| fail(&id, "commit", e))?;
    let info = p
        .commit(&cx, &repo, &head)
        .await
        .map_err(|e| fail(&id, "commit info", e))?
        .ok_or_else(|| fail(&id, "commit info", "not found"))?;
    if !info.message.contains("[skip deploy]") || info.sha != head {
        return Err(fail(&id, "commit info", format!("{info:?}")));
    }
    let changed = p
        .compare(&cx, &repo, &base, &head)
        .await
        .map_err(|e| fail(&id, "compare", e))?
        .ok_or_else(|| fail(&id, "compare", "unavailable"))?;
    if !changed.added.iter().any(|f| f == "b.txt") || !changed.removed.iter().any(|f| f == "a.txt")
    {
        return Err(fail(&id, "compare", format!("{changed:?}")));
    }
    let missing = p
        .commit(&cx, &repo, &"f".repeat(40))
        .await
        .map_err(|e| fail(&id, "unknown commit", e))?;
    if missing.is_some() {
        return Err(fail(&id, "unknown commit", "found"));
    }
    Ok(())
}

/// A clone credential opens one repository, read-only, for at most 60 minutes (A-H08-6).
///
/// # Errors
/// What the provider got wrong.
pub async fn clone_credentials_are_narrow(host: &dyn ScriptedHost) -> Outcome {
    let p = host.provider();
    let id = p.id().to_owned();
    let cx = host.cx();
    let repo = host
        .create_repo(&format!("clone-{}", suffix()), &[("a.txt", "a")])
        .await
        .map_err(|e| fail(&id, "create repo", e))?;
    let asked = time::Duration::hours(3);
    let before = OffsetDateTime::now_utc();
    let lease = p
        .clone_credential(&cx, &repo, asked)
        .await
        .map_err(|e| fail(&id, "clone credential", e))?;
    if lease.repository != repo.full_name() {
        return Err(fail(
            &id,
            "clone credential scope",
            format!("{} for {}", lease.repository, repo.full_name()),
        ));
    }
    if !lease.read_only {
        return Err(fail(&id, "clone credential", "not read-only"));
    }
    if !lease.url.contains(&repo.repo) {
        return Err(fail(&id, "clone url", lease.url));
    }
    if matches!(lease.auth, CloneAuth::Header { .. }) {
        let Some(expires) = lease.expires_at else {
            return Err(fail(&id, "clone credential", "a token without an expiry"));
        };
        if expires > before + CLONE_TTL_MAX + time::Duration::seconds(30) {
            return Err(fail(
                &id,
                "clone credential ttl",
                format!("expires {expires}, asked {asked}"),
            ));
        }
    }
    Ok(())
}

/// A repository has a stable id, and listing finds it.
///
/// # Errors
/// What the provider got wrong.
pub async fn repositories_have_stable_ids(host: &dyn ScriptedHost) -> Outcome {
    let p = host.provider();
    let id = p.id().to_owned();
    let cx = host.cx();
    let name = format!("ids-{}", suffix());
    let repo = host
        .create_repo(&name, &[("a.txt", "a")])
        .await
        .map_err(|e| fail(&id, "create repo", e))?;
    let one = p
        .repo_info(&cx, &repo)
        .await
        .map_err(|e| fail(&id, "repo info", e))?
        .ok_or_else(|| fail(&id, "repo info", "not found"))?;
    let two = p
        .repo_info(&cx, &repo)
        .await
        .map_err(|e| fail(&id, "repo info again", e))?
        .ok_or_else(|| fail(&id, "repo info again", "not found"))?;
    if one.external_id.is_none() || one.external_id != two.external_id {
        return Err(fail(&id, "repo id", format!("{one:?} / {two:?}")));
    }
    if one.default_branch != "main" {
        return Err(fail(&id, "default branch", one.default_branch));
    }
    let listed = p
        .source_repos(&cx, Some(&name), 1)
        .await
        .map_err(|e| fail(&id, "repo search", e))?;
    if !listed
        .iter()
        .any(|r| r.name.eq_ignore_ascii_case(&repo.repo))
    {
        return Err(fail(&id, "repo search", format!("{listed:?}")));
    }
    let gone = RepoRef {
        host: repo.host.clone(),
        owner: repo.owner.clone(),
        repo: format!("{name}-missing"),
    };
    if p.repo_info(&cx, &gone)
        .await
        .map_err(|e| fail(&id, "missing repo", e))?
        .is_some()
    {
        return Err(fail(&id, "missing repo", "found"));
    }
    Ok(())
}

/// Every scenario, by name (for a provider that runs them in one test).
#[must_use]
pub fn names() -> &'static [&'static str] {
    &[
        "resolves_refs",
        "lists_branches_and_tags",
        "lists_trees_and_reads_blobs",
        "reads_commits_and_compares",
        "clone_credentials_are_narrow",
        "repositories_have_stable_ids",
    ]
}

/// The scenarios a host can answer from Git's own protocol alone (refs and clone credentials):
/// what a provider without a host API runs (`vcs-git`), where files, commits and diffs are not
/// known to the control plane.
#[must_use]
pub fn ref_names() -> &'static [&'static str] {
    &[
        "resolves_refs",
        "lists_branches_and_tags",
        "clone_credentials_are_narrow",
    ]
}

/// As [`vcs_conformance!`](crate::vcs_conformance) for the scenarios of [`ref_names`], in a
/// module `vcs_conformance_refs`.
#[macro_export]
macro_rules! vcs_conformance_refs {
    ($factory:expr) => {
        mod vcs_conformance_refs {
            #[allow(unused_imports, reason = "the factory may name the parent's items")]
            use super::*;

            macro_rules! scenario {
                ($name:ident) => {
                    #[tokio::test]
                    async fn $name() {
                        let Some(host) = $factory.await else {
                            ::std::eprintln!(concat!(
                                "vcs-conformance: no host; skipping ",
                                stringify!($name)
                            ));
                            return;
                        };
                        if let Err(why) = $crate::conformance::$name(&host).await {
                            panic!("{why}");
                        }
                    }
                };
            }

            scenario!(resolves_refs);
            scenario!(lists_branches_and_tags);
            scenario!(clone_credentials_are_narrow);
        }
    };
}

/// Generates one `#[tokio::test]` per scenario, in a module `vcs_conformance`.
///
/// `$factory` is an `async` expression answering `Option<impl ScriptedHost>`; `None` skips (no
/// container, no credentials) with a notice on stderr.
#[macro_export]
macro_rules! vcs_conformance {
    ($factory:expr) => {
        mod vcs_conformance {
            #[allow(unused_imports, reason = "the factory may name the parent's items")]
            use super::*;

            macro_rules! scenario {
                ($name:ident) => {
                    #[tokio::test]
                    async fn $name() {
                        let Some(host) = $factory.await else {
                            ::std::eprintln!(concat!(
                                "vcs-conformance: no host; skipping ",
                                stringify!($name)
                            ));
                            return;
                        };
                        if let Err(why) = $crate::conformance::$name(&host).await {
                            panic!("{why}");
                        }
                    }
                };
            }

            scenario!(resolves_refs);
            scenario!(lists_branches_and_tags);
            scenario!(lists_trees_and_reads_blobs);
            scenario!(reads_commits_and_compares);
            scenario!(clone_credentials_are_narrow);
            scenario!(repositories_have_stable_ids);
        }
    };
}

/// Spec 028 / H07: a change proposed through the five write operations. A branch from `main`, one
/// commit that adds, changes and deletes a file, a refused commit on a parent the branch has left
/// (never a force-push), a change request that is open and then closed with a comment. A provider
/// that answers `unsupported` to the first write passes (it proposes no changes).
///
/// # Errors
/// What the provider got wrong.
pub async fn proposes_a_change(host: &dyn ScriptedHost) -> Outcome {
    let p = host.provider();
    let id = p.id().to_owned();
    let cx = host.cx();
    let repo = host
        .create_repo(
            &format!("propose-{}", suffix()),
            &[
                (
                    "deploy/web.yaml",
                    "replicas: 1
",
                ),
                (
                    "deploy/old.yaml",
                    "gone: soon
",
                ),
            ],
        )
        .await
        .map_err(|e| fail(&id, "create repo", e))?;
    let main = p
        .resolve_ref(&cx, &repo, "main")
        .await
        .map_err(|e| fail(&id, "resolve main", e))?
        .ok_or_else(|| fail(&id, "resolve main", "no commit"))?;
    let branch = "ever-one/prod/web-r1";
    match p.create_branch(&cx, &repo, branch, &main).await {
        // This provider proposes no changes.
        Err(e) if unsupported_here(&e) => return Ok(()),
        other => other.map_err(|e| fail(&id, "create branch", e))?,
    }
    if p.create_branch(&cx, &repo, branch, &main).await.is_ok() {
        return Err(fail(
            &id,
            "create branch",
            "a second branch of the same name was created",
        ));
    }
    commits_on_a_branch(&*p, &cx, &repo, branch, &main).await?;
    opens_and_closes(&*p, &cx, &repo, branch).await?;
    merges(&*p, &cx, &repo, branch, &main).await
}

/// A change request from `branch` merged: it reads `merged` at the commit `main` now points at,
/// and a second merge is refused as a conflict. A provider that does not merge says so.
async fn merges(
    p: &dyn VcsProvider,
    cx: &SourceCx,
    repo: &RepoRef,
    branch: &str,
    main: &str,
) -> Outcome {
    let id = p.id();
    let opened = p
        .open_change_request(
            cx,
            repo,
            branch,
            "main",
            "Release r1",
            "web: replicas 1 to 3",
        )
        .await
        .map_err(|e| fail(id, "open change request again", e))?;
    let sha = match p.merge_change_request(cx, repo, opened.number).await {
        Err(e) if unsupported_here(&e) => {
            return p
                .close_change_request(cx, repo, opened.number, "this provider does not merge")
                .await
                .map_err(|e| fail(id, "close change request", e));
        }
        other => other.map_err(|e| fail(id, "merge change request", e))?,
    };
    let merged = p
        .change_request(cx, repo, opened.number)
        .await
        .map_err(|e| fail(id, "change request", e))?
        .ok_or_else(|| fail(id, "change request", "gone after merging"))?;
    if merged.state != "merged" || merged.merge_sha.as_deref() != Some(sha.as_str()) {
        return Err(fail(
            id,
            "merge change request",
            format!("{merged:?} is not merged at {sha}"),
        ));
    }
    let head = p
        .resolve_ref(cx, repo, "main")
        .await
        .map_err(|e| fail(id, "resolve main", e))?;
    if head.as_deref() == Some(main) || head.as_deref() != Some(sha.as_str()) {
        return Err(fail(
            id,
            "merge change request",
            format!("main is at {head:?}, not at the merge {sha}"),
        ));
    }
    let again = p.merge_change_request(cx, repo, opened.number).await;
    if !matches!(again, Err(ever_one_core::OneError::Conflict(_))) {
        return Err(fail(
            id,
            "merge a merged change request",
            format!("not refused as a conflict: {again:?}"),
        ));
    }
    Ok(())
}

/// One commit on `branch` (from `main`): the files it holds after, a refused commit on the
/// parent it has left, and `main` untouched.
async fn commits_on_a_branch(
    p: &dyn VcsProvider,
    cx: &SourceCx,
    repo: &RepoRef,
    branch: &str,
    main: &str,
) -> Outcome {
    use crate::FileChange;
    let id = p.id();
    let files = [
        FileChange {
            path: "deploy/web.yaml".into(),
            content: Some(
                "replicas: 3
"
                .into(),
            ),
        },
        FileChange {
            path: "deploy/worker.yaml".into(),
            content: Some(
                "replicas: 1
"
                .into(),
            ),
        },
        FileChange {
            path: "deploy/old.yaml".into(),
            content: None,
        },
    ];
    let head = p
        .commit_files(cx, repo, branch, main, &files, "Release r1")
        .await
        .map_err(|e| fail(id, "commit files", e))?;
    if head == main {
        return Err(fail(id, "commit files", "the branch did not move"));
    }
    let mut contents = Vec::new();
    for path in ["deploy/web.yaml", "deploy/worker.yaml", "deploy/old.yaml"] {
        let blob = p
            .read_blob(cx, repo, branch, path, 1 << 20)
            .await
            .map_err(|e| fail(id, "read", e))?;
        contents.push(blob.map(|b| String::from_utf8_lossy(&b).into_owned()));
    }
    let want = [
        Some(
            "replicas: 3
"
            .to_owned(),
        ),
        Some(
            "replicas: 1
"
            .to_owned(),
        ),
        None,
    ];
    if contents != want {
        return Err(fail(
            id,
            "commit files",
            format!("the branch holds {contents:?}"),
        ));
    }
    let stale = p
        .commit_files(cx, repo, branch, main, &files[..1], "Release r1 again")
        .await;
    if !matches!(stale, Err(ever_one_core::OneError::Conflict(_))) {
        return Err(fail(
            id,
            "commit on a stale parent",
            format!("not refused as a conflict: {stale:?}"),
        ));
    }
    let main_after = p
        .resolve_ref(cx, repo, "main")
        .await
        .map_err(|e| fail(id, "resolve main", e))?;
    if main_after.as_deref() != Some(main) {
        return Err(fail(id, "commit files", "main moved"));
    }
    Ok(())
}

/// A change request from `branch`: open, then closed with a comment; an unknown number is absent.
async fn opens_and_closes(
    p: &dyn VcsProvider,
    cx: &SourceCx,
    repo: &RepoRef,
    branch: &str,
) -> Outcome {
    let id = p.id();
    let opened = p
        .open_change_request(
            cx,
            repo,
            branch,
            "main",
            "Release r1",
            "web: replicas 1 to 3",
        )
        .await
        .map_err(|e| fail(id, "open change request", e))?;
    let open = p
        .change_request(cx, repo, opened.number)
        .await
        .map_err(|e| fail(id, "change request", e))?
        .ok_or_else(|| fail(id, "change request", "not found"))?;
    if open.state != "open" || open.merge_sha.is_some() {
        return Err(fail(id, "change request", format!("{open:?} is not open")));
    }
    p.close_change_request(cx, repo, opened.number, "superseded by #2")
        .await
        .map_err(|e| fail(id, "close change request", e))?;
    let closed = p
        .change_request(cx, repo, opened.number)
        .await
        .map_err(|e| fail(id, "change request", e))?
        .ok_or_else(|| fail(id, "change request", "gone after closing"))?;
    if closed.state != "closed" {
        return Err(fail(
            id,
            "close change request",
            format!("{closed:?} is not closed"),
        ));
    }
    let absent = p
        .change_request(cx, repo, opened.number + 1000)
        .await
        .map_err(|e| fail(id, "change request", e))?;
    if absent.is_some() {
        return Err(fail(id, "change request", "an unknown number was found"));
    }
    Ok(())
}

/// As [`vcs_conformance!`](crate::vcs_conformance) for the change-proposal scenario
/// ([`proposes_a_change`]), which a provider that writes opts into.
#[macro_export]
macro_rules! vcs_conformance_changes {
    ($factory:expr) => {
        mod vcs_conformance_changes {
            #[allow(unused_imports, reason = "the factory may name the parent's items")]
            use super::*;

            #[tokio::test]
            async fn proposes_a_change() {
                let Some(host) = $factory.await else {
                    ::std::eprintln!("vcs-conformance: no host; skipping proposes_a_change");
                    return;
                };
                if let Err(why) = $crate::conformance::proposes_a_change(&host).await {
                    panic!("{why}");
                }
            }
        }
    };
}

/// Spec 033 / H12 (§3.7): feedback on a pull request. Commit statuses replace one another per
/// context and an unknown commit is refused; the one comment that carries a marker is edited in
/// place, found by its marker or by the ref an earlier call answered, and another marker is another
/// comment; an unknown pull request is refused; a deployment report is optional. A provider that
/// answers `unsupported` to the first status passes (it gives no feedback), and so does a host that
/// cannot script a pull request.
///
/// # Errors
/// What the provider got wrong.
pub async fn reports_feedback(host: &dyn ScriptedHost) -> Outcome {
    let p = host.provider();
    let id = p.id().to_owned();
    let id = id.as_str();
    let cx = host.cx();
    let repo = host
        .create_repo(&format!("feedback-{}", suffix()), &[("README.md", "hi\n")])
        .await
        .map_err(|e| fail(id, "create repo", e))?;
    let head = host
        .commit(
            &repo,
            "feature/cart",
            &[("cart.txt", Some("cart\n"))],
            "cart",
        )
        .await
        .map_err(|e| fail(id, "commit", e))?;
    let number = match host.open_pull(&repo, "feature/cart").await {
        Ok(number) => number,
        Err(why) if why == UNSCRIPTED => return Ok(()),
        Err(why) => return Err(fail(id, "open pull", why)),
    };

    if !statuses_replace_per_context(host, p.as_ref(), &cx, &repo, &head).await? {
        return Ok(());
    }
    one_comment_per_marker(host, p.as_ref(), &cx, &repo, number).await?;
    let preview = "https://web-pr-1-shop.example.test";

    match p
        .report_deployment(
            &cx,
            &repo,
            &head,
            "pr-1",
            CommitState::Success,
            Some(preview),
        )
        .await
    {
        Ok(()) => Ok(()),
        Err(e) if unsupported_here(&e) => Ok(()),
        Err(e) => Err(fail(id, "report deployment", e)),
    }
}

/// [`reports_feedback`]'s statuses: they replace one another per context, and an unknown commit
/// is refused. `false` when the provider gives no feedback.
async fn statuses_replace_per_context(
    host: &dyn ScriptedHost,
    p: &dyn VcsProvider,
    cx: &SourceCx,
    repo: &RepoRef,
    head: &str,
) -> Result<bool, String> {
    let id = p.id();
    let preview = "https://web-pr-1-shop.example.test";
    let deployment = "https://one.example.test/deployments/dep_1";
    let status = |context: &str, state, url: Option<&str>, description: &str| CommitStatus {
        context: context.to_owned(),
        state,
        target_url: url.map(str::to_owned),
        description: description.to_owned(),
    };
    match p
        .set_commit_status(
            cx,
            repo,
            head,
            &status("ever/preview/shop", CommitState::Pending, None, "Building"),
        )
        .await
    {
        Err(e) if unsupported_here(&e) => return Ok(false),
        Err(e) => return Err(fail(id, "set commit status", e)),
        Ok(()) => {}
    }
    for (context, state, url, description) in [
        ("ever/preview/shop", CommitState::Success, preview, "Ready"),
        (
            "ever/deploy/api",
            CommitState::Failure,
            deployment,
            "Failed",
        ),
    ] {
        p.set_commit_status(
            cx,
            repo,
            head,
            &status(context, state, Some(url), description),
        )
        .await
        .map_err(|e| fail(id, "set commit status", e))?;
    }
    let mut seen = host
        .statuses(repo, head)
        .await
        .map_err(|e| fail(id, "statuses", e))?;
    seen.sort();
    let want = vec![
        (
            "ever/deploy/api".to_owned(),
            "failure".to_owned(),
            Some(deployment.to_owned()),
        ),
        (
            "ever/preview/shop".to_owned(),
            "success".to_owned(),
            Some(preview.to_owned()),
        ),
    ];
    if seen != want {
        return Err(fail(
            id,
            "set commit status",
            format!("the commit shows {seen:?}, not {want:?}"),
        ));
    }
    if p.set_commit_status(
        cx,
        repo,
        &"0".repeat(40),
        &status("ever/preview/shop", CommitState::Pending, None, "Building"),
    )
    .await
    .is_ok()
    {
        return Err(fail(
            id,
            "set commit status",
            "an unknown commit took a status",
        ));
    }
    Ok(true)
}

/// [`reports_feedback`]'s comments: one per marker, edited in place, found by its marker or by
/// its ref; an unknown pull request is refused.
async fn one_comment_per_marker(
    host: &dyn ScriptedHost,
    p: &dyn VcsProvider,
    cx: &SourceCx,
    repo: &RepoRef,
    number: u64,
) -> Outcome {
    let id = p.id();
    let marker = "<!-- ever-preview:prj_feedback -->";
    let upsert = |marker: &'static str, body: &'static str, known: Option<String>| async move {
        p.upsert_pr_comment(cx, repo, number, marker, body, known.as_deref())
            .await
            .map_err(|e| fail(id, "upsert pr comment", e))
    };
    let first = upsert(marker, "Preview: building", None).await?;
    let found = upsert(marker, "Preview: ready", None).await?;
    let known = upsert(
        marker,
        "Preview: ready at the preview host",
        Some(first.clone()),
    )
    .await?;
    if found != first || known != first {
        return Err(fail(
            id,
            "upsert pr comment",
            format!("one marker made comments {first}, {found} and {known}"),
        ));
    }
    let other = upsert("<!-- ever-preview:prj_other -->", "Other: ready", None).await?;
    if other == first {
        return Err(fail(
            id,
            "upsert pr comment",
            "another marker edited the first comment",
        ));
    }
    let bodies = host
        .comments(repo, number)
        .await
        .map_err(|e| fail(id, "comments", e))?;
    let ours: Vec<&String> = bodies.iter().filter(|b| b.contains(marker)).collect();
    if bodies.len() != 2
        || ours.len() != 1
        || !ours[0].contains("Preview: ready at the preview host")
    {
        return Err(fail(
            id,
            "upsert pr comment",
            format!("the pull request shows {bodies:?}"),
        ));
    }
    if p.upsert_pr_comment(cx, repo, number + 1000, marker, "Preview: ready", None)
        .await
        .is_ok()
    {
        return Err(fail(
            id,
            "upsert pr comment",
            "an unknown pull request took a comment",
        ));
    }
    Ok(())
}

/// As [`vcs_conformance!`](crate::vcs_conformance) for the feedback scenario
/// ([`reports_feedback`]), which a provider that gives feedback opts into.
#[macro_export]
macro_rules! vcs_conformance_feedback {
    ($factory:expr) => {
        mod vcs_conformance_feedback {
            #[allow(unused_imports, reason = "the factory may name the parent's items")]
            use super::*;

            #[tokio::test]
            async fn reports_feedback() {
                let Some(host) = $factory.await else {
                    ::std::eprintln!("vcs-conformance: no host; skipping reports_feedback");
                    return;
                };
                if let Err(why) = $crate::conformance::reports_feedback(&host).await {
                    panic!("{why}");
                }
            }
        }
    };
}
