//! Folder commands for existing, explicitly placed static resources.
//! Only the selected public files and App document ever enter this upload.
mod fleet;
pub(crate) use fleet::targets;
mod placement;
mod rollout;
mod status;
mod upload;

use std::io::{IsTerminal as _, Read as _, Write as _};
use std::path::Path;
use std::process::{Command, Stdio};

use anyhow::{Context as _, Result, ensure};
use ever_one_resources_api::ids;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest as _, Sha256};

use crate::app_dev::Snapshot;
use crate::resources_cli::invoke;

const LINK: &str = ".ever/link.json";

#[derive(Debug, clap::Args)]
pub(crate) struct Link {
    /// Existing explicitly placed One resource (res_…).
    resource: String,
    #[arg(long)]
    json: bool,
}

#[derive(Debug, clap::Args)]
pub(crate) struct Status {
    /// Inspect visible App resources in all App projects without a folder link.
    #[arg(long)]
    all: bool,
    /// Check local settings without contacting a platform or starting the App.
    #[arg(long, conflicts_with = "all")]
    local: bool,
    #[arg(long)]
    json: bool,
}

#[derive(Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
struct Binding {
    schema: u8,
    app: String,
    platform: String,
    resource: String,
    project: String,
    environment: String,
    target: String,
    /// Pin the full placement including pool, constraints and configuration outside source.
    settings: String,
    destination: placement::Target,
}

pub(crate) fn platform() -> Result<String> {
    let value = std::env::var("ONE_URL").context("provide ONE_URL and ONE_API_KEY")?;
    let parsed = url::Url::parse(&value).ok().context("invalid ONE_URL")?;
    ensure!(
        (parsed.scheme() == "https"
            || (parsed.scheme() == "http"
                && matches!(parsed.host_str(), Some("localhost" | "127.0.0.1" | "[::1]"))))
            && parsed.username().is_empty()
            && parsed.password().is_none()
            && parsed.query().is_none()
            && parsed.fragment().is_none(),
        "use an HTTPS platform URL or local loopback"
    );
    Ok(parsed.to_string().trim_end_matches('/').to_owned())
}

fn output(json: bool, value: &Value) -> Result<()> {
    let mut out = std::io::stdout().lock();
    if json {
        writeln!(out, "{value}")?;
    } else {
        for key in [
            "name",
            "configuredHosts",
            "state",
            "history",
            "lastDeployment",
            "lastState",
            "lastRelease",
            "lastBuild",
            "needsAttention",
            "repository",
            "tag",
            "package",
            "publisherFingerprint",
            "resource",
            "platform",
            "project",
            "environment",
            "target",
            "targetKind",
            "serverGroup",
            "gitops",
            "projectSlug",
            "exposure",
            "deployment",
            "build",
            "release",
            "reason",
            "content",
            "planHash",
            "files",
            "generation",
            "observedGeneration",
            "ready",
        ] {
            if let Some(v) = value.get(key).filter(|v| !v.is_null()) {
                let text = v.as_str().map_or_else(|| v.to_string(), str::to_owned);
                writeln!(out, "{key:12} {text}")?;
            }
        }
        if let Some(next) = value["next"].as_str() {
            writeln!(out, "Next: {next}")?;
        }
    }
    Ok(())
}

fn finish(result: Result<i32>, json: bool) -> i32 {
    match result {
        Ok(code) => code,
        Err(error) => {
            if json {
                let _ = output(
                    true,
                    &json!({"state":"error","reason":error.to_string(),"code":2}),
                );
            } else {
                let _ = writeln!(std::io::stderr(), "ever-one: {error}");
            }
            2
        }
    }
}

fn protected_path() -> Result<()> {
    let directory = Path::new(".ever");
    if let Ok(meta) = directory.symlink_metadata() {
        ensure!(
            meta.is_dir() && !meta.is_symlink(),
            ".ever must be a regular directory"
        );
    }
    let root = std::env::current_dir()?.canonicalize()?;
    if root.ancestors().any(|dir| dir.join(".git").exists()) {
        let ignored = Command::new("git")
            .args([
                "-c",
                "core.fsmonitor=false",
                "check-ignore",
                "--quiet",
                "--",
                LINK,
            ])
            .env_remove("GIT_DIR")
            .env_remove("GIT_INDEX_FILE")
            .env_remove("GIT_WORK_TREE")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()?;
        ensure!(
            ignored.success(),
            "keep .ever/ ignored and untracked before linking"
        );
    }
    Ok(())
}

