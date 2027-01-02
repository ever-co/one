//! Bindings (spec 029 / H08 decision 5): the index of resources whose spec names a Git source,
//! mirrored from the resource model. The spec is the truth; this table is what routing looks up
//! per push.
//!
//! - [`Check`] (the resource model's `SpecChecks` slot) refuses a source whose connection is not
//!   the resource's workspace's, and refs, paths and globs Git or the router would refuse, when a
//!   resource is created or changed (A-H08-5 at the API and the action layer).
//! - [`Mirror`] (consumer `sources.bindings_mirror`) re-reads the resource after every
//!   `resource.*` event and writes or removes its binding; it never trusts the event's order.

use async_trait::async_trait;
use ever_one_core::{Event, OneError, WorkspaceId};
use ever_one_deploy_api::PreviewRef;
use ever_one_plugin_api::EventConsumer;
use ever_one_resources_api::schema::Problem;
use ever_one_resources_api::slots::{ResourceSnapshot, SpecCheck, SpecCheckRequest};
use serde::Deserialize;
use serde_json::{Value, json};

use crate::Deps;
use crate::connections;
use crate::ops::{publish, rfc3339_now};
use crate::store::{self, NewBinding};
use crate::watch::WatchSet;

/// A ref as a source names it.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum RefSpec {
    /// A branch: deploys on push.
    Branch(String),
    /// A tag glob: deploys on a matching tag.
    Tag(String),
    /// A pinned commit: never deploys automatically.
    Commit(String),
}

impl RefSpec {
    pub(crate) fn kind(&self) -> &'static str {
        match self {
            Self::Branch(_) => "branch",
            Self::Tag(_) => "tag",
            Self::Commit(_) => "commit",
        }
    }

    pub(crate) fn value(&self) -> &str {
        match self {
            Self::Branch(v) | Self::Tag(v) | Self::Commit(v) => v,
        }
    }

    /// What `auto` is when the source does not say (decision 15).
    fn default_auto(&self) -> &'static str {
        match self {
            Self::Branch(_) => "push",
            Self::Tag(_) => "tag",
            Self::Commit(_) => "off",
        }
    }
}

/// A Git source block (`source.kind = git`), already valid against the schema.
#[derive(Debug, Clone, Deserialize)]
pub(crate) struct GitSource {
    pub(crate) connection: String,
    pub(crate) repo: String,
    #[serde(rename = "ref")]
    pub(crate) git_ref: RefSpec,
    #[serde(default)]
    pub(crate) root_dir: String,
    #[serde(default)]
    pub(crate) watch_paths: Vec<String>,
    #[serde(default = "yes")]
    pub(crate) skip_markers: bool,
    #[serde(default)]
    pub(crate) auto: Option<String>,
    #[serde(default)]
    pub(crate) clone: CloneOptions,
    #[serde(default)]
    pub(crate) overlays: Vec<ever_one_vcs_api::Overlay>,
    #[serde(default)]
    pub(crate) poll_interval_minutes: Option<i32>,
}

fn yes() -> bool {
    true
}

/// Clone options (decision 16); they reach the checkout and spec H11's build fingerprint.
#[derive(Debug, Clone, Default, Deserialize)]
pub(crate) struct CloneOptions {
    /// History depth (1 by default; 0 = full history).
    #[serde(default)]
    pub(crate) depth: Option<u32>,
    /// `none` (default) or `recursive`.
    #[serde(default)]
    pub(crate) submodules: Option<String>,
    /// Fetch Git LFS objects.
    #[serde(default)]
    pub(crate) lfs: bool,
    /// Keep `.git` in the build context.
    #[serde(default)]
    pub(crate) keep_git_dir: bool,
}

impl GitSource {
    pub(crate) fn auto(&self) -> &str {
        self.auto.as_deref().unwrap_or(self.git_ref.default_auto())
    }
}

/// The Git source of a spec, if it has one; an error for a `git` block that does not parse.
pub(crate) fn git_source(spec: &Value) -> Result<Option<GitSource>, String> {
    let Some(block) = spec.get(ever_one_resources_api::source::FIELD) else {
        return Ok(None);
    };
    if block.get("kind").and_then(Value::as_str) != Some("git") {
        return Ok(None);
    }
    serde_json::from_value(block.clone())
        .map(Some)
        .map_err(|e| e.to_string())
}

