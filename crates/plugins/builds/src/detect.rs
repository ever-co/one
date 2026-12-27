//! `builds.detect` and `builds.eject` (spec 032 / H11 decisions 8 and 9).
//!
//! - **detect** shows what the detector makes of a resource's source at a commit, and the
//!   Dockerfile the `detect` strategy builds from it — read as the person who asks (H62's
//!   repository reader checks their `sources:read`), changing nothing. A `detect` build runs the
//!   same detector and generator on its builder, over its checkout, so the preview and the build
//!   agree for the same files.
//! - **eject** writes that Dockerfile and a `.dockerignore` into the repository, on a new branch
//!   `ever/eject-<commit>` through the binding's connection (H08's `RepoWriter`; the credential
//!   never leaves the sources plugin), and opens a change request: once someone merges it, the
//!   resource can build with `strategy: dockerfile`.

use ever_one_build_detect::generate::{self, REVISION};
use ever_one_build_detect::{Analysis, Budget, Builder, Options, RemoteTree, analyze, builtin};
use ever_one_core::{Authorizer as _, OneError, Principal, WorkspaceId};
use ever_one_resources_api::build::BuildSettings;
use ever_one_vcs_api::FileChange;
use ever_one_vcs_api::slots::{LocatedRepo, ReadCx, RepoLocator, WriteCx};
use serde_json::{Value, json};

use crate::Deps;

fn text<'a>(block: &'a Value, field: &str) -> Option<&'a str> {
    block
        .get(field)
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
}

/// What the detector made of a resource's source.
struct Detected {
    analysis: Analysis,
    dockerfile: Result<String, String>,
    located: LocatedRepo,
    connection: Option<String>,
    commit: String,
    root: String,
    strategy: String,
}

/// Runs the detector over `resource`'s source at `commit` (`None`: the newest), as `principal`.
async fn detected(
    deps: &Deps,
    principal: &Principal,
    workspace: WorkspaceId,
    resource: &str,
    commit: Option<&str>,
) -> Result<Detected, OneError> {
    let snapshot = deps
        .specs
        .get(resource)
        .await?
        .filter(|r| r.workspace == workspace && !r.deleted)
        .ok_or_else(|| OneError::not_found(format!("resource {resource}")))?;
    let settings = BuildSettings::of(&snapshot.spec).map_err(OneError::invalid)?;
    let source = snapshot
        .spec
        .get(ever_one_resources_api::source::FIELD)
        .filter(|s| s.get("kind").and_then(Value::as_str) == Some("git"))
        .ok_or_else(|| OneError::invalid("only a resource with a Git source is detected"))?;
    let connection = text(source, "connection").map(str::to_owned);
    let commit = match commit {
        Some(c) => c.to_owned(),
        None => deps.heads.head(workspace, resource).await?.commit,
    };
    // The repository by its clone address (each host knows its own), through the binding's
    // connection: a bare `owner/name` would be taken for the built-in host's.
    let lease = deps
        .checkout
        .checkout(workspace, resource, Some(&commit))
        .await?;
    let root = lease.root_dir.clone();
    let cx = ReadCx {
        workspace,
        principal: principal.clone(),
    };
    let located = deps
        .reader
        .locate(
            &cx,
            &RepoLocator {
                address: lease.credential.url.clone(),
                host: None,
                connection: connection.clone(),
            },
        )
        .await?
        .ok_or_else(|| {
            OneError::not_found(format!("repository {}", lease.credential.repository))
        })?;
    let tree = RemoteTree::new(deps.reader.clone(), cx, located.clone(), &commit);
    let presets = builtin().map_err(|e| OneError::Internal(format!("detector presets: {e}")))?;
    let mut analysis = analyze(
        &tree,
        &presets,
        &Options {
            root: Some(root.clone()),
            port: None,
            // As the build reads it: the strategy is the builder asked for.
            builder: match settings.strategy.as_str() {
                "static" => Some(Builder::Static),
                "detect" => Some(Builder::Detect),
                _ => None,
            },
            budget: Budget::default(),
        },
    )
    .await
    .map_err(|e| OneError::Upstream {
        service: "repository".into(),
        message: e.to_string(),
    })?;
    // The strategy is the resource's setting, not a choice for the detector to refuse: one this
    // directory does not offer (`detect` on a static site, say) builds as the rules say, and the
    // preview shows that Dockerfile with no blocker.
    analysis.accept_builder_asked();
    // The resource's own commands win over the detected ones, as in the build.
    if let Some(c) = &settings.commands.install {
        analysis.plan.install = Some(c.clone());
    }
    if let Some(c) = &settings.commands.build {
        analysis.plan.build = Some(c.clone());
    }
    if let Some(c) = &settings.commands.start {
        analysis.plan.start = Some(c.clone());
    }
    // Beside the directory's own Dockerfile, the warning that the strategy does not build from it
    // is information once the resource has what the strategy builds with.
    let has_what_it_builds_with = match settings.strategy.as_str() {
        "static" => settings.output_dir.is_some(),
        _ => settings.commands.install.is_some(),
    };
    if has_what_it_builds_with {
        analysis.accept_builder_settings();
    }
    let dockerfile = generated(&analysis, &presets, &settings);
    Ok(Detected {
        analysis,
        dockerfile,
        located,
        connection,
        commit,
        root,
        strategy: settings.strategy,
    })
}