/// Record the binding outside the checkout too. Copying an ignored file into a fresh
/// project must never select a remote resource for an unattended deploy.
fn approval(binding: &Binding) -> Result<std::path::PathBuf> {
    let path = std::env::current_dir()?.canonicalize()?;
    let mut hash = Sha256::new();
    hash.update(path.as_os_str().as_encoded_bytes());
    hash.update([0]);
    hash.update(serde_json::to_vec(binding)?);
    let home = std::env::home_dir()
        .filter(|h| h.is_absolute())
        .context("cannot find the user home directory")?;
    Ok(home
        .join(".ever")
        .join("approved-links")
        .join(hex::encode(hash.finalize())))
}

fn read() -> Result<Binding> {
    protected_path()?;
    let path = Path::new(LINK);
    ensure!(
        path.symlink_metadata()?.is_file(),
        "use a regular link file"
    );
    let mut data = Vec::new();
    std::fs::File::open(path)?
        .take(8193)
        .read_to_end(&mut data)?;
    ensure!(data.len() <= 8192, "oversized link file");
    let binding: Binding = serde_json::from_slice(&data)
        .ok()
        .context("invalid .ever/link.json")?;
    ensure!(
        binding.schema == 1 && platform()? == binding.platform,
        "platform differs from the folder link"
    );
    Ok(binding)
}

pub(crate) async fn get(id: &str) -> Result<Value> {
    ensure!(
        ids::is_id(id, ids::RESOURCE),
        "expected a One resource id (res_…)"
    );
    let (ok, resource) = invoke("resources.get", &json!({"resource":id}))
        .await
        .map_err(|_| {
            anyhow::anyhow!("could not read the resource; check ONE_URL and ONE_API_KEY")
        })?;
    ensure!(
        ok && resource["id"] == id && resource["deleted_at"].is_null(),
        "resource is unavailable"
    );
    Ok(resource)
}

fn field(value: &Value) -> Result<String> {
    Ok(value
        .as_str()
        .filter(|s| {
            !s.is_empty()
                && s.len() <= 160
                && s.bytes()
                    .all(|c| c.is_ascii_alphanumeric() || b"-_.".contains(&c))
        })
        .context("missing or invalid resource field")?
        .to_owned())
}

async fn bind(app: &Snapshot, resource: &Value, platform: String) -> Result<Binding> {
    ensure!(app.standard_output, "the App needs prebuilt public/ files");
    bind_from_name(&app.name, resource, platform).await
}

async fn bind_from_name(name: &str, resource: &Value, platform: String) -> Result<Binding> {
    ensure!(
        resource["name"] == name && resource["kind"] == "app",
        "link the matching App resource"
    );
    let mut spec = resource["spec"].clone();
    let source = spec
        .as_object_mut()
        .context("missing resource spec")?
        .remove("source");
    ensure!(
        source.is_none_or(|s| matches!(s["kind"].as_str(), Some("upload" | "none")))
            && spec["image"].is_null(),
        "the resource already builds from another source"
    );
    ensure!(
        spec["build"]["strategy"] == "static"
            && spec["build"]["output_dir"] == "public"
            && spec["build"]["commands"].is_null(),
        "both app and resource must serve prebuilt public/ files"
    );
    let placement = &resource["placement"];
    let settings = json!([spec, placement, resource["environment_id"]]);
    let target = field(&placement["target"])?;
    let group = placement["constraints"]
        .get("group")
        .map(field)
        .transpose()?;
    let destination = placement::Target::read(&target, group.as_deref()).await?;
    destination.exposure(&spec)?;
    Ok(Binding {
        schema: 1,
        app: name.to_owned(),
        platform,
        resource: field(&resource["id"])?,
        project: field(&resource["project_id"])?,
        environment: field(&resource["environment"])?,
        target,
        destination,
        settings: hex::encode(Sha256::digest(serde_json::to_vec(&settings)?)),
    })
}

