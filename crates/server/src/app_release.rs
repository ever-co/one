//! Install an independently published App. No catalog, repository checkout or install scripts.
mod distribute;
pub(crate) use distribute::{Publish, Verify};
mod envelope;
mod github;
pub(crate) mod library;
mod local;
mod private;
mod publisher;
mod registry;
mod review;
mod workspace;

#[cfg(test)]
mod tests;

use std::io::{Read as _, Write as _};
use std::path::{Path, PathBuf};

use anyhow::{Context as _, Result, bail, ensure};
use clap::Parser as _;
use ever_app_package::PackageForm;
use serde_json::{Value, json};
use sha2::{Digest as _, Sha256};

use envelope::Verified;
pub(crate) use envelope::seal;
use github::Source;

use ever_one_app_release::LIMIT;

#[derive(Debug, clap::Args)]
#[command(group(clap::ArgGroup::new("remote_app").multiple(true).args(["target","server_group"])))]
#[allow(
    clippy::struct_excessive_bools,
    reason = "independent command line switches"
)]
pub(crate) struct Install {
    /// Public GitHub repository, optionally ending in /releases/tag/VERSION.
    repository: String,
    /// Trusted P-256 public key (PEM), supplied independently of the app.
    #[arg(long, group = "publisher_input")]
    publisher_key: Option<PathBuf>,
    /// Trusted SHA-256 of the publisher DER public key. Checks publisher.pem at the release tag.
    #[arg(long, group = "publisher_input", conflicts_with = "release_file")]
    publisher_sha256: Option<String>,
    /// Use this One workspace's current publisher approval for one local install.
    /// Sends the public attachment to One. Never remembers a publisher or selects a saved version.
    #[arg(long, value_name = "WORKSPACE_ID", conflicts_with_all = [
        "publisher_key", "publisher_sha256", "remember_publisher", "release_file",
        "target", "resource", "project", "server_group", "approve_plan"
    ])]
    publisher_workspace: Option<String>,
    /// Trust this explicit publisher for future local installs of just this repository.
    #[arg(long, requires = "publisher_input", conflicts_with_all = ["target", "dry_run"])]
    remember_publisher: bool,
    /// Verify a local ever-app-release.json against the named repository, offline.
    #[arg(long)]
    release_file: Option<PathBuf>,
    #[command(flatten)]
    oci: registry::Pull,
    /// Also require matching GitHub API asset metadata and SHA-256 (uses API quota).
    #[arg(long, conflicts_with_all = ["release_file","registry"])]
    require_asset_digest: bool,
    /// Require this exact S6 sha256:… package digest.
    #[arg(long)]
    digest: Option<String>,
    /// Save a verified local release without starting its gateway.
    #[arg(long, conflicts_with_all = ["target", "resource", "dry_run"])]
    no_run: bool,
    /// Use the loopback gateway for a static App or a prebuilt worker.
    #[arg(long, conflicts_with = "target")]
    local: bool,
    /// One target for a pinned container, or with --project for a public static release.
    #[arg(long, value_name = "ID")]
    target: Option<String>,
    /// Existing App project slug. Creates a public static resource in development after confirmation.
    #[arg(long, requires = "remote_app")]
    project: Option<String>,
    /// Select a healthy node in this server group. Add --target if several match.
    #[arg(long, requires = "project", conflicts_with_all = ["local","resource","remember_publisher","no_run"])]
    server_group: Option<String>,
    /// Existing non-production static resource, or a development container with --private-workspace.
    #[arg(long, value_name = "ID", conflicts_with_all = ["local", "target", "remember_publisher"])]
    resource: Option<String>,
    /// Request a private development container through the workspace's registered registry and gateway.
    /// Always plans first. A human browser session must confirm the placement.
    #[arg(long, value_name="WORKSPACE_ID",requires_all=["resource","registry"],conflicts_with_all=["publisher_workspace","target","project","server_group","no_run","local","remember_publisher"])]
    private_workspace: Option<String>,
    /// Confirm only an exact resource plan hash from a previous dry run.
    #[arg(long, conflicts_with = "dry_run")]
    approve_plan: Option<String>,
    /// Verify and report a plan. Never install, start a server or create resources.
    #[arg(long)]
    dry_run: bool,
    /// Write a machine-readable report.
    #[arg(long)]
    json: bool,
}

impl Install {
    fn record_source(&self, report: &mut Value, signature: Option<&str>, bytes: &[u8]) {
        if let Some(registry) = &self.oci.registry {
            report["registry"] = json!(registry);
            report["signatureDigest"] = json!(signature);
        } else if let Some(workspace) = &self.publisher_workspace {
            report["workspace"] = json!(workspace);
        } else {
            return;
        }
        report["attachment"] = json!(format!("sha256:{}", hex::encode(Sha256::digest(bytes))));
    }