fn has_parent_segment(path: &str) -> bool {
    path.split('/').any(|s| s == "..")
}

/// A tag glob: the `git check-ref-format` subset with `*` and `?` allowed.
fn tag_glob_ok(glob: &str) -> bool {
    let literal = glob.replace(['*', '?'], "x");
    matches!(
        PreviewRef::parse(&format!("refs/tags/{literal}")),
        Some(PreviewRef::Tag(_))
    )
}

/// What is wrong with a Git source on its own (no state needed).
pub(crate) fn problems_of(source: &GitSource) -> Vec<Problem> {
    let at = |field: &str| format!("/source/{field}");
    let mut out = Vec::new();
    match &source.git_ref {
        RefSpec::Branch(b) => {
            let ok = !b.starts_with("refs/")
                && matches!(
                    PreviewRef::parse(&format!("refs/heads/{b}")),
                    Some(PreviewRef::Branch(_))
                );
            if !ok {
                out.push(Problem::new(
                    at("ref/branch"),
                    "is not a branch name Git accepts",
                ));
            }
        }
        RefSpec::Tag(t) => {
            if !tag_glob_ok(t) {
                out.push(Problem::new(
                    at("ref/tag"),
                    "is not a tag name or glob (v*) Git accepts",
                ));
            }
        }
        RefSpec::Commit(_) => {}
    }
    match (source.auto(), &source.git_ref) {
        ("push" | "tag", RefSpec::Commit(_)) => out.push(Problem::new(
            at("auto"),
            "a pinned commit never deploys automatically: auto is off",
        )),
        ("tag", RefSpec::Branch(_)) => out.push(Problem::new(
            at("auto"),
            "a branch deploys on push (or off); bind a tag glob to deploy on tags",
        )),
        ("push", RefSpec::Tag(_)) => out.push(Problem::new(
            at("auto"),
            "a tag glob deploys on tags (or off)",
        )),
        _ => {}
    }
    if has_parent_segment(&source.root_dir) {
        out.push(Problem::new(at("root_dir"), "leaves the repository (`..`)"));
    }
    if let Err(why) = WatchSet::new(&source.root_dir, &source.watch_paths) {
        out.push(Problem::new(at("watch_paths"), why));
    }
    for (i, field, why) in ever_one_vcs_api::overlay::problems(&source.overlays) {
        let here = at(&format!("overlays/{i}"));
        let pointer = if field.is_empty() {
            here
        } else {
            format!("{here}/{field}")
        };
        out.push(Problem::new(pointer, why));
    }
    if crate::connections::repo_ref("x", &source.repo).is_err() {
        out.push(Problem::new(at("repo"), "is owner/name"));
    }
    out
}

/// The resource model's spec check for sources.
pub(crate) struct Check(pub(crate) Deps);

#[async_trait]
impl SpecCheck for Check {
    async fn check(&self, request: SpecCheckRequest<'_>) -> Result<Vec<Problem>, OneError> {
        let kind = request
            .spec
            .get(ever_one_resources_api::source::FIELD)
            .and_then(|b| b.get("kind"))
            .and_then(Value::as_str);
        match kind {
            Some("upload") => {
                return crate::uploads::check_spec(&self.0, request.workspace, request.spec).await;
            }
            Some("inline") => {
                return Ok(request
                    .spec
                    .get(ever_one_resources_api::source::FIELD)
                    .map_or_default(crate::inline::problems));
            }
            _ => {}
        }
        let source = match git_source(request.spec) {
            Ok(Some(source)) => source,
            Ok(None) => return Ok(Vec::new()),
            Err(why) => return Ok(vec![Problem::new("/source", why)]),
        };
        let mut out = problems_of(&source);
        let mut conn = self.0.pool.acquire().await.map_err(store::pg)?;
        let row = store::connection_by_id(&mut conn, request.workspace, &source.connection, false)
            .await?;
        match row {
            None => out.push(Problem::new(
                "/source/connection",
                "is not a connection of this workspace (sources.connections lists them)",
            )),
            Some(row) if self.0.vcs.get(&row.host).is_none() => out.push(Problem::new(
                "/source/connection",
                format!("its host `{}` is not configured here", row.host),
            )),
            Some(_) => {}
        }
        Ok(out)
    }
}

