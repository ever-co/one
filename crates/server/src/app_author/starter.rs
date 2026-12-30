//! Offline starters and the App document for adopting an existing folder.

mod web;

use super::{DOCUMENT, create_file, read_bytes};
use anyhow::{Context as _, ensure};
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

fn document(name: &str, public: bool, template: Template) -> anyhow::Result<String> {
    ensure!(
        name.len() <= 32
            && name.as_bytes().first().is_some_and(u8::is_ascii_lowercase)
            && name
                .bytes()
                .all(|ch| ch.is_ascii_lowercase() || ch.is_ascii_digit() || ch == b'-')
            && !name.ends_with('-'),
        "use 1–32 lowercase letters, digits or hyphens, beginning with a letter and ending with a letter or digit"
    );
    ensure!(
        !(template == Template::Web && public),
        "the web starter uses signed people and cannot be made public with this flag"
    );
    let mut text = format!(
        "version: 2\nkind: app\nname: '{name}'\nspec:\n  appSpecVersion: 2\n  runtime:\n    form: static\n    static:\n      dir: public\n      notFound: 404\n"
    );
    if template == Template::Worker {
        text = format!(
            "version: 2\nkind: app\nname: '{name}'\nspec:\n  appSpecVersion: 2\n  runtime:\n    form: worker\n    worker:\n      entry: dist/index.js\n      compatibilityDate: '2026-01-01'\n      nodeCompatibility: false\n"
        );
    }
    if public {
        text.push_str("  access:\n    default: public\n");
    }
    ensure!(
        read_bytes(text.as_bytes()).is_clean(),
        "the name does not pass the app specification"
    );
    Ok(text)
}

pub(super) fn init(dir: &Path, name: Option<&str>, public: bool) -> anyhow::Result<()> {
    let dir = dir
        .canonicalize()
        .context("open an existing project directory")?;
    let name = name
        .or_else(|| dir.file_name()?.to_str())
        .context("give the app a name with --name")?;
    let text = document(name, public, Template::Static)?;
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
    let text = document(name, public, template)?;
    if here {
        ensure!(
            fs::read_dir(dir)?.next().is_none(),
            "--here requires an empty directory"
        );
    } else {
        fs::create_dir(dir).context("choose a new directory name")?;
    }
    fs::create_dir(dir.join(".works"))?;
    let base = |output: &str| {
        [DOCUMENT, ".gitignore", "AGENTS.md", "README.md", output]
            .map(str::to_owned)
            .to_vec()
    };
    let files = match template {
        Template::Static => {
            create_static(dir, name, &text)?;
            base("public")
        }
        Template::Worker => {
            create_worker(dir, &text)?;
            base("dist")
        }
        Template::Web => web::write(dir, name, &app_title(name))?,
    };
    if git {
        initialize(dir, &files)?;
    }
    Ok(())
}

fn create_worker(dir: &Path, text: &str) -> anyhow::Result<()> {
    fs::create_dir(dir.join("dist"))?;
    for (path, body) in [
        (DOCUMENT, text),
        (
            "dist/index.js",
            r#"export default {
  async fetch(request) {
    const { pathname } = new URL(request.url);
    if (pathname === "/health.json") return Response.json({ status: "ok" });
    if (pathname === "/") return Response.json({ message: "Hello from your App" });
    return new Response("Not found", { status: 404 });
  },
};
"#,
        ),
        (
            "README.md",
            "# Worker App\n\nEdit `dist/index.js` and run `ever one dev`. Use a trusted workerd executable in ONE_APP_WORKERD with Bubblewrap on Linux x86-64 or WSL. The local worker has no outbound network. Run `ever one app check` before signing. Keep your private key outside this directory.\n",
        ),
        ("AGENTS.md", super::guide::STARTER),
        (
            ".gitignore",
            ".ever/\n.env*\n*.der\n*.pem\n*.key\never-app-release.json\n",
        ),
    ] {
        create_file(&dir.join(path), body.as_bytes(), false)?;
    }
    Ok(())
}

fn app_title(name: &str) -> String {
    name.split('-')
        .filter(|word| !word.is_empty())
        .map(|word| {
            let mut word = word.to_owned();
            word[0..1].make_ascii_uppercase();
            word
        })
        .collect::<Vec<_>>()
        .join(" ")
}

fn create_static(dir: &Path, name: &str, text: &str) -> anyhow::Result<()> {
    fs::create_dir(dir.join("public"))?;
    let title = app_title(name);
    for (path, body) in [
        (DOCUMENT, text),
        (
            "public/index.html",
            &include_str!("static/index.html").replace("{{title}}", &title),
        ),
        ("public/ever-app.css", include_str!("static/ever-app.css")),
        ("public/health.json", "{\"status\":\"ok\"}\n"),
        (
            "README.md",
            &format!(
                "# {title}\n\nEdit public/index.html and open it locally. Run ever-one app check to validate .works/works.yml. Publish only public files under public/. Keep your signing key outside this project. See ever-one app pack --help to sign the release attachment.\n"
            ),
        ),
        ("AGENTS.md", super::guide::STARTER),
        (
            ".gitignore",
            ".ever/\n.env*\n*.der\n*.pem\n*.key\never-app-release.json\n",
        ),
    ] {
        create_file(&dir.join(path), body.as_bytes(), false)?;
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
