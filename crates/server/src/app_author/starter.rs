//! Offline starters and the App document for adopting an existing folder.

use super::{DOCUMENT, create_file};
use anyhow::{Context as _, ensure};
use ever_one_starters::{Template as Recipe, render, static_document};
use std::fs;
use std::path::Path;
use std::process::{Command, Stdio};

#[derive(Clone, Copy, Debug, PartialEq, Eq, clap::ValueEnum)]
pub(crate) enum Template {
    Static,
    Worker,
    /// Editable Solid page, Hono worker, roles, SQLite and an `OpenAPI` read operation.
    Web,
}

impl Template {
    pub(super) const fn recipe(self) -> Recipe {
        match self {
            Self::Static => Recipe::Static,
            Self::Web => Recipe::Web,
            Self::Worker => Recipe::Worker,
        }
    }
}

/// Named scripts stay non-interactive. An empty folder can supply its own name.
pub(super) fn choose(
    name: Option<String>,
    template: Option<Template>,
    here: bool,
    public: bool,
) -> anyhow::Result<(String, Template)> {
    use std::io::{BufRead as _, IsTerminal as _, Read as _, Write as _};
    if let Some(name) = name {
        return Ok((name, template.unwrap_or(Template::Static)));
    }
    if here {
        let path = std::env::current_dir()?;
        let slug = path
            .file_name()
            .and_then(|s| s.to_str())
            .context("give the App a name")?;
        return Ok((slug.to_owned(), template.unwrap_or(Template::Static)));
    }
    ensure!(
        std::io::stdin().is_terminal() && std::io::stderr().is_terminal(),
        "supply an App name, for example ever one app new notes --template static"
    );
    let ask = |prompt: &str| -> anyhow::Result<String> {
        write!(std::io::stderr(), "{prompt}")?;
        std::io::stderr().flush()?;
        let mut line = String::new();
        std::io::stdin().lock().take(128).read_line(&mut line)?;
        ensure!(line.ends_with('\n'), "creation cancelled");
        Ok(line.trim().to_owned())
    };
    let name = ask("App name (new folder, Enter cancels): ")?;
    ensure!(!name.is_empty(), "creation cancelled");
    static_document(&name, public)?;
    let template = if let Some(value) = template {
        value
    } else {
        let web = !public && crate::app_dev::worker::available().is_ok();
        let prompt = if public {
            "Starter: static or worker [static]: "
        } else if web {
            "Starter: web (notes with SQLite), static or worker [web]: "
        } else {
            "Starter: static, web or worker (worker runtime required for web and worker) [static]: "
        };
        match ask(prompt)?.as_str() {
            "" if web => Template::Web,
            "" | "static" => Template::Static,
            "worker" => Template::Worker,
            "web" if !public => Template::Web,
            _ => anyhow::bail!("choose a listed starter"),
        }
    };
    Ok((name, template))
}

pub(super) fn init(dir: &Path, name: Option<&str>, public: bool) -> anyhow::Result<()> {
    let dir = dir
        .canonicalize()
        .context("open an existing project directory")?;
    let name = name
        .or_else(|| dir.file_name()?.to_str())
        .context("give the app a name with --name")?;
    let text = static_document(name, public)?;
    write_document(&dir, &text)
}

pub(super) fn write_document(dir: &Path, text: &str) -> anyhow::Result<()> {
    let folder = dir.join(".works");
    if folder.try_exists()? {
        ensure!(
            folder.symlink_metadata()?.is_dir(),
            ".works must be a regular directory"
        );
    } else {
        fs::create_dir(&folder)?;
    }
    create_file(&dir.join(DOCUMENT), text.as_bytes(), false)
}

pub(super) fn create(
    dir: &Path,
    name: &str,
    here: bool,
    git: bool,
    public: bool,
    template: Template,
) -> anyhow::Result<()> {
    let files = render(template.recipe(), name, public)?;
    write(dir, here, git, files)
}

pub(super) fn write(
    dir: &Path,
    here: bool,
    git: bool,
    files: ever_one_starters::Files,
) -> anyhow::Result<()> {
    if here {
        ensure!(
            fs::read_dir(dir)?.next().is_none(),
            "--here requires an empty directory"
        );
    } else {
        fs::create_dir(dir).context("choose a new directory name")?;
    }
    let mut folders = std::collections::BTreeSet::new();
    for (path, data) in &files {
        if let Some((parent, _)) = path.split_once('/')
            && folders.insert(parent)
        {
            fs::create_dir(dir.join(parent))?;
        }
        create_file(&dir.join(path), data, false)?;
    }
    if git {
        initialize(dir, &files.into_keys().collect::<Vec<_>>())?;
    }
    Ok(())
}

fn initialize(dir: &Path, files: &[String]) -> anyhow::Result<()> {
    let mut add = vec!["add", "--"];
    add.extend(files.iter().map(String::as_str));
    for args in [
        &["init", "--template=", "--initial-branch=main"][..],
        &add,
        &["commit", "-m", "Create the app"],
    ] {
        let mut command = Command::new("git");
        for key in [
            "GIT_DIR",
            "GIT_WORK_TREE",
            "GIT_INDEX_FILE",
            "GIT_COMMON_DIR",
            "GIT_OBJECT_DIRECTORY",
        ] {
            command.env_remove(key);
        }
        let status = command
            .current_dir(dir)
            .args(["-c", "core.hooksPath=", "-c", "core.fsmonitor=false"])
            .args(args)
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .stdin(Stdio::null())
            .status()
            .context("the starter was written, but Git could not start")?;
        ensure!(
            status.success(),
            "the starter was written, but git {} failed. Check your Git identity and finish the commit manually",
            args[0]
        );
    }
    Ok(())
}