/// The webhook and the clone credential belong to the (connection, repository) pair: a new pair
/// is provisioned, and the one a binding left is released, in the transaction that wrote the
/// binding.
async fn provision_pair(
    deps: &Deps,
    tx: &mut sqlx::PgConnection,
    binding: &NewBinding,
    before: Option<&store::Binding>,
) -> Result<(), OneError> {
    let pair = crate::provision::RepoState {
        workspace: binding.workspace.to_string(),
        connection: binding.connection_id.clone(),
        host: binding.host.clone(),
        owner: binding.repo_owner.clone(),
        name: binding.repo_name.clone(),
    };
    let moved = before.filter(|b| crate::provision::pair_of(b).subject() != pair.subject());
    if before.is_none_or(|b| b.delivery == "pending") || moved.is_some() {
        crate::provision::start_install(deps, tx, &pair).await?;
    }
    if let Some(left) = moved {
        crate::provision::start_remove(deps, tx, &crate::provision::pair_of(left)).await?;
    }
    Ok(())
}

/// The topic's view of a binding change (allow-listed fields only).
fn binding_event(resource_id: &str, git_ref: &str, health: &str) -> Value {
    json!({ "resource_id": resource_id, "kind": "git", "ref": git_ref, "health": health,
            "at": rfc3339_now() })
}

/// Consumer `sources.bindings_mirror`.
pub(crate) struct Mirror(pub(crate) Deps);

#[async_trait]
impl EventConsumer for Mirror {
    fn name(&self) -> &'static str {
        "sources.bindings_mirror"
    }

    fn wants(&self, event_type: &str) -> bool {
        matches!(
            event_type,
            "resource.created"
                | "resource.updated"
                | "resource.moved"
                | "resource.cloned"
                | "resource.deleted"
                | "resource.restored"
                | "resource.purged"
        )
    }

    async fn handle(&self, event: &Event) -> Result<(), OneError> {
        let Some(id) = event.data.get("id").and_then(Value::as_str) else {
            return Ok(());
        };
        let Some(workspace) = event
            .topic
            .strip_prefix("resources:")
            .and_then(|w| w.parse::<WorkspaceId>().ok())
        else {
            return Ok(());
        };
        mirror(&self.0, workspace, id).await
    }
}

/// Brings one resource's binding in line with its spec.
pub(crate) async fn mirror(deps: &Deps, workspace: WorkspaceId, id: &str) -> Result<(), OneError> {
    let snapshot = match deps.specs.get(id).await {
        Ok(s) => s,
        // No resource model in this build: nothing to mirror.
        Err(OneError::NotConfigured(_)) => return Ok(()),
        Err(e) => return Err(e),
    };
    // An upload the spec names is kept as long as it does (decision 26).
    crate::uploads::mirror_ref(deps, workspace, id, snapshot.as_ref()).await?;
    // A tracked image is watched (decision 24).
    crate::images::mirror(deps, workspace, id, snapshot.as_ref()).await?;
    let wanted = snapshot
        .as_ref()
        .filter(|s| s.workspace == workspace && !s.deleted)
        .and_then(|s| git_source(&s.spec).ok().flatten().map(|g| (s, g)));
    let Some((snapshot, source)) = wanted else {
        return unbind(deps, workspace, id).await;
    };
    if !problems_of(&source).is_empty() {
        // The spec check refuses these at write time; a spec from before it is not bound.
        tracing::warn!(resource = %id, "sources: a Git source with problems is not bound");
        return unbind(deps, workspace, id).await;
    }
    let row = {
        let mut conn = deps.pool.acquire().await.map_err(store::pg)?;
        store::connection_by_id(&mut conn, workspace, &source.connection, false).await?
    };
    let Some(row) = row else {
        tracing::warn!(resource = %id, "sources: a source names a connection of no such workspace");
        return unbind(deps, workspace, id).await;
    };
    bind(deps, snapshot, &source, &row).await
}

