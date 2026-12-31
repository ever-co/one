//! Offline author commands for the app document and a signed release.
//! No platform login, repository checkout, build command or install hook is needed.

mod draft;
mod guide;
pub(crate) use guide::Prompt;
mod pack;
pub(crate) use pack::{check_upload, preview, preview_worker};
mod sessions;
mod starter;
mod target;
#[cfg(test)]
mod tests;

use anyhow::{Context as _, ensure};
use clap::Subcommand;
use ever_one_app_document::{Read as Document, read_bytes};
use serde_json::json;
use std::fs::{self, File, OpenOptions};
use std::io::{Read as _, Write as _};
use std::path::{Path, PathBuf};

const DOCUMENT: &str = ".works/works.yml";
const SPEC_LIMIT: u64 = 256 * 1024;

#[derive(Debug, Subcommand)]
pub(crate) enum Action {
    /// Save a private starter choice or open it locally (App Studio workspace).
    Sessions {
        #[command(subcommand)]
        action: sessions::Command,
    },
    /// Read, save or verify offline project guidance.
    Guide {
        #[command(subcommand)]
        action: guide::Guide,
    },
    /// List healthy workspace targets, optionally limited to a server group.
    Targets {
        /// Print a fresh S1 JSON capability report for this workspace target.
        #[arg(long, value_name = "TARGET")]
        report: Option<String>,
        #[arg(long)]
        server_group: Option<String>,
        #[arg(long)]
        json: bool,
    },
    /// List remembered local releases and verify them offline.
    List {
        /// Show archived Apps instead.
        #[arg(long)]
        archived: bool,
        #[arg(long)]
        json: bool,
    },
    /// Copy the verified signed attachment offline without overwriting an existing file.
    Export(crate::app_release::library::retention::Export),
    /// Retire a local installation. Keeps the signed releases and the publisher.
    Archive(crate::app_release::library::retention::Change),
    /// Reopen an archived installation for use with app run.
    Restore(crate::app_release::library::retention::Change),
    /// Verify and list saved local versions without network access.
    Versions(crate::app_release::library::history::Versions),
    /// Select a verified retained local version. Leaves running gateways unchanged.
    Rollback(crate::app_release::library::history::Rollback),
    /// Reopen a remembered App offline by name or repository.
    Run(crate::app_release::library::Select),
    /// Review a signed release, or select it locally with an exact package digest.
    Update(crate::app_release::library::history::Update),
    /// Compare a local App with the signed latest public release. Makes no changes.
    CheckUpdate(crate::app_release::library::Select),
    /// Create an offline static, worker or full web project.
    New {
        /// Lowercase slug. Omit for a guided start, or use the empty folder's name with --here.
        name: Option<String>,
        /// Offline starter. Named projects use static unless specified.
        #[arg(long, value_enum)]
        template: Option<starter::Template>,
        /// Create in the current directory. It must be empty.
        #[arg(long)]
        here: bool,
        /// Allow public access when deployed. Local development still uses loopback.
        #[arg(long)]
        public: bool,
        /// Skip local Git initialization and the first commit.
        #[arg(long)]
        no_git: bool,
    },
    /// Inspect a local folder and propose an App document without writing or running it.
    Draft {
        #[arg(long, default_value = ".")]
        dir: PathBuf,
        #[arg(long)]
        name: Option<String>,
        #[arg(long)]
        json: bool,
    },
    /// Add a private document from a reviewed draft, or initialize a static site in public/.
    Init {
        #[arg(long, default_value = ".")]
        dir: PathBuf,
        /// Allow public access when deployed. Omit for a private App.
        #[arg(long)]
        public: bool,
        /// Write the exact proposal selected by its SHA-256 digest.
        #[arg(long, conflicts_with = "public")]
        from_draft: Option<String>,
        /// Default to the project's folder name.
        #[arg(long)]
        name: Option<String>,
    },
    /// Check the document locally, without running a build or contacting a target.
    Check {
        #[arg(default_value = DOCUMENT)]
        file: PathBuf,
        #[command(flatten)]
        check: target::TargetOptions,
        #[arg(long)]
        json: bool,
    },
    /// Generate a publisher signing key. Keep the private file outside the project.
    Keygen {
        /// New private file (PKCS#8 DER).
        #[arg(long)]
        out: PathBuf,
        /// Public verification key. Defaults to the same path with extension .pem.
        #[arg(long)]
        public: Option<PathBuf>,
    },
    /// Package prebuilt files and sign the release attachment. No project code runs.
    Pack(pack::Options),
    /// Check a local or OCI release, or verify a public release against a workspace.
    Verify(crate::app_release::Verify),
    /// Publish a signed App to a public GitHub release or an OCI registry. Plans by default.
    Publish(crate::app_release::Publish),
}

pub(crate) async fn command(action: Action) -> i32 {
    match &action {
        Action::Sessions { action } => return action.command().await,
        Action::Draft { dir, name, json } => {
            return draft::command(dir, name.as_deref(), *json, None).await;
        }
        Action::Init {
            dir,
            name,
            from_draft: Some(pin),
            ..
        } => return draft::command(dir, name.as_deref(), false, Some(pin)).await,
        Action::Targets {
            server_group,
            report,
            json,
        } => {
            return crate::app_link::targets(server_group.as_deref(), report.as_deref(), *json)
                .await;
        }
        Action::Run(options) => return options.command(false).await,
        Action::Update(options) => return options.command().await,
        Action::CheckUpdate(options) => return options.command(true).await,
        _ => {}
    }
    match tokio::task::spawn_blocking(move || run(action)).await {
        Ok(Ok(code)) => code,
        Ok(Err(error)) => {
            let _ = writeln!(std::io::stderr(), "ever-one app: {error:#}");
            2
        }
        Err(_) => {
            let _ = writeln!(
                std::io::stderr(),
                "ever-one app: the operation did not finish"
            );
            2
        }
    }
}