    fn placement(&self) -> Result<Option<crate::app_link::Destination<'_>>> {
        let placement = match (&self.resource, &self.target, &self.project) {
            (Some(id), None, None) => Some(crate::app_link::Destination::Resource(id)),
            (None, target, Some(project)) => Some(crate::app_link::Destination::Project {
                project,
                target: target.as_deref(),
                group: self.server_group.as_deref(),
            }),
            _ => None,
        };
        ensure!(
            placement.is_some() || self.approve_plan.is_none(),
            "--approve-plan requires --resource or --project with --target or --server-group"
        );
        Ok(placement)
    }
}

fn read_file(path: &Path, max: usize) -> Result<Vec<u8>> {
    ensure!(
        path.symlink_metadata()?.is_file(),
        "expected a regular file"
    );
    let file = std::fs::File::open(path)?;
    let mut bytes = Vec::new();
    file.take(max as u64 + 1).read_to_end(&mut bytes)?;
    ensure!(bytes.len() <= max, "file exceeds the size limit");
    Ok(bytes)
}

fn profiles() -> Result<PathBuf> {
    let home = std::env::home_dir()
        .filter(|p| p.is_absolute())
        .context("cannot find the user home directory")?;
    Ok(home.join(".ever").join("apps"))
}

fn profile(source: &Source) -> Result<PathBuf> {
    // Even repository names reserved by a local filesystem map to safe paths.
    Ok(profiles()?.join(hex::encode(Sha256::digest(source.repository()))))
}

fn publisher(args: &Install, source: &Source) -> Result<Option<String>> {
    let stored = profile(source)?.join("publisher.pem");
    let selected = if let Some(path) = &args.publisher_key {
        path.clone()
    } else if stored.try_exists()? {
        stored
    } else if let Some(path) = std::env::var_os("ONE_APP_PUBLISHER_KEY") {
        let path = PathBuf::from(path);
        ensure!(
            path.is_absolute(),
            "ONE_APP_PUBLISHER_KEY must be an absolute path"
        );
        path
    } else {
        return Ok(None);
    };
    let pem = String::from_utf8(read_file(&selected, 4096)?).context("invalid public key")?;
    ensure!(
        ever_one_crypto::ecdsa::kid_of(&pem).is_some(),
        "expected a P-256 publisher public key"
    );
    Ok(Some(pem))
}

fn remember(dir: &Path, pem: &str) -> Result<()> {
    // Store just the validated public PEM. No project configuration or release can set this.
    std::fs::create_dir_all(dir)?;
    let path = dir.join("publisher.pem");
    match std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&path)
    {
        Ok(mut file) => {
            file.write_all(pem.as_bytes())?;
            file.sync_all()?;
        }
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
            ensure!(
                read_file(&path, 4096)? == pem.as_bytes(),
                "a different publisher is already trusted for this repository"
            );
        }
        Err(e) => return Err(e.into()),
    }
    Ok(())
}

pub(crate) fn compatible_spec(spec: &Value, remote: bool) -> Result<()> {
    for (field, value) in spec.as_object().context("missing App spec")? {
        if matches!(
            field.as_str(),
            "kind"
                | "appSpecVersion"
                | "source"
                | "blueprint"
                | "license"
                | "display"
                | "build"
                | "runtime"
                | "access"
                | "catalog"
        ) || field.starts_with("x-")
            || value.as_array().is_some_and(Vec::is_empty)
        {
            continue;
        }
        bail!("this install path cannot satisfy all declared services, settings or policies");
    }
    let access = &spec["access"];
    ensure!(
        access.is_null()
            || access
                .as_object()
                .is_some_and(|o| o.keys().all(|k| k == "default")),
        "this app needs a gateway with access rules"
    );
    if remote {
        ensure!(
            access["default"] == "public",
            "private apps require a configured App gateway"
        );
    } else {
        ensure!(
            access["default"].is_null() || access["default"] == "public",
            "the declared identity policy needs an App gateway"
        );
    }
    Ok(())
}

fn compatible(app: &Verified, remote: bool) -> Result<()> {
    compatible_spec(&app.spec, remote)?;
    if remote {
        ensure!(
            app.config.form == PackageForm::Container,
            "this One target path requires a container release"
        );
    } else if app.config.form == PackageForm::Worker {
        crate::app_dev::worker::build(&app.config.name, &app.spec, &app.worker, &app.assets)?;
    } else {
        ensure!(
            app.config.form == PackageForm::Static,
            "choose a compatible --target for a container release"
        );
        ensure!(
            app.assets.contains_key("index.html"),
            "the static release needs index.html"
        );
    }
    Ok(())
}

