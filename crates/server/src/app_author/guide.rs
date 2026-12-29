//! Offline guidance pinned to the CLI. Never run project code or open a remote link.
use super::{DOCUMENT, SPEC_LIMIT, create_file, read_file};
use anyhow::{Context as _, Result, ensure};
use serde_json::json;
use std::io::Write as _;
use std::path::{Component, Path, PathBuf};

mod sdk;
use sdk::Installed;
const BODY: &str = include_str!("guide/authoring.md");
const PROMPT: &str = include_str!("guide/build.md");
pub(super) const STARTER: &str = include_str!("guide/starter.md");
const VERSION: &str = env!("CARGO_PKG_VERSION");
const FILE: &str = ".ever/agents/authoring.md";

#[derive(Debug, clap::Subcommand)]
pub(crate) enum Guide {
    /// Read the installed SDK guide or fall back to this CLI's offline guide.
    Show {
        #[arg(long, default_value = ".")]
        dir: PathBuf,
        /// Read one installed SDK topic, for example "identity".
        #[arg(long, conflicts_with = "bundled")]
        topic: Option<String>,
        /// Read the CLI copy without inspecting the project.
        #[arg(long)]
        bundled: bool,
    },
    /// Save this version's guidance without replacing an existing file.
    Write {
        #[arg(long, default_value = ".")]
        dir: PathBuf,
        #[arg(long)]
        json: bool,
    },
    /// Check project links and the installed SDK guide or saved CLI guide.
    Check {
        #[arg(long, default_value = ".")]
        dir: PathBuf,
        #[arg(long)]
        json: bool,
    },
}

#[derive(Debug, clap::Subcommand)]
pub(crate) enum Prompt {
    /// Print local and hosted setup instructions, including owner-only decisions.
    Setup,
    /// Print a self-contained request for a local preview with explicit approval stops.
    Build {
        /// Short, non-confidential description. Do not include URLs or credentials.
        #[arg(long)]
        idea: Option<String>,
    },
}

impl Prompt {
    pub(crate) fn print(self) -> Result<()> {
        let Self::Build { idea } = self else {
            write!(
                std::io::stdout().lock(),
                "{}",
                include_str!("guide/setup.md")
            )?;
            return Ok(());
        };
        let mut message = PROMPT.to_owned();
        if let Some(idea) = idea {
            let idea = idea.trim();
            ensure!(
                !idea.is_empty()
                    && idea.len() <= 300
                    && idea
                        .chars()
                        .all(|c| c.is_alphanumeric() || " ,-".contains(c))
                    && idea
                        .split_whitespace()
                        .all(|word| word.chars().count() <= 32),
                "provide a short, non-confidential idea in words, without addresses or credentials"
            );
            message.push_str("\nRequested idea\n\n");
            message.push_str(idea);
            message.push('\n');
        }
        write!(std::io::stdout().lock(), "{message}")?;
        Ok(())
    }
}

fn bundled() -> String {
    format!("<!-- Ever One {VERSION} -->\n{BODY}")
}

// The offline profile supports relative file links. Reject uncheckable forms
// rather than fetching, expanding or following anything outside this folder.
fn linked(root: &Path, target: &str) -> Result<()> {
    ensure!(
        !target.is_empty()
            && target
                .bytes()
                .all(|c| c.is_ascii_alphanumeric() || b"-_./".contains(&c)),
        "expected a relative local file link"
    );
    let mut path = root.to_owned();
    for component in Path::new(target).components() {
        match component {
            Component::CurDir => continue,
            Component::Normal(name) => path.push(name),
            _ => anyhow::bail!("link must stay inside the project"),
        }
        ensure!(
            !path.symlink_metadata()?.is_symlink(),
            "cannot follow links through a symlink"
        );
    }
    ensure!(
        path.symlink_metadata()?.is_file(),
        "link must name a regular file"
    );
    Ok(())
}