/// The Dockerfile of `analysis` as the resource's strategy builds it: a static site's for
/// `static` (served as the framework's preset says, unless the settings say otherwise), else
/// the detector's choice.
fn generated(
    analysis: &Analysis,
    presets: &[ever_one_build_detect::Preset],
    settings: &BuildSettings,
) -> Result<String, String> {
    if settings.strategy != "static" {
        return generate::for_analysis(analysis, presets).map_err(|e| e.to_string());
    }
    let mut serving = generate::serving(&analysis.plan, presets).unwrap_or_default();
    if let Some(dir) = &settings.output_dir {
        serving.output.clone_from(dir);
    }
    if let Some(spa) = settings.spa {
        serving.spa = spa;
    }
    if serving.output.is_empty() {
        return Err(
            "no output directory was detected: name it in the build settings (`output_dir`)".into(),
        );
    }
    generate::static_site(&analysis.plan, &serving).map_err(|e| e.to_string())
}

/// The preview of `resource` at `commit` (`None`: its source's newest commit).
pub(crate) async fn preview(
    deps: &Deps,
    principal: &Principal,
    workspace: WorkspaceId,
    resource: &str,
    commit: Option<&str>,
) -> Result<Value, OneError> {
    let d = detected(deps, principal, workspace, resource, commit).await?;
    let (dockerfile, why) = match d.dockerfile {
        Ok(text) => (Some(text), None),
        Err(why) => (None, Some(why)),
    };
    Ok(json!({
        "resource": resource,
        "commit": d.commit,
        "strategy": d.strategy,
        "analysis": d.analysis,
        "dockerfile": dockerfile,
        "dockerfile_error": why,
        "generator_revision": REVISION,
    }))
}

/// `path` under the source's root directory (`""` = the repository's root).
fn at_root(root: &str, path: &str) -> String {
    let root = root.trim_matches('/');
    if root.is_empty() || root == "." {
        path.to_owned()
    } else {
        format!("{root}/{path}")
    }
}

/// Writes the generated Dockerfile to a new branch of the resource's repository and opens a
/// change request: `{branch, commit, change_request, files}`.
pub(crate) async fn eject(
    deps: &Deps,
    principal: &Principal,
    workspace: WorkspaceId,
    resource: &str,
    commit: Option<&str>,
) -> Result<Value, OneError> {
    // The writer acts through the binding's connection, not as the person: they must be allowed
    // to write the workspace's sources as well as start its builds.
    deps.tenancy
        .authorize(principal, workspace, "sources:write")
        .await?;
    let d = detected(deps, principal, workspace, resource, commit).await?;
    // The rules' builder: the strategy, asked in its place, leaves the Dockerfile there.
    if [d.analysis.builder, d.analysis.detected_builder].contains(&Some(Builder::Dockerfile)) {
        return Err(OneError::conflict(format!(
            "{} is in the repository already: nothing to eject",
            at_root(&d.root, "Dockerfile")
        )));
    }
    let dockerfile = d
        .dockerfile
        .map_err(|why| OneError::invalid(format!("nothing to eject: {why}")))?;
    let connection = d
        .located
        .connection
        .clone()
        .or_else(|| d.connection.clone())
        .ok_or_else(|| {
            OneError::invalid("the source has no connection to write through: eject needs one")
        })?;
    let cx = WriteCx {
        workspace,
        connection,
    };
    let writer = deps.writer.provider()?;
    let repo = &d.located.repo;
    let short: String = d.commit.chars().take(12).collect();
    let branch = format!("ever/eject-{short}");
    match writer.create_branch(&cx, repo, &branch, &d.commit).await {
        Ok(()) => {}
        Err(OneError::Conflict(_)) => {
            return Err(OneError::conflict(format!(
                "the branch `{branch}` exists already: merge or delete it, or eject another commit"
            )));
        }
        Err(e) => return Err(e),
    }
    let files = vec![
        FileChange {
            path: at_root(&d.root, "Dockerfile"),
            content: Some(dockerfile.clone()),
        },
        FileChange {
            path: at_root(&d.root, ".dockerignore"),
            content: Some(generate::dockerignore(&d.analysis.plan)),
        },
    ];
    let written = writer
        .commit_files(
            &cx,
            repo,
            &branch,
            &d.commit,
            &files,
            "Add the Dockerfile Ever One wrote for this app",
        )
        .await?;
    let base = writer
        .default_branch(&cx, repo)
        .await?
        .unwrap_or_else(|| d.located.default_branch.clone());
    let change = writer
        .open_change_request(
            &cx,
            repo,
            &branch,
            &base,
            "Add the Dockerfile Ever One wrote",
            "Ever One detected how this app is built and wrote this Dockerfile (and a \
             `.dockerignore`). Once this is merged, set the resource's build strategy to \
             `dockerfile` to build from it, and change it as you need.",
        )
        .await?;
    let mut tx = deps.pool.begin().await.map_err(crate::store::pg)?;
    let entry = ever_one_audit::Entry::new(principal, "build.eject")
        .target(resource.to_owned())
        .data(json!({ "commit": d.commit, "branch": branch, "change_request": change.number }))
        .in_workspace(workspace);
    ever_one_audit::record(&mut tx, &entry)
        .await
        .map_err(OneError::from)?;
    tx.commit().await.map_err(crate::store::pg)?;
    Ok(json!({
        "resource": resource,
        "commit": d.commit,
        "branch": branch,
        "branch_commit": written,
        "change_request": { "number": change.number, "url": change.url },
        "files": files.iter().map(|f| f.path.clone()).collect::<Vec<_>>(),
        "dockerfile": dockerfile,
    }))
}

#[cfg(test)]
mod tests {
    use super::at_root;

    #[test]
    fn ejected_files_go_under_the_source_root() {
        assert_eq!(at_root("", "Dockerfile"), "Dockerfile");
        assert_eq!(at_root(".", "Dockerfile"), "Dockerfile");
        assert_eq!(at_root("apps/web/", "Dockerfile"), "apps/web/Dockerfile");
    }
}