async fn deploy(args: &Install, target: &str, app: &Verified) -> Result<i32> {
    ensure!(
        target.starts_with("tgt_")
            && target.len() <= 128
            && target
                .bytes()
                .all(|c| c.is_ascii_alphanumeric() || b"_-".contains(&c)),
        "expected a One target id"
    );
    let image = app.image.as_deref().context("missing image")?;
    let mut words = vec![
        "ever-one",
        "deploy",
        image,
        "--name",
        &app.config.name,
        "--target",
        target,
        "--no-push",
        "--database",
        "none",
    ];
    if args.dry_run {
        words.push("--plan");
    }
    if args.json {
        words.push("--json");
    }
    // Preserve the platform's plan hash, confirmation, approval and readiness handling.
    let crate::Command::Deploy(deployment) = crate::Cli::try_parse_from(words)
        .map_err(|_| anyhow::anyhow!("could not prepare the deployment plan"))?
        .command
    else {
        bail!("unexpected deployment mode");
    };
    Ok(crate::deploy_flow_cli::command(*deployment).await)
}

struct Download {
    signature: Option<String>,
    tag: Option<String>,
    bytes: Vec<u8>,
    pem: String,
    prompted: bool,
}

async fn download(args: &Install, source: &Source) -> Result<Option<Download>> {
    if let Some(workspace) = &args.publisher_workspace {
        let (download, _) = workspace::download(
            workspace,
            source,
            args.digest.as_deref(),
            args.require_asset_digest,
        )
        .await?;
        // Workspace approval must never supersede a publisher pinned locally.
        let saved = profile(source)?.join("publisher.pem");
        if saved.try_exists()? {
            let key = String::from_utf8(read_file(&saved, 4096)?)?;
            publisher::check(&download.pem, &publisher::fingerprint(&key)?)?;
        }
        return Ok(Some(download));
    }
    let selected = publisher(args, source)?;
    if args.oci.registry.is_some() {
        let pem = selected.context("a trusted public key is required for a registry install")?;
        let registry::Fetched {
            bytes, signature, ..
        } = args.oci.fetch(source, &pem, args.digest.as_deref()).await?;
        return Ok(Some(Download {
            signature: Some(signature),
            tag: source.tag().map(str::to_owned),
            bytes,
            pem,
            prompted: false,
        }));
    }
    let pin = if selected.is_none() || args.publisher_sha256.is_some() {
        publisher::requested(args, source)?
    } else {
        None
    };
    let prompted = selected.is_none() && args.publisher_sha256.is_none();
    if selected.is_none() && pin.is_none() {
        return Ok(None);
    }
    let (tag, bytes) = if let Some(file) = &args.release_file {
        (source.tag().map(str::to_owned), read_file(file, LIMIT)?)
    } else {
        let (tag, bytes) = source.download(args.require_asset_digest).await?;
        (Some(tag), bytes)
    };
    let pem = if let Some(pem) = selected {
        if let Some(expected) = &pin {
            publisher::check(&pem, expected)?;
        }
        pem
    } else {
        publisher::resolve(
            source,
            tag.as_deref(),
            pin.as_deref().context("missing publisher")?,
        )
        .await?
    };
    Ok(Some(Download {
        signature: None,
        tag,
        bytes,
        pem,
        prompted,
    }))
}