fn check(root: &Path, sdk: Option<&Installed>) -> Result<usize> {
    let source = String::from_utf8(read_file(&root.join("AGENTS.md"), SPEC_LIMIT)?)
        .context("expected UTF-8 AGENTS.md")?;
    ensure!(
        !source.trim().is_empty() && source.lines().count() <= 150,
        "expected 1 to 150 lines in AGENTS.md"
    );
    check_links(&source, |target| {
        if let Some(sdk) = sdk
            && sdk.linked(target)?
        {
            return Ok(());
        }
        linked(root, target)
    })
    .context("check AGENTS.md")
}

fn check_links(source: &str, mut validate: impl FnMut(&str) -> Result<()>) -> Result<usize> {
    let mut count = 0;
    for (index, line) in source.lines().enumerate() {
        let mut tail = line;
        let number = index + 1;
        ensure!(
            !(line.contains("][")
                || (line.trim_start().starts_with('[') && line.contains("]:"))
                || line.contains("<http")
                || line.contains("href=")),
            "use inline local file links at line {number}"
        );
        while let Some((_, link)) = tail.split_once("](") {
            let (target, rest) = link
                .split_once(')')
                .with_context(|| format!("incomplete link at line {number}"))?;
            validate(target)
                .with_context(|| format!("broken or unsupported link at line {number}"))?;
            count += 1;
            tail = rest;
        }
    }
    Ok(count)
}

fn present(path: &Path) -> Result<bool> {
    match path.symlink_metadata() {
        Ok(_) => Ok(true),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(e) => Err(e.into()),
    }
}

fn sync(root: &Path, write: bool) -> Result<bool> {
    let mut folder = root.to_owned();
    for part in [".ever", "agents"] {
        folder.push(part);
        if !present(&folder)? {
            if !write {
                return Ok(false);
            }
            std::fs::create_dir(&folder)?;
        }
        ensure!(
            folder.symlink_metadata()?.is_dir(),
            "expected ordinary project directories"
        );
    }
    let file = root.join(FILE);
    let text = bundled();
    if present(&file)? {
        ensure!(
            read_file(&file, SPEC_LIMIT)? == text.as_bytes(),
            "saved guide differs from this CLI. Review it with ever one app guide show and preserve your edits before writing a fresh copy"
        );
    } else if write {
        create_file(&file, text.as_bytes(), false)?;
    } else {
        return Ok(false);
    }
    Ok(true)
}

impl Guide {
    pub(super) fn command(self) -> Result<i32> {
        let (dir, write, json) = match self {
            Self::Show {
                dir,
                topic,
                bundled: use_cli,
            } => {
                let sdk = if use_cli {
                    None
                } else {
                    Installed::find(&dir.canonicalize()?)?
                };
                let guide = if let Some(sdk) = sdk {
                    sdk.show(topic.as_deref())?
                } else {
                    ensure!(topic.is_none(), "install the App SDK to read a topic");
                    bundled()
                };
                write!(std::io::stdout().lock(), "{guide}")?;
                return Ok(0);
            }
            Self::Write { dir, json } => (dir, true, json),
            Self::Check { dir, json } => (dir, false, json),
        };
        let root = dir.canonicalize()?;
        linked(&root, DOCUMENT).context("open an App folder with .works/works.yml")?;
        let sdk = Installed::find(&root)?;
        let links = if write {
            None
        } else {
            Some(check(&root, sdk.as_ref())?)
        };
        let topics = sdk.as_ref().map(Installed::check).transpose()?;
        let saved = sdk.is_none() && sync(&root, write)?;
        let mut out = std::io::stdout().lock();
        if json {
            writeln!(
                out,
                "{}",
                json!({"version":VERSION,"status":"ok","saved":saved,"links":links,
                    "sdk":sdk.as_ref().map(|s|&s.version),"topics":topics})
            )?;
        } else if let Some(sdk) = sdk {
            writeln!(
                out,
                "Using @ever-co/app-sdk {} guidance in node_modules/@ever-co/app-sdk/agents/authoring.md.",
                sdk.version
            )?;
        } else if write {
            writeln!(out, "Ever One {VERSION} guide available at {FILE}.")?;
        } else {
            writeln!(out, "AGENTS.md checked against Ever One {VERSION}.")?;
        }
        Ok(0)
    }
}