async fn unbind(deps: &Deps, workspace: WorkspaceId, id: &str) -> Result<(), OneError> {
    let mut tx = deps.pool.begin().await.map_err(store::pg)?;
    if let Some(gone) = store::delete_binding(&mut tx, id).await? {
        let git_ref = format!("{}:{}", gone.ref_kind, gone.ref_value);
        publish(
            &mut tx,
            workspace,
            "binding.deleted",
            binding_event(id, &git_ref, &gone.health),
        )
        .await?;
        // The resource's own generic webhook goes with its binding.
        store::delete_git_hook(&mut tx, id).await?;
        // The repository's hook and clone credential go with its last binding.
        crate::provision::start_remove(deps, &mut tx, &crate::provision::pair_of(&gone)).await?;
    }
    tx.commit().await.map_err(store::pg)?;
    Ok(())
}

async fn bind(
    deps: &Deps,
    snapshot: &ResourceSnapshot,
    source: &GitSource,
    row: &store::Connection,
) -> Result<(), OneError> {
    let repo = connections::repo_ref(&row.host, &source.repo)?;
    // Host calls first (the repository's stable id and the ref's head), no transaction open.
    let (external_id, head, health, reason) = match connections::provider(deps, &row.host) {
        Ok(provider) => {
            let cx = connections::cx(deps, row)?;
            match provider.repo_info(&cx, &repo).await {
                Ok(Some(info)) => {
                    let head = match &source.git_ref {
                        RefSpec::Branch(b) => provider
                            .resolve_ref(&cx, &repo, &format!("refs/heads/{b}"))
                            .await
                            .ok()
                            .flatten(),
                        RefSpec::Commit(c) => Some(c.clone()),
                        RefSpec::Tag(_) => None,
                    };
                    (info.external_id, head, "ok", None)
                }
                Ok(None) => (
                    None,
                    None,
                    "unavailable",
                    Some("the repository is gone or not visible to the connection"),
                ),
                Err(OneError::Forbidden(_)) => (
                    None,
                    None,
                    "unavailable",
                    Some("the connection can no longer read the repository"),
                ),
                // Unsupported or unreachable: bind by name, health unknown until the first event.
                Err(_) => (None, None, "ok", None),
            }
        }
        Err(_) => (
            None,
            None,
            "unavailable",
            Some("the connection's host is not configured here"),
        ),
    };
    let binding = NewBinding {
        resource_id: snapshot.id.clone(),
        workspace: snapshot.workspace,
        project_id: snapshot.project_id.clone(),
        environment_id: snapshot.environment_id.clone(),
        connection_id: row.id.clone(),
        host: row.host.clone(),
        repo_owner: repo.owner.clone(),
        repo_name: repo.repo.clone(),
        repo_external_id: external_id,
        ref_kind: source.git_ref.kind().to_owned(),
        ref_value: source.git_ref.value().to_owned(),
        root_dir: source.root_dir.trim_matches('/').to_owned(),
        watch_paths: source.watch_paths.clone(),
        skip_markers: source.skip_markers,
        auto: source.auto().to_owned(),
        poll_interval_s: source.poll_interval_minutes.map(|m| m * 60),
        generation: snapshot.generation,
    };
    let mut tx = deps.pool.begin().await.map_err(store::pg)?;
    let before =
        store::binding_by_resource(&mut tx, Some(snapshot.workspace), &snapshot.id).await?;
    let wrote = store::upsert_binding(&mut tx, &binding, head.as_deref(), health, reason).await?;
    if wrote {
        let git_ref = format!("{}:{}", binding.ref_kind, binding.ref_value);
        publish(
            &mut tx,
            snapshot.workspace,
            "binding.updated",
            binding_event(&snapshot.id, &git_ref, health),
        )
        .await?;
        if health == "unavailable" && before.as_ref().is_none_or(|b| b.health != "unavailable") {
            publish(
                &mut tx,
                snapshot.workspace,
                "source.unavailable",
                json!({ "resource_id": snapshot.id, "kind": "git", "ref": git_ref, "health": health,
                        "reason": reason, "at": rfc3339_now() }),
            )
            .await?;
        }
        provision_pair(deps, &mut tx, &binding, before.as_ref()).await?;
    }
    tx.commit().await.map_err(store::pg)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::{git_source, problems_of};

    const CON: &str = "con_01J9W6ZZZZZZZZZZZZZZZZZZZZ";

    fn problems(block: &serde_json::Value) -> Vec<String> {
        let source = git_source(&json!({ "source": block })).unwrap().unwrap();
        problems_of(&source)
            .iter()
            .map(ToString::to_string)
            .collect()
    }

    #[test]
    fn a_good_source_has_no_problems() {
        assert_eq!(
            problems(
                &json!({ "kind": "git", "connection": CON, "repo": "acme/shop", "ref": { "branch": "main" } })
            ),
            Vec::<String>::new()
        );
        assert_eq!(
            problems(
                &json!({ "kind": "git", "connection": CON, "repo": "acme/shop", "ref": { "tag": "v*" } })
            ),
            Vec::<String>::new()
        );
        assert_eq!(
            problems(
                &json!({ "kind": "git", "connection": CON, "repo": "acme/shop", "ref": { "branch": "feature/x" },
                                 "root_dir": "apps/web", "watch_paths": ["apps/web/**", "!**/*.md"],
                                 "overlays": [{ "path": "a.toml", "op": "create", "content": "x" }, { "path": "b", "op": "delete" }] })
            ),
            Vec::<String>::new()
        );
        assert_eq!(
            git_source(&json!({ "source": { "kind": "image" } }))
                .unwrap()
                .map(|_| ()),
            None
        );
        assert_eq!(git_source(&json!({})).unwrap().map(|_| ()), None);
    }

    #[test]
    fn bad_sources_name_the_field() {
        let cases = [
            (
                json!({ "kind": "git", "connection": CON, "repo": "a/b", "ref": { "branch": "-x" } }),
                "/source/ref/branch",
            ),
            (
                json!({ "kind": "git", "connection": CON, "repo": "a/b", "ref": { "branch": "a..b" } }),
                "/source/ref/branch",
            ),
            (
                json!({ "kind": "git", "connection": CON, "repo": "a/b", "ref": { "tag": "v*~1" } }),
                "/source/ref/tag",
            ),
            (
                json!({ "kind": "git", "connection": CON, "repo": "a/b", "ref": { "commit": "a".repeat(40) }, "auto": "push" }),
                "/source/auto",
            ),
            (
                json!({ "kind": "git", "connection": CON, "repo": "a/b", "ref": { "branch": "main" }, "auto": "tag" }),
                "/source/auto",
            ),
            (
                json!({ "kind": "git", "connection": CON, "repo": "a/b", "ref": { "branch": "main" }, "root_dir": "apps/../.." }),
                "/source/root_dir",
            ),
            (
                json!({ "kind": "git", "connection": CON, "repo": "a/b", "ref": { "branch": "main" }, "watch_paths": ["a["] }),
                "/source/watch_paths",
            ),
            (
                json!({ "kind": "git", "connection": CON, "repo": "a/b", "ref": { "branch": "main" },
                     "overlays": [{ "path": "../etc/passwd", "op": "create", "content": "x" }] }),
                "/source/overlays/0/path",
            ),
            (
                json!({ "kind": "git", "connection": CON, "repo": "a/b", "ref": { "branch": "main" },
                     "overlays": [{ "path": "x", "op": "replace" }] }),
                "/source/overlays/0",
            ),
        ];
        for (block, want) in cases {
            let got = problems(&block);
            assert!(
                got.iter().any(|p| p.starts_with(want)),
                "{block}: want {want} in {got:?}"
            );
        }
        // A pinned commit is fine with auto off (and by default).
        assert_eq!(
            problems(
                &json!({ "kind": "git", "connection": CON, "repo": "a/b", "ref": { "commit": "a".repeat(40) } })
            ),
            Vec::<String>::new()
        );
    }
}
