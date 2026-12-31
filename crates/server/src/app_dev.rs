//! Local development using checked static files or isolated worker modules.
mod gateway;
#[cfg(unix)]
mod open;
mod owner;
mod people;
mod roster;
mod test_run;
pub(crate) mod worker;

use std::collections::BTreeMap;
use std::io::Write as _;
use std::net::Ipv4Addr;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context as _, Result, ensure};
use axum::body::Bytes;
use ever_one_app_gateway_server::serve::{AssetLookup, LocalAsset, LocalSite, Running};
use serde_json::json;
use sha2::{Digest as _, Sha256};
use tokio::{net::TcpListener, sync::watch};

#[derive(Debug, clap::Args)]
pub(crate) struct Dev {
    #[command(subcommand)]
    action: Option<DevAction>,
    /// Folder containing .works/works.yml.
    #[arg(long, global = true, default_value = ".")]
    dir: PathBuf,
    /// Loopback port. Defaults to a free port.
    #[arg(long, default_value_t = 0)]
    port: u16,
    /// Print one machine-readable readiness record.
    #[arg(long, global = true)]
    json: bool,
}

#[derive(Debug, clap::Subcommand)]
enum DevAction {
    /// Check a fresh gateway and empty data stores, optionally with a local test command.
    Test(test_run::TestRun),
    /// List, supply or clear local worker settings. Never prints their values.
    Settings {
        #[command(subcommand)]
        action: worker::settings::Command,
    },
    /// Select a local test person by name, or Visitor to sign out.
    As { name: String },
    /// List the available local test people.
    People,
    /// Open this folder's running App. With --json, print its address without a browser.
    Open {
        /// Select a test person on the running worker before opening.
        #[arg(long = "as", value_name = "NAME")]
        person: Option<String>,
    },
}

pub(crate) struct Snapshot {
    pub(crate) document: Vec<u8>,
    pub(crate) public_access: bool,
    pub(crate) standard_output: bool,
    pub(crate) name: String,
    pub(crate) files: BTreeMap<String, Bytes>,
    pub(crate) index: bool,
}

impl Snapshot {
    pub(crate) fn new(
        document: Vec<u8>,
        public_access: bool,
        standard_output: bool,
        name: String,
        files: Vec<(String, Vec<u8>)>,
        index: bool,
    ) -> Result<Self> {
        let files = files
            .into_iter()
            .map(|(path, bytes)| (path, Bytes::from(bytes)))
            .collect::<BTreeMap<_, _>>();
        ensure!(
            files.contains_key("index.html"),
            "the static app needs index.html"
        );
        Ok(Self {
            document,
            public_access,
            standard_output,
            name,
            files,
            index,
        })
    }

    fn lookup(&self, path: &str) -> Option<LocalAsset> {
        let path = path.strip_prefix('/')?;
        if path.contains('\\')
            || path.split('/').any(|p| matches!(p, "." | ".."))
            || path.starts_with('/')
        {
            return None;
        }
        let file = if path.is_empty() || path.ends_with('/') {
            format!("{path}index.html")
        } else {
            path.to_owned()
        };
        let (file, not_found) = if self.files.contains_key(&file) {
            (file.as_str(), false)
        } else if self.index {
            ("index.html", false)
        } else {
            ("404.html", true)
        };
        Some(LocalAsset {
            bytes: self.files.get(file)?.clone(),
            media_type: ever_app_package::media_type_of(file),
            not_found,
        })
    }
}

/// Check the file identity without opening it. Aliases in a module or asset
/// directory must stop packaging even if the worker has no local prompts.
pub(crate) fn settings_file(root: &Path) -> Result<bool> {
    let file = match root.join(".ever/secrets.env").symlink_metadata() {
        Ok(info) => info,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(false),
        Err(e) => return Err(e.into()),
    };
    ensure!(
        file.is_file() && root.join(".ever").symlink_metadata()?.is_dir(),
        "use a regular .ever/secrets.env file"
    );
    #[cfg(unix)]
    ensure!(
        std::os::unix::fs::MetadataExt::nlink(&file) == 1,
        "keep .ever/secrets.env separate from App files"
    );
    Ok(true)
}

pub(crate) fn check_secrets(root: &Path) -> Result<()> {
    if !settings_file(root)? {
        return Ok(());
    }
    ignored(
        root,
        ".ever/secrets.env",
        "keep .ever/secrets.env ignored and untracked. Add .ever/ to .gitignore and if tracked run git rm --cached -- .ever/secrets.env",
    )
}

fn ignored(root: &Path, file: &str, message: &str) -> Result<()> {
    let status = std::process::Command::new("git")
        .current_dir(root)
        .env_remove("GIT_DIR")
        .env_remove("GIT_WORK_TREE")
        .env_remove("GIT_INDEX_FILE")
        .args([
            "-c",
            "core.fsmonitor=false",
            "check-ignore",
            "--quiet",
            "--",
            file,
        ])
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status()?;
    ensure!(status.success(), "{message}");
    Ok(())
}