fn report(binding: &Binding, resource: &Value) -> Value {
    let mut value = json!({"name":binding.app, "resource":binding.resource, "project":binding.project,
           "environment":binding.environment, "target":binding.target,
           "generation":resource["generation"].as_i64(),
           "release":field(&resource["current_release_id"]).ok()});
    binding.destination.describe(&mut value);
    if let Ok(Some(exposure)) = binding.destination.exposure(&resource["spec"]) {
        value["exposure"] = json!(exposure);
    }
    value
}

async fn snapshot() -> Result<Snapshot> {
    let root = std::env::current_dir()?;
    crate::app_dev::check_secrets(&root)?;
    tokio::task::spawn_blocking(move || crate::app_author::preview(&root)).await?
}

fn save_link(binding: &Binding) -> Result<()> {
    protected_path()?;
    if Path::new(LINK).try_exists()? {
        ensure!(
            &read()? == binding,
            "folder is already linked to different settings"
        );
    } else {
        std::fs::create_dir_all(".ever")?;
        let mut file = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(LINK)?;
        file.write_all(&serde_json::to_vec_pretty(binding)?)?;
        file.sync_all()?;
    }
    let marker = approval(binding)?;
    std::fs::create_dir_all(marker.parent().context("missing link profile")?)?;
    if !marker.try_exists()? {
        std::fs::OpenOptions::new()
            .create_new(true)
            .write(true)
            .open(marker)?;
    }
    Ok(())
}

async fn connect(args: &Link) -> Result<i32> {
    let app = snapshot().await?;
    protected_path()?;
    let url = platform()?;
    let resource = get(&args.resource).await?;
    let binding = bind(&app, &resource, url).await?;
    if !app.public_access {
        output(
            args.json,
            &json!({"state":"approval_required","name":app.name,
            "next":"Use a gateway for a private app. Only link an explicitly public static app to a public resource."}),
        )?;
        return Ok(6);
    }
    save_link(&binding)?;
    let mut result = report(&binding, &resource);
    result["state"] = json!("linked");
    result["next"] = json!("ever one deploy --plan");
    output(args.json, &result)?;
    Ok(0)
}

pub(crate) async fn link(args: Link) -> i32 {
    finish(connect(&args).await, args.json)
}

async fn linked(app: &Snapshot) -> Result<(Binding, Value)> {
    let binding = read()?;
    ensure!(
        approval(&binding)?
            .symlink_metadata()
            .is_ok_and(|m| m.is_file() && m.len() == 0),
        "link this App on this computer with ever one link <resource>"
    );
    ensure!(
        binding.app == app.name,
        "this link belongs to a different app"
    );
    let resource = get(&binding.resource).await?;
    ensure!(
        bind(app, &resource, platform()?).await? == binding,
        "resource settings or placement changed; review the link"
    );
    Ok((binding, resource))
}

async fn inspect(json: bool) -> Result<i32> {
    let app = snapshot().await?;
    if !Path::new(LINK).try_exists()? {
        output(
            json,
            &json!({"name":app.name,"state":"unlinked","next":"ever one link <resource> or ever one deploy --app-project <slug> --target <id> --plan"}),
        )?;
        return Ok(1);
    }
    let (binding, resource) = linked(&app).await?;
    let mut result = report(&binding, &resource);
    status::describe(&resource, &mut result).await?;
    let attention = result["needsAttention"] == true;
    if !attention {
        result["next"] = json!("ever one deploy --plan");
    }
    output(json, &result)?;
    Ok(i32::from(attention))
}

fn local_status(machine: bool) -> Result<i32> {
    let root = std::env::current_dir()?.canonicalize()?;
    crate::app_dev::check_secrets(&root)?;
    let worker = crate::app_author::preview_worker(&root)?;
    let (name, form, settings, complete) = if let Some(bundle) = &worker {
        (
            bundle.name.clone(),
            "worker",
            bundle.settings(),
            bundle.check_settings().is_ok(),
        )
    } else {
        (
            crate::app_author::preview(&root)?.name,
            "static",
            std::collections::BTreeMap::new(),
            true,
        )
    };
    let next = if complete {
        "ever one dev"
    } else {
        "Supply required values in .ever/secrets.env"
    };
    if machine {
        output(
            true,
            &json!({"name":name, "form":form, "target":"local","settings":settings, "settingsComplete":complete, "next":next}),
        )?;
    } else {
        let mut out = std::io::stdout().lock();
        writeln!(out, "{name}  {form}  local")?;
        for (setting, state) in settings {
            writeln!(out, "{setting}  {state}")?;
        }
        writeln!(out, "Next  {next}")?;
    }
    Ok(i32::from(!complete))
}