fn run(action: Action) -> anyhow::Result<i32> {
    let report = match action {
        Action::Guide { action } => return action.command(),
        Action::List { json, archived } => {
            return crate::app_release::library::list(json, archived);
        }
        Action::Export(options) => return Ok(options.command()),
        Action::Archive(options) => return Ok(options.command(true)),
        Action::Restore(options) => return Ok(options.command(false)),
        Action::Versions(options) => return options.command(),
        Action::Rollback(options) => return Ok(options.command()),
        Action::Draft { .. }
        | Action::Init {
            from_draft: Some(_),
            ..
        }
        | Action::Sessions { .. }
        | Action::Targets { .. }
        | Action::Run(_)
        | Action::CheckUpdate(_)
        | Action::Update(_) => {
            anyhow::bail!("requires the asynchronous App handler")
        }
        Action::New {
            name,
            here,
            no_git,
            public,
            template,
        } => {
            let (name, template) = starter::choose(name, template, here, public)?;
            let target = if here {
                Path::new(".")
            } else {
                Path::new(&name)
            };
            starter::create(target, &name, here, !no_git, public, template)?;
            let prefix = if here {
                String::new()
            } else {
                format!("cd ./{name} && ")
            };
            match template {
                starter::Template::Web => format!(
                    "Created {name}. Run {prefix}ever one dev\nOpen the test people link and choose Ana to edit notes. See README.md to rebuild the page and worker."
                ),
                starter::Template::Worker => {
                    format!("Created {name}. Edit dist/index.js.\nRun {prefix}ever-one dev")
                }
                starter::Template::Static => {
                    format!("Created {name}. Edit public/index.html.\nRun {prefix}ever-one dev")
                }
            }
        }
        Action::Init {
            dir,
            name,
            public,
            from_draft: None,
        } => {
            starter::init(&dir, name.as_deref(), public)?;
            format!(
                "Created {}. Set the static output folder before packing.",
                dir.join(DOCUMENT).display()
            )
        }
        Action::Check { file, check, json } => return check.run(&file, json),
        Action::Keygen { out, public } => {
            let public = public.unwrap_or_else(|| out.with_extension("pem"));
            keygen(&out, &public)?;
            format!(
                "Created a private signing key. Share only the public key at {}.",
                public.display()
            )
        }
        Action::Verify(options) => return options.run(),
        Action::Publish(options) => return options.run(),
        Action::Pack(options) => pack::publish(&options)?,
    };
    writeln!(std::io::stdout(), "{report}")?;
    Ok(0)
}

// Never echo document contents or suggested replacement text in a diagnostic.
fn check_json(read: &Document) -> serde_json::Value {
    let issues: Vec<_> = read
        .issues
        .iter()
        .map(|issue| {
            json!({
                "code": issue.code.as_str(), "level": issue.level,
                "line": issue.line, "column": issue.column,
            })
        })
        .collect();
    json!({"valid": read.is_clean(), "version": read.version, "issues": issues})
}

fn check_report(read: &Document, json_output: bool) -> String {
    if json_output {
        return check_json(read).to_string();
    }
    let mut lines: Vec<_> = read
        .issues
        .iter()
        .map(|i| {
            format!(
                "{}:{} {} ({:?})",
                i.line,
                i.column,
                i.code.as_str(),
                i.level
            )
        })
        .collect();
    lines.push(
        if read.is_clean() {
            "Document valid."
        } else {
            "Document invalid."
        }
        .to_owned(),
    );
    lines.join("\n")
}

fn read_file(path: &Path, limit: u64) -> anyhow::Result<Vec<u8>> {
    let meta =
        fs::symlink_metadata(path).with_context(|| format!("cannot inspect {}", path.display()))?;
    ensure!(
        meta.is_file() && meta.len() <= limit,
        "expected a regular file up to {limit} bytes at {}",
        path.display()
    );
    let mut bytes = Vec::new();
    File::open(path)?.take(limit + 1).read_to_end(&mut bytes)?;
    ensure!(bytes.len() as u64 <= limit, "file exceeds the size limit");
    Ok(bytes)
}

pub(crate) fn create_file(path: &Path, bytes: &[u8], private: bool) -> anyhow::Result<()> {
    let mut options = OpenOptions::new();
    options.create_new(true).write(true);
    #[cfg(unix)]
    if private {
        use std::os::unix::fs::OpenOptionsExt as _;
        options.mode(0o600);
    }
    #[cfg(not(unix))]
    let _ = private;
    options
        .open(path)
        .with_context(|| format!("cannot create {} without overwriting", path.display()))?
        .write_all(bytes)?;
    Ok(())
}

fn keygen(out: &Path, public: &Path) -> anyhow::Result<()> {
    ensure!(
        out != public,
        "choose different files for the private and public keys"
    );
    ensure!(!public.try_exists()?, "the public key file already exists");
    let (key, pem) = ever_one_crypto::ecdsa::generate_p256()?;
    create_file(out, &key, true)?;
    create_file(public, pem.as_bytes(), false)
}