async fn load(dir: &Path) -> Result<Snapshot> {
    let dir = dir.to_path_buf();
    tokio::task::spawn_blocking(move || {
        check_secrets(&dir)?;
        crate::app_author::preview(&dir)
    })
    .await
    .context("could not read local app")?
}

/// Installed releases and local edits use the same local gateway. A release supplies a fixed
/// snapshot while the development profile atomically replaces the files after validation.
async fn reserve(port: u16) -> Result<(TcpListener, String, String)> {
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, port)).await?;
    let port = listener.local_addr()?.port();
    let nonce = hex::encode(Sha256::digest(ever_one_crypto::random_key()?));
    let host = format!("app-{nonce:.40}.localhost");
    let url = format!("http://{host}:{port}/");
    Ok((listener, host, url))
}

async fn start(
    port: u16,
    lookup: AssetLookup,
    owner: Option<&owner::Owner>,
) -> Result<(Running, String, u16)> {
    let (listener, host, url) = reserve(port).await?;
    let port = listener.local_addr()?.port();
    let site = LocalSite {
        app: "app_local".to_owned(),
        port,
        lookup,
    };
    let running = gateway::start(listener, &host, site, owner).await?;
    Ok((running, url, port))
}

pub(crate) async fn serve_package(fixed: Snapshot) -> Result<(Running, String)> {
    let (running, url, _) = start(0, Arc::new(move |path| fixed.lookup(path)), None).await?;
    Ok((running, url))
}

async fn run(args: &Dev) -> Result<i32> {
    let root = args.dir.canonicalize().context("open the App directory")?;
    check_secrets(&root)?;
    if let Some(action) = &args.action {
        ensure!(args.port == 0, "dev subcommands do not accept a fixed port");
        let selection = || {
            let bundle = crate::app_author::preview_worker(&root)?
                .context("test people require a worker App")?;
            let people = people::Selection::for_folder(&root, &bundle.roles)?;
            Ok::<_, anyhow::Error>((people, bundle.name))
        };
        return match action {
            DevAction::Test(test) => return test.run(&root, args.json).await,
            DevAction::Settings { action } => action.run(&root, args.json),
            DevAction::As { name } => {
                let (people, app) = selection()?;
                people.select(&root, &app, name, args.json).await
            }
            DevAction::People => selection()?.0.list(args.json),
            #[cfg(unix)]
            DevAction::Open { person } => open::run(&root, person.as_deref(), args.json).await,
            #[cfg(not(unix))]
            DevAction::Open { .. } => anyhow::bail!("dev open requires a Unix preview or WSL"),
        }
        .map(|()| 0);
    }
    if let Some(bundle) = crate::app_author::preview_worker(&root)? {
        return worker::serve(
            bundle,
            args.port,
            Some(&root),
            json!({"target":"local"}),
            args.json,
        )
        .await
        .map(|()| 0);
    }
    let initial = load(&root).await?;
    let name = initial.name.clone();
    let Some(mut owner) = owner::Owner::start(&root, args.port, &name, "static", args.json).await?
    else {
        return Ok(0);
    };
    let (writer, reader) = watch::channel(Some(initial));
    let (running, url, port) = start(
        args.port,
        Arc::new(move |path| reader.borrow().as_ref()?.lookup(path)),
        Some(&owner),
    )
    .await?;
    let report =
        json!({"status":"serving","url":url,"name":name,"form":"static","gateway":"local"});
    owner.announce(port, &report)?;
    {
        let mut out = std::io::stdout().lock();
        if args.json {
            writeln!(out, "{report}")?;
        } else {
            writeln!(
                out,
                "{name}  {url}\nLocal static files through the App gateway. Refresh after saving. Ctrl+C stops the server."
            )?;
        }
        out.flush()?;
    }
    let mut paused = false;
    let stop = tokio::signal::ctrl_c();
    tokio::pin!(stop);
    loop {
        tokio::select! {
            _ = &mut stop => break,
            () = tokio::time::sleep(Duration::from_millis(750)) => {
                let next = load(&root).await.ok().filter(|s| s.name == name);
                if paused != next.is_none() {
                    paused = next.is_none();
                    owner.serving(!paused);
                    let notice = if paused {
                        "Preview paused. Check the original app name, document and public files."
                    } else { "Preview resumed." };
                    let _ = writeln!(std::io::stderr(), "{notice}");
                }
                writer.send_replace(next);
            }
        }
    }
    owner.serving(false);
    running.drain().await;
    Ok(0)
}

pub(crate) async fn command(args: Dev) -> i32 {
    match run(&args).await {
        Ok(code) => code,
        Err(error) => {
            let _ = writeln!(std::io::stderr(), "ever-one dev: {error}");
            2
        }
    }
}
