//! Briefing's worktree (IA §7.3 isolation; spec 016 decision 10):
//! `/srv/work/<task_id>/<owner>__<repo>` as a `git worktree` of the mirror in
//! `/srv/workspace/<owner>__<repo>` when Ever Ops' workspace step put one there, else an empty
//! repository. Every `git` runs through the launcher as uid `agent` — the supervisor never writes
//! `/srv/work`. Network clones and the credential helper are the agent runtime v1's (spec 016
//! decision 30).

use std::path::{Path, PathBuf};

use anyhow::{Context as _, ensure};
use ever_one_instance_proto::link::TaskAssign;

use crate::config::Paths;
use crate::launcher::{LaunchSpec, Launcher};

/// A branch name git accepts and a shell never misreads.
#[must_use]
pub fn safe_branch(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 200
        && !name.starts_with(['-', '/', '.'])
        && !name.contains("..")
        && !name.ends_with(['/', '.'])
        && !std::path::Path::new(name)
            .extension()
            .is_some_and(|e| e.eq_ignore_ascii_case("lock"))
        && name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '/' | '.'))
}

fn launch_name(task_id: &str) -> String {
    let clean: String = task_id
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_'))
        .take(64)
        .collect();
    format!("{clean}-brief")
}

async fn git(
    launcher: &dyn Launcher,
    task_id: &str,
    cwd: &Path,
    args: &[&str],
) -> anyhow::Result<i32> {
    let mut command = vec!["git".to_owned()];
    command.extend(args.iter().map(|a| (*a).to_owned()));
    let mut env = vec![
        (
            "PATH".to_owned(),
            std::env::var("PATH").unwrap_or_else(|_| "/usr/local/bin:/usr/bin:/bin".into()),
        ),
        ("GIT_TERMINAL_PROMPT".to_owned(), "0".to_owned()),
        (
            "HOME".to_owned(),
            std::env::var("HOME").unwrap_or_else(|_| "/home/agent".into()),
        ),
    ];
    for key in ["SystemRoot", "USERPROFILE", "TEMP", "TMP"] {
        if let Ok(v) = std::env::var(key) {
            env.push((key.to_owned(), v));
        }
    }
    let (code, tail) = launcher
        .oneshot(LaunchSpec {
            name: launch_name(task_id),
            argv: command,
            cwd: cwd.to_path_buf(),
            env,
        })
        .await?;
    if code != 0 {
        tracing::debug!(code, tail, "briefing: git");
    }
    Ok(code)
}

/// Prepares the task's working directory.
///
/// # Errors
/// An unsafe branch name, or `git` failing.
pub async fn prepare(
    launcher: &dyn Launcher,
    paths: &Paths,
    assign: &TaskAssign,
    slug: &str,
) -> anyhow::Result<PathBuf> {
    let repo = assign.repos.first();
    let name = repo.map_or_else(|| "work".to_owned(), |r| r.full_name.replace('/', "__"));
    ensure!(
        name.chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'))
            && !name.starts_with('.'),
        "an unusable repository name"
    );
    let task_dir_name: String = assign
        .task_id
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_'))
        .collect();
    ensure!(!task_dir_name.is_empty(), "an unusable task id");
    let dir = paths.tasks.join(&task_dir_name).join(&name);
    let branch = assign
        .branch_hint
        .clone()
        .unwrap_or_else(|| format!("{slug}/{}", task_dir_name.to_lowercase()));
    ensure!(safe_branch(&branch), "an unsafe branch name");
    if dir.join(".git").exists() {
        return Ok(dir);
    }
    let _ = std::fs::create_dir_all(&paths.tasks);
    let cwd = paths.tasks.clone();
    let dir_text = dir.display().to_string();
    let mirror = paths.workspace.join(&name);
    if mirror.join(".git").exists() || mirror.join("HEAD").exists() {
        let mirror_text = mirror.display().to_string();
        let default = repo.map_or("main", |r| r.default_branch.as_str());
        let mut done = false;
        for base in [
            format!("origin/{default}"),
            default.to_owned(),
            "HEAD".to_owned(),
        ] {
            let code = git(
                launcher,
                &assign.task_id,
                &cwd,
                &[
                    "-C",
                    &mirror_text,
                    "worktree",
                    "add",
                    "-B",
                    &branch,
                    &dir_text,
                    &base,
                ],
            )
            .await?;
            if code == 0 {
                done = true;
                break;
            }
        }
        ensure!(done, "git worktree add failed");
    } else {
        let default = repo.map_or("main", |r| r.default_branch.as_str());
        ensure!(safe_branch(default), "an unsafe default branch");
        let code = git(
            launcher,
            &assign.task_id,
            &cwd,
            &["init", "-q", "-b", default, &dir_text],
        )
        .await?;
        ensure!(code == 0, "git init failed");
        let code = git(
            launcher,
            &assign.task_id,
            &cwd,
            &["-C", &dir_text, "checkout", "-q", "-b", &branch],
        )
        .await?;
        ensure!(code == 0, "git checkout failed");
    }
    ensure!(dir.exists(), "the worktree {} is missing", dir.display());
    std::fs::metadata(&dir).context("the worktree")?;
    Ok(dir)
}

#[cfg(test)]
mod tests {
    use super::safe_branch;

    #[test]
    fn branch_names_are_checked() {
        assert!(safe_branch("juno/eng-123-projects"));
        for bad in ["-x", "a..b", "a b", "a;rm", "x.lock", "/x", "x/", ""] {
            assert!(!safe_branch(bad), "{bad}");
        }
    }
}