pub(crate) async fn status(args: Status) -> i32 {
    let report = async {
        if args.local {
            local_status(args.json)
        } else if args.all {
            status::all(args.json).await
        } else {
            inspect(args.json).await
        }
    };
    let result = tokio::time::timeout(std::time::Duration::from_secs(60), report)
        .await
        .unwrap_or_else(|_| {
            Err(anyhow::anyhow!(
                "status timed out. Check the platform connection"
            ))
        });
    finish(result, args.json)
}

fn receipt(root: &Path, binding: &Binding, upload: &str) -> std::path::PathBuf {
    let name = hex::encode(Sha256::digest(format!(
        "{}:{}:{}:{}:{upload}",
        binding.platform, binding.resource, binding.settings, binding.destination.hash
    )));
    root.join(format!("upload-{name}"))
}

pub(crate) enum Destination<'a> {
    Resource(&'a str),
    Project {
        project: &'a str,
        target: Option<&'a str>,
        group: Option<&'a str>,
    },
}

pub(crate) enum Confirmation<'a> {
    Created,
    Linked(bool),
    Reviewed(Option<&'a str>),
}

pub(crate) struct Delivery<'a> {
    pub(crate) provenance: Option<Value>,
    pub(crate) receipts: std::path::PathBuf,
    pub(crate) plan: bool,
    pub(crate) json: bool,
    pub(crate) confirmation: Confirmation<'a>,
}

impl Delivery<'_> {
    fn show(&self, result: &Value) -> Result<()> {
        if self.provenance.is_some() && self.json {
            let mut record = result.clone();
            record["status"] = result["state"].clone();
            output(true, &record)
        } else {
            output(self.json, result)
        }
    }

    fn next(&self, binding: &Binding) -> Value {
        if self.provenance.is_some() {
            json!(format!("ever one resources get {}", binding.resource))
        } else {
            json!("ever one status")
        }
    }
}

pub(crate) async fn install(
    app: Snapshot,
    destination: Destination<'_>,
    delivery: Delivery<'_>,
) -> Result<i32> {
    ensure!(
        app.public_access && app.standard_output,
        "expected public assets in public/"
    );
    let url = platform()?;
    let app = tokio::task::spawn_blocking(move || {
        crate::app_author::check_upload(&app)?;
        Ok::<_, anyhow::Error>(app)
    })
    .await??;
    let id = match destination {
        Destination::Resource(id) => id,
        Destination::Project {
            project,
            target,
            group,
        } => {
            let id = fleet::resolve(target, group).await?;
            return placement::install(app, project, &id, group, delivery).await;
        }
    };
    let resource = get(id).await?;
    let binding = bind(&app, &resource, url).await?;
    send(app, binding, resource, &delivery).await
}

async fn apply(plan: bool, yes: bool, json: bool) -> Result<i32> {
    let app = snapshot().await?;
    if !Path::new(LINK).try_exists()? {
        if plan || yes || json || !std::io::stdin().is_terminal() {
            output(
                json,
                &json!({"state":"unlinked","name":app.name,"files":app.files.len(),
                "next":"ever one link <resource> or ever one deploy --app-project <slug> --target <id> --plan"}),
            )?;
            return Ok(6);
        }
        let mut line = String::new();
        write!(std::io::stderr(), "One resource to link (res_…): ")?;
        std::io::stderr().flush()?;
        std::io::stdin().read_line(&mut line)?;
        let code = connect(&Link {
            resource: line.trim().to_owned(),
            json: false,
        })
        .await?;
        if code != 0 {
            return Ok(code);
        }
    }
    let (binding, resource) = linked(&app).await?;
    let delivery = Delivery {
        provenance: None,
        receipts: Path::new(".ever").to_path_buf(),
        plan,
        json,
        confirmation: Confirmation::Linked(yes),
    };
    send(app, binding, resource, &delivery).await
}

async fn reconfirm(binding: &Binding, generation: i64) -> Result<()> {
    let current = get(&binding.resource).await?;
    ensure!(
        current["generation"] == generation
            && bind_from_name(&binding.app, &current, binding.platform.clone()).await? == *binding,
        "review the changed destination before uploading"
    );
    Ok(())
}