async fn run(args: &Install) -> Result<i32> {
    let source = Source::parse(&args.repository)?;
    if let Some(workspace) = &args.private_workspace {
        return private::install(args, &source, workspace).await;
    }
    let placement = args.placement()?;
    let Some(Download {
        signature,
        tag,
        bytes,
        pem,
        prompted,
    }) = download(args, &source).await?
    else {
        return Ok(report_error(
            args.json,
            6,
            "publisher approval required; pass a trusted --publisher-key or --publisher-sha256",
        ));
    };
    let mut review = None;
    let app = if placement.is_none() && args.target.is_none() {
        let baseline = library::baseline(&profile(&source)?, &pem)?;
        let (info, candidate) = review::check(
            &source,
            tag.as_deref(),
            &bytes,
            &pem,
            baseline.as_ref(),
            args.digest.as_deref(),
        )?;
        let candidate = match candidate {
            Ok(app) => app,
            Err(error) => return review::refused(args.json, &info, &error),
        };
        // Keep ordinary success output short. A refused local install always
        // explains the authenticated requirements, even without --dry-run.
        review = args.dry_run.then_some(info);
        candidate
    } else {
        let app = envelope::verify(&source, tag.as_deref(), &bytes, &pem)?;
        ensure!(
            args.digest.as_ref().is_none_or(|d| d == &app.digest),
            "release differs from the requested digest"
        );
        compatible(&app, args.target.is_some() && placement.is_none())?;
        app
    };
    let mut report = json!({
        "repository": source.repository(), "tag": app.tag, "commit": app.config.commit,
        "publisherFingerprint": publisher::fingerprint(&pem)?,
        "package": app.digest, "publisher": app.publisher, "name": app.config.name,
        "version": app.config.version, "form": app.config.form.name(), "image": app.image,
        "assets": app.assets.len(), "target": args.target.as_deref().unwrap_or("local"),
    });
    args.record_source(&mut report, signature.as_deref(), &bytes);
    if let Some(info) = review {
        report["review"] = info;
    }
    if let Some(destination) = placement {
        ensure!(
            app.config.form == PackageForm::Static,
            "resource placement requires a static release"
        );
        compatible_spec(&app.spec, true)?;
        report["attachment"] = json!(format!("sha256:{}", hex::encode(Sha256::digest(&bytes))));
        let snapshot = envelope::snapshot(app);
        return crate::app_link::install(
            snapshot,
            destination,
            crate::app_link::Delivery {
                provenance: Some(report),
                receipts: profile(&source)?.join("uploads"),
                plan: args.dry_run,
                json: args.json,
                confirmation: crate::app_link::Confirmation::Reviewed(args.approve_plan.as_deref()),
            },
        )
        .await;
    }
    if let Some(target) = &args.target {
        return deploy(args, target, &app).await;
    }
    let dir = profile(&source)?;
    library::check_tag(&dir, &app, false)?;
    if args.dry_run {
        report["status"] = json!("verified");
        output(args.json, &report)?;
        return Ok(0);
    }
    library::require_active(&dir)?;
    if !args.no_run && app.config.form == PackageForm::Worker {
        crate::app_dev::worker::available()?;
    }
    if args.remember_publisher || (prompted && publisher::ask_to_save()) {
        remember(&dir, &pem)?;
    }
    local::install(dir, app, &bytes, report, args).await?;
    Ok(0)
}

pub(crate) fn output(json: bool, value: &Value) -> Result<()> {
    let mut stdout = std::io::stdout().lock();
    if json {
        writeln!(stdout, "{value}")?;
    } else {
        if let Some(info) = value.get("review") {
            review::display(&mut stdout, info)?;
        }
        if let Some(stores) = value["localStores"].as_array() {
            let names = stores
                .iter()
                .filter_map(Value::as_str)
                .collect::<Vec<_>>()
                .join(", ");
            writeln!(
                stdout,
                "Local development stores  {names} (private SQLite files, unencrypted)"
            )?;
        }
        if let Some(records) = value.get("records") {
            writeln!(
                stdout,
                "Records      {} ({} notice files)",
                records["digest"].as_str().unwrap_or_default(),
                records["noticeCount"]
            )?;
            if let Some(warning) = records["warning"].as_str() {
                writeln!(stdout, "{warning}")?;
            }
        }
        for field in [
            "status",
            "workspace",
            "name",
            "version",
            "repository",
            "tag",
            "commit",
            "publisherFingerprint",
            "package",
            "registry",
            "signatureDigest",
            "signature",
            "resource",
            "document",
            "image",
            "plan",
            "deployment",
            "attachment",
            "next",
            "form",
            "target",
            "previousTag",
            "outbound",
            "models",
            "latestTag",
            "latestPackage",
            "releaseFile",
            "url",
            "peopleUrl",
        ] {
            if let Some(text) = value[field].as_str() {
                writeln!(stdout, "{field:12} {text}")?;
            }
        }
    }
    stdout.flush()?;
    Ok(())
}

fn report_error(json: bool, code: i32, reason: &str) -> i32 {
    if json {
        let _ = writeln!(
            std::io::stdout(),
            "{}",
            json!({"status": if code == 6 { "approval_required" } else { "refused" }, "reason":reason, "code":code})
        );
    } else {
        let _ = writeln!(std::io::stderr(), "ever-one install: {reason}");
    }
    code
}

pub(crate) async fn command(args: Install) -> i32 {
    match run(&args).await {
        Ok(code) => code,
        Err(error) => report_error(args.json, 2, &error.to_string()),
    }
}