async fn send(
    app: Snapshot,
    binding: Binding,
    mut resource: Value,
    delivery: &Delivery<'_>,
) -> Result<i32> {
    let mut result = delivery.provenance.clone().unwrap_or_else(|| json!({}));
    if let Some(fields) = report(&binding, &resource).as_object() {
        result
            .as_object_mut()
            .context("missing report")?
            .extend(fields.clone());
    }
    result["files"] = json!(app.files.len());
    if !app.public_access || binding.environment.eq_ignore_ascii_case("production") {
        result["state"] = json!("approval_required");
        result["next"] = json!(
            "This route needs explicit public access and a non-production resource. Use an App gateway for private access."
        );
        delivery.show(&result)?;
        return Ok(6);
    }
    let generation = resource["generation"]
        .as_i64()
        .context("missing resource generation")?;
    let archive = upload::Archive::prepare(app).await?;
    result["content"] = json!(format!("sha256:{}", archive.digest));
    if let Some(id) = rollout::previous(delivery, &binding, &resource, &archive.digest) {
        return rollout::follow(delivery, &binding, &id, result, true).await;
    }
    result["state"] = json!("planned");
    let yes = match delivery.confirmation {
        Confirmation::Created => true,
        Confirmation::Linked(yes) => {
            result["next"] = json!("ever one deploy");
            yes
        }
        Confirmation::Reviewed(expected) => {
            let inputs = serde_json::to_vec(&("ever-one-static-rollout-v1", &binding, &result))?;
            let hash = format!("sha256:{}", hex::encode(Sha256::digest(inputs)));
            ensure!(
                expected.is_none_or(|value| value == hash),
                "the release or resource plan changed; review a fresh dry run"
            );
            result["planHash"] = json!(hash);
            result["next"] = json!("Review this plan before confirming with --approve-plan.");
            expected.is_some()
        }
    };
    if delivery.plan || (!delivery.json && !matches!(delivery.confirmation, Confirmation::Created))
    {
        delivery.show(&result)?;
    }
    if delivery.plan {
        return Ok(0);
    }
    let question = format!(
        "Build and deploy the checked static files for {} to {} on {} ({})?",
        binding.app, binding.resource, binding.target, binding.environment
    );
    let approved = crate::discovery_cli::confirmed(
        yes,
        !delivery.json && std::io::stdin().is_terminal(),
        &question,
        &mut std::io::stdin().lock(),
        &mut std::io::stderr(),
    )
    .unwrap_or(false);
    if !approved {
        result["state"] = json!("approval_required");
        result["next"] = json!("Review the plan in a terminal before continuing.");
        delivery.show(&result)?;
        return Ok(6);
    }
    reconfirm(&binding, generation).await?;
    if delivery
        .provenance
        .as_ref()
        .is_some_and(|p| p["source"] == "folder")
    {
        save_link(&binding)?;
    }
    std::fs::create_dir_all(&delivery.receipts)?;
    let digest = archive.digest.clone();
    let upload = archive.upload(&binding).await?;
    resource["spec"]["source"] = json!({"kind":"upload","upload_id":upload});
    let (ok, updated) = invoke(
        "resources.update",
        &json!({
            "resource":binding.resource, "spec":resource["spec"], "expected_generation":generation
        }),
    )
    .await
    .map_err(|_| anyhow::anyhow!("could not confirm the source update; inspect the resource"))?;
    ensure!(
        ok && updated["id"] == binding.resource && updated["spec"]["source"]["upload_id"] == upload,
        "source update was not confirmed; inspect the resource before trying again"
    );
    ensure!(
        updated["generation"].as_i64() == generation.checked_add(1)
            && bind_from_name(&binding.app, &updated, binding.platform.clone()).await? == binding,
        "placement or resource settings changed before rollout"
    );
    rollout::start(delivery, &binding, &updated, &upload, digest, result).await
}

pub(crate) async fn first_deploy(
    project: &str,
    target: Option<&str>,
    group: Option<&str>,
    approval: Option<&str>,
    plan: bool,
    json: bool,
) -> i32 {
    finish(
        placement::folder(project, target, group, approval, plan, json).await,
        json,
    )
}

pub(crate) async fn deploy(plan: bool, yes: bool, json: bool) -> i32 {
    finish(apply(plan, yes, json).await, json)
}
