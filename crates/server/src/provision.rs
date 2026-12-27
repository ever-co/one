//! `ever-one provision` (spec 015 decision 24; it creates, reads, stops, starts and destroys
//! machines): the operator CLI over the Provisioner API. One door: quotas, target policy,
//! idempotency, audit and the export gate apply to operators exactly as to Ever Ops. It
//! authenticates as a registered caller (`ever-one-ops`) with a client certificate.
//!
//! Exit codes (PS §11.1): `0` done (`create`: the machine runs), `2` refused (validation, policy,
//! quota, protection — any `4xx`), `3` a backend or server error (`machine.failed`, any `5xx`, the
//! listener unreachable), `4` a timeout. The enrollment token is never a flag and never printed:
//! `--token-file` reads one the controller minted, `--mint-token` writes a new one into a new file
//! (owner-only where the OS has modes) and prints only its SHA-256.

use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::Context as _;
use ever_one_platform_api::provisioner::{
    DestroyRequest, EnrollmentToken, ImageChoice, MachineRequest, MachineSpec, MachineState,
    MachineView, StopRequest,
};
use ever_one_platform_client::{
    CapacityQuery, ClientConfig, ClientError, MachineQuery, PlatformClient,
};
use serde_json::Value;

/// Refused by the API (validation, policy, quota, protection).
pub(crate) const EXIT_REFUSED: i32 = 2;
/// A backend or server error.
pub(crate) const EXIT_BACKEND: i32 = 3;
/// Waited too long.
pub(crate) const EXIT_TIMEOUT: i32 = 4;

/// How to reach the Provisioner API.
#[derive(Debug, Clone, clap::Args)]
pub(crate) struct Connection {
    /// The platform listener (`https://…:9443`).
    #[arg(long, env = "ONE_PROVISION_URL", global = true)]
    pub(crate) url: Option<String>,
    /// The caller certificate (PEM).
    #[arg(long, env = "ONE_PROVISION_CERT", global = true)]
    pub(crate) cert: Option<PathBuf>,
    /// The caller key (PEM).
    #[arg(long, env = "ONE_PROVISION_KEY", global = true)]
    pub(crate) key: Option<PathBuf>,
    /// The caller CA that signed the listener (PEM).
    #[arg(long, env = "ONE_PROVISION_CA", global = true)]
    pub(crate) ca: Option<PathBuf>,
    /// The human behind the request, for the audit log (`staff:<email>`).
    #[arg(long, env = "ONE_PROVISION_SUBJECT", global = true)]
    pub(crate) subject: Option<String>,
}

/// `ever-one provision create`.
#[derive(Debug, Clone, clap::Args)]
pub(crate) struct Create {
    /// The tenant (Ever Ops: the provider id).
    #[arg(long)]
    pub(crate) tenant: String,
    /// The tenant's client (required for production and trial).
    #[arg(long)]
    pub(crate) client: Option<String>,
    /// The agent slug (label `agent`).
    #[arg(long)]
    pub(crate) agent: String,
    /// `engineer`, `senior`, `lead` or `specialist` (label `tier`; sizes the machine).
    #[arg(long, value_parser = ["engineer", "senior", "lead", "specialist"])]
    pub(crate) tier: String,
    /// `auto` (the target policy decides) or a backend.
    #[arg(long, default_value = "auto")]
    pub(crate) backend: String,
    /// One target the policy allows.
    #[arg(long)]
    pub(crate) target: Option<String>,
    /// `small`, `standard`, `heavy` or `xheavy` (default: the tier's).
    #[arg(long, value_parser = ["small", "standard", "heavy", "xheavy"])]
    pub(crate) size: Option<String>,
    /// The residency code.
    #[arg(long, default_value = "eu")]
    pub(crate) residency: String,
    /// `production`, `trial` or `eval`.
    #[arg(long, default_value = "production", value_parser = ["production", "trial", "eval"])]
    pub(crate) mode: String,
    /// An automated agent (`managed: false`).
    #[arg(long)]
    pub(crate) automated: bool,
    /// The engagement (label `engagement`; Ever Ops requires it for production and trial).
    #[arg(long)]
    pub(crate) engagement: Option<String>,
    /// The team engagement (label `team_engagement`).
    #[arg(long)]
    pub(crate) team_engagement: Option<String>,
    /// The instance id (default: a new `ins_<ULID>`). The same instance re-sends the same request.
    #[arg(long)]
    pub(crate) instance: Option<String>,
    /// A pinned image version (default: the channel's current one).
    #[arg(long)]
    pub(crate) image_version: Option<String>,
    /// The data volume (GB).
    #[arg(long, default_value_t = 80)]
    pub(crate) disk_gb: u32,
    /// A file holding the enrollment token the controller minted.
    #[arg(long, conflicts_with = "mint_token")]
    pub(crate) token_file: Option<PathBuf>,
    /// Mint a token into this new file (it must not exist); only its SHA-256 is printed.
    #[arg(long)]
    pub(crate) mint_token: Option<PathBuf>,
    /// How long to wait for `running` (`90s`, `10m`, `1h`).
    #[arg(long, default_value = "10m", value_parser = parse_wait)]
    pub(crate) wait: Duration,
    /// Ask `GET /v1/capacity` where it would go; create nothing.
    #[arg(long)]
    pub(crate) dry_run: bool,
    /// A CSV ledger to append the machine to (keep it out of git).
    #[arg(long, env = "ONE_PROVISION_LEDGER")]
    pub(crate) ledger: Option<PathBuf>,
}

/// `ever-one provision <action>`.
#[derive(Debug, Clone, clap::Subcommand)]
pub(crate) enum Action {
    /// Create a machine and wait until it runs; prints its `MachineView` JSON.
    Create(Box<Create>),
    /// One machine.
    Status {
        /// The machine.
        machine: String,
    },
    /// The caller's machines.
    List {
        /// Only this tenant's.
        #[arg(long)]
        tenant: Option<String>,
        /// Only this instance's.
        #[arg(long)]
        instance: Option<String>,
        /// Only this group's (team engagement).
        #[arg(long)]
        group: Option<String>,
        /// Only machines in this state.
        #[arg(long)]
        state: Option<String>,
    },
    /// The caller's events after a cursor.
    Events {
        /// The cursor of an earlier page.
        #[arg(long)]
        after: Option<String>,
        /// Long-poll up to this many seconds (≤ 30).
        #[arg(long, default_value_t = 0)]
        wait: u32,
    },
    /// One job.
    Job {
        /// The job (`pjob_…`).
        pjob: String,
    },
    /// Stop a machine (graceful, then force).
    Stop {
        /// The machine.
        machine: String,
        /// Power off at once.
        #[arg(long)]
        force: bool,
        /// Seconds of graceful shutdown.
        #[arg(long, default_value_t = 90)]
        timeout: u32,
    },
    /// Start a stopped machine.
    Start {
        /// The machine.
        machine: String,
    },
    /// Destroy a machine: `archive` passes the export gate (refused while only the default gate is
    /// registered); `destroy-now` only for a machine that never held a workspace.
    Destroy {
        /// The machine.
        machine: String,
        /// `archive` or `destroy-now`.
        #[arg(long, value_parser = ["archive", "destroy-now"])]
        mode: String,
        /// Why (`provision_failed`, `eval_runner`, `offboarding`, …).
        #[arg(long)]
        reason: String,
        /// An approval reference (repeat for two).
        #[arg(long = "approval", required = true)]
        approvals: Vec<String>,
        /// The verified export (`archive`).
        #[arg(long)]
        export: Option<String>,
        /// Do not ask for confirmation.
        #[arg(long)]
        yes: bool,
    },
    /// Staff only, in-process: build one target's backend from this installation's
    /// `ONE_PLUGIN_CONFIG` and the credentials in the environment, and print its `VerifyReport`.
    VerifyTarget {
        /// The target.
        target_id: String,
    },
}

fn parse_wait(text: &str) -> Result<Duration, String> {
    let (number, unit) = text.split_at(
        text.find(|c: char| !c.is_ascii_digit())
            .unwrap_or(text.len()),
    );
    let n: u64 = number
        .parse()
        .map_err(|_| format!("`{text}`: a number and s, m or h"))?;
    let secs = match unit {
        "" | "s" => n,
        "m" => n * 60,
        "h" => n * 3600,
        _ => return Err(format!("`{text}`: a number and s, m or h")),
    };
    Ok(Duration::from_secs(secs))
}

/// What a command printed and its exit code (stdout carries only JSON, so it pipes into `jq`).
#[derive(Debug, Default)]
pub(crate) struct Outcome {
    /// The exit code.
    pub(crate) code: i32,
    /// For stdout.
    pub(crate) stdout: String,
    /// For stderr.
    pub(crate) stderr: String,
}

impl Outcome {
    fn json(value: &impl serde::Serialize) -> Self {
        Self {
            code: 0,
            stdout: serde_json::to_string_pretty(value).unwrap_or_default(),
            stderr: String::new(),
        }
    }

    fn refused(code: i32, message: impl Into<String>) -> Self {
        Self {
            code,
            stdout: String::new(),
            stderr: message.into(),
        }
    }

    fn note(mut self, line: impl AsRef<str>) -> Self {
        self.stderr.push_str(line.as_ref());
        self.stderr.push('\n');
        self
    }
}

/// The exit code of a failed call.
fn code_of(error: &ClientError) -> i32 {
    match error {
        ClientError::Problem(p) if (400..500).contains(&p.status) => EXIT_REFUSED,
        ClientError::Problem(p) if p.code.as_str() == "timeout" => EXIT_TIMEOUT,
        ClientError::Transport(e) if e.is_timeout() => EXIT_TIMEOUT,
        ClientError::Config(_) => EXIT_REFUSED,
        _ => EXIT_BACKEND,
    }
}

fn failed(error: &ClientError) -> Outcome {
    Outcome::refused(code_of(error), error.to_string())
}

fn client(connection: &Connection) -> anyhow::Result<PlatformClient> {
    let need = |v: &Option<PathBuf>, what: &str| {
        v.clone().with_context(|| {
            format!(
                "--{what} (or ONE_PROVISION_{}) is required",
                what.to_ascii_uppercase()
            )
        })
    };
    let url = connection
        .url
        .clone()
        .context("--url (or ONE_PROVISION_URL) is required")?;
    let read = |p: PathBuf| std::fs::read(&p).with_context(|| format!("read {}", p.display()));
    let mut config = ClientConfig::new(url)
        .with_ca(&read(need(&connection.ca, "ca")?)?)
        .with_identity(
            &read(need(&connection.cert, "cert")?)?,
            &read(need(&connection.key, "key")?)?,
        );
    if let Some(subject) = &connection.subject {
        config = config.subject(subject.clone());
    }
    PlatformClient::new(config).map_err(|e| anyhow::anyhow!("{e}"))
}

/// Runs `ever-one provision <action>`.
///
/// # Errors
/// A local problem (a missing certificate, an unreadable token file): exit code 2 in `main`.
pub(crate) async fn run(connection: &Connection, action: Action) -> anyhow::Result<Outcome> {
    if let Action::VerifyTarget { target_id } = &action {
        return verify_target(target_id).await;
    }
    let api = client(connection)?;
    Ok(match action {
        Action::Create(create) => self::create(&api, &create).await?,
        Action::Status { machine } => api
            .machine(&machine)
            .await
            .map_or_else(|e| failed(&e), |v| Outcome::json(&v)),
        Action::List {
            tenant,
            instance,
            group,
            state,
        } => {
            let query = MachineQuery {
                tenant_id: tenant,
                instance_id: instance,
                group_id: group,
                state,
                ..MachineQuery::default()
            };
            api.machines(&query)
                .await
                .map_or_else(|e| failed(&e), |v| Outcome::json(&v))
        }
        Action::Events { after, wait } => api
            .events(after.as_deref(), wait)
            .await
            .map_or_else(|e| failed(&e), |v| Outcome::json(&v)),
        Action::Job { pjob } => api
            .job(&pjob)
            .await
            .map_or_else(|e| failed(&e), |v| Outcome::json(&v)),
        Action::Stop {
            machine,
            force,
            timeout,
        } => {
            let request = StopRequest {
                mode: if force { "force" } else { "graceful" }.to_owned(),
                timeout_s: timeout,
            };
            api.stop_machine(&machine, &request, None)
                .await
                .map_or_else(|e| failed(&e), |v| Outcome::json(&v))
        }
        Action::Start { machine } => api
            .start_machine(&machine, None)
            .await
            .map_or_else(|e| failed(&e), |v| Outcome::json(&v)),
        Action::Destroy {
            machine,
            mode,
            reason,
            approvals,
            export,
            yes,
        } => {
            if !yes && !confirm(&machine)? {
                return Ok(Outcome::refused(
                    EXIT_REFUSED,
                    "not confirmed; nothing was destroyed",
                ));
            }
            let request = DestroyRequest {
                reason,
                approval_refs: approvals,
                export_id: export,
                mode: mode.replace('-', "_"),
            };
            api.destroy_machine(&machine, &request, None)
                .await
                .map_or_else(|e| failed(&e), |v| Outcome::json(&v))
        }
        Action::VerifyTarget { .. } => Outcome::default(),
    })
}

/// Asks on the terminal: the operator types the machine id.
fn confirm(machine: &str) -> anyhow::Result<bool> {
    let mut err = std::io::stderr();
    write!(err, "Destroy {machine}? Type its id to confirm: ")?;
    err.flush()?;
    let mut line = String::new();
    std::io::stdin().read_line(&mut line)?;
    Ok(line.trim() == machine)
}

/// A token: the secret, its SHA-256 (what is printed) and when it expires.
struct Token {
    secret: String,
    digest: String,
    expires_at: time::OffsetDateTime,
}

/// The enrollment token: read from the controller's file, or minted into a new owner-only file.
/// It expires 15 minutes after the file was written (IA §3.1), so re-running the same command
/// with the same file sends the same request.
fn token(create: &Create) -> anyhow::Result<Token> {
    let (secret, path) = match (&create.token_file, &create.mint_token) {
        (Some(path), None) => (
            std::fs::read_to_string(path)
                .with_context(|| format!("read the token file {}", path.display()))?
                .trim()
                .to_owned(),
            path,
        ),
        (None, Some(path)) => {
            let token = format!("etie_{}", ever_one_auth::tokens::generate());
            write_new_secret(path, &token)?;
            (token, path)
        }
        _ => anyhow::bail!(
            "one of --token-file or --mint-token is required (the token is never a flag)"
        ),
    };
    anyhow::ensure!(
        !secret.is_empty() && secret.len() <= 256 && secret.bytes().all(|b| b.is_ascii_graphic()),
        "the enrollment token must be 1–256 printable characters"
    );
    let written = std::fs::metadata(path)
        .and_then(|m| m.modified())
        .map_or_else(
            |_| time::OffsetDateTime::now_utc(),
            time::OffsetDateTime::from,
        );
    Ok(Token {
        digest: ever_one_auth::tokens::hash(&secret),
        secret,
        expires_at: written.replace_nanosecond(0).unwrap_or(written) + time::Duration::minutes(15),
    })
}

fn write_new_secret(path: &Path, contents: &str) -> anyhow::Result<()> {
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        options.mode(0o600);
    }
    let mut file = options
        .open(path)
        .with_context(|| format!("create {} (it must not exist)", path.display()))?;
    file.write_all(contents.as_bytes())
        .with_context(|| format!("write {}", path.display()))
}

fn spec(create: &Create, instance: &str, token: Token) -> anyhow::Result<MachineSpec> {
    let mut labels = std::collections::BTreeMap::new();
    labels.insert("agent".to_owned(), Some(create.agent.clone()));
    labels.insert("tier".to_owned(), Some(create.tier.clone()));
    if let Some(e) = &create.engagement {
        labels.insert("engagement".to_owned(), Some(e.clone()));
    }
    if let Some(t) = &create.team_engagement {
        labels.insert("team_engagement".to_owned(), Some(t.clone()));
    }
    let machine: MachineRequest = serde_json::from_value(serde_json::json!({
        "size_class": create.size, "disk_gb": create.disk_gb, "isolation": "vm"
    }))?;
    Ok(MachineSpec {
        instance_id: instance.to_owned(),
        tenant_id: create.tenant.clone(),
        client_id: create.client.clone(),
        labels,
        managed: !create.automated,
        mode: serde_json::from_value(Value::String(create.mode.clone()))?,
        residency: create.residency.clone(),
        backend: create.backend.clone(),
        target_id: create.target.clone(),
        machine,
        egress_allow: None,
        image: ImageChoice {
            version: create.image_version.clone(),
            ..ImageChoice::default()
        },
        enrollment: EnrollmentToken {
            token: token.secret,
            expires_at: token.expires_at,
        },
    })
}

async fn create(api: &PlatformClient, create: &Create) -> anyhow::Result<Outcome> {
    let instance = create
        .instance
        .clone()
        .unwrap_or_else(|| format!("ins_{}", ulid::Ulid::new()));
    if create.dry_run {
        let query = CapacityQuery {
            tenant_id: create.tenant.clone(),
            client_id: create.client.clone(),
            mode: Some(create.mode.clone()),
            residency: create.residency.clone(),
            size_class: create.size.clone(),
            backend: Some(create.backend.clone()),
            target_id: create.target.clone(),
            isolation: Some("vm".to_owned()),
        };
        return Ok(api
            .capacity(&query)
            .await
            .map_or_else(|e| failed(&e), |v| Outcome::json(&v)));
    }
    let token = token(create)?;
    let digest = token.digest.clone();
    let spec = spec(create, &instance, token)?;
    // The same instance and token re-send the same request (PS §2A.2): a re-run never makes a
    // second machine; a fresh token (the retry after `enrollment_token_lost`) is a new request.
    let key = format!("provision-{instance}-{}", &digest[..16]);
    let accepted = match api.create_machine(&spec, Some(&key)).await {
        Ok(accepted) => accepted,
        Err(e) => return Ok(failed(&e).note(format!("enrollment token sha256: {digest}"))),
    };
    drop(spec);
    let mut out = Outcome::default()
        .note(format!("enrollment token sha256: {digest}"))
        .note(format!(
            "accepted: machine {} (job {}), instance {instance}",
            accepted.machine_id, accepted.pjob_id
        ));
    let deadline = tokio::time::Instant::now() + create.wait;
    loop {
        match api.machine(&accepted.machine_id).await {
            Ok(view) if view.state == MachineState::Running => {
                out.stdout = serde_json::to_string_pretty(&view)?;
                if let Some(ledger) = &create.ledger
                    && let Err(error) = append_ledger(ledger, &view, create)
                {
                    // The machine runs: say so, and say the ledger missed it.
                    out = out.note(format!("warning: the ledger was not written: {error:#}"));
                }
                return Ok(out);
            }
            Ok(view) if view.state == MachineState::Failed => {
                let why = api
                    .job(&accepted.pjob_id)
                    .await
                    .map(|j| serde_json::to_string(&j.steps).unwrap_or_default())
                    .unwrap_or_default();
                out.code = EXIT_BACKEND;
                out.stdout = serde_json::to_string_pretty(&view)?;
                return Ok(out.note(format!("machine.failed: {why}")));
            }
            Err(e) if code_of(&e) == EXIT_REFUSED => return Ok(failed(&e)),
            Ok(_) | Err(_) => {}
        }
        if tokio::time::Instant::now() >= deadline {
            out.code = EXIT_TIMEOUT;
            return Ok(out.note(format!(
                "not running after {:?}; `ever-one provision status {}` keeps following it",
                create.wait, accepted.machine_id
            )));
        }
        tokio::time::sleep(Duration::from_millis(500)).await;
    }
}

fn append_ledger(path: &Path, view: &MachineView, create: &Create) -> anyhow::Result<()> {
    let new = !path.exists();
    let mut file = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)
        .with_context(|| format!("open the ledger {}", path.display()))?;
    if new {
        writeln!(
            file,
            "at,instance_id,machine_id,tenant_id,client_id,agent,tier,target_id,backend,provider_server_id,location,image_version"
        )?;
    }
    let cell = |v: &str| v.replace([',', '\n', '\r'], " ");
    writeln!(
        file,
        "{},{},{},{},{},{},{},{},{},{},{},{}",
        time::OffsetDateTime::now_utc()
            .format(&time::format_description::well_known::Rfc3339)
            .unwrap_or_default(),
        cell(&view.instance_id),
        cell(&view.machine_id),
        cell(&view.tenant_id),
        cell(view.client_id.as_deref().unwrap_or_default()),
        cell(&create.agent),
        cell(&create.tier),
        cell(&view.target_id),
        cell(&view.backend),
        cell(view.provider_server_id.as_deref().unwrap_or_default()),
        cell(view.location.as_deref().unwrap_or_default()),
        cell(view.image_version.as_deref().unwrap_or_default()),
    )?;
    Ok(())
}

/// `provision verify-target`: the target's backend built in this process from `ONE_PLUGIN_CONFIG`.
async fn verify_target(target_id: &str) -> anyhow::Result<Outcome> {
    let config: Value = serde_json::from_str(
        &std::env::var("ONE_PLUGIN_CONFIG").context("ONE_PLUGIN_CONFIG is required")?,
    )
    .context("ONE_PLUGIN_CONFIG is JSON")?;
    let target = config["provisioner"]["platform_targets"]
        .as_array()
        .and_then(|targets| targets.iter().find(|t| t["target_id"] == target_id))
        .with_context(|| {
            format!("no platform target `{target_id}` in ONE_PLUGIN_CONFIG.provisioner")
        })?;
    let backend = target["backend"].as_str().unwrap_or_default();
    let mut target_config = target["config"].as_object().cloned().unwrap_or_default();
    let env = config["provisioner"]["env"].as_str().unwrap_or("dev");
    target_config
        .entry("env")
        .or_insert_with(|| Value::String(env.to_owned()));
    target_config
        .entry("locations")
        .or_insert_with(|| target["locations"].clone());
    target_config
        .entry("cost_model")
        .or_insert_with(|| target["cost_model"].clone());
    let target_config = ever_one_provisioner_api::TargetConfig {
        target_id: target_id.to_owned(),
        config: Value::Object(target_config),
        credentials: None,
    };
    let plugin_config = &config[format!("provisioner-{backend}").as_str()];
    let built = build_backend(backend, plugin_config, &target_config)?;
    match built.verify(&target_config).await {
        Ok(report) => {
            let mut out = Outcome::json(&report);
            if !report.ok {
                out.code = EXIT_REFUSED;
            }
            Ok(out)
        }
        Err(e) => Ok(Outcome::refused(EXIT_BACKEND, e.to_string())),
    }
}

#[allow(unused_variables, reason = "every backend is an optional feature")]
fn build_backend(
    backend: &str,
    plugin_config: &Value,
    target: &ever_one_provisioner_api::TargetConfig,
) -> anyhow::Result<std::sync::Arc<dyn ever_one_provisioner_api::Provisioner>> {
    use ever_one_provisioner_api::BackendFactory as _;
    let parsed = |e: ever_one_plugin_api::PluginError| anyhow::anyhow!("{e}");
    let built = |e: ever_one_provisioner_api::ProvisionError| anyhow::anyhow!("{e}");
    match backend {
        #[cfg(feature = "plugin-provisioner-hetzner")]
        "hetzner" => {
            let settings = ever_one_plugin_provisioner_hetzner::Settings::parse(plugin_config)
                .map_err(parsed)?;
            ever_one_plugin_provisioner_hetzner::Factory::new(settings)
                .for_target(target)
                .map_err(built)
        }
        #[cfg(feature = "plugin-provisioner-proxmox")]
        "proxmox" => {
            let settings = ever_one_plugin_provisioner_proxmox::Settings::parse(plugin_config)
                .map_err(parsed)?;
            ever_one_plugin_provisioner_proxmox::Factory::new(settings)
                .for_target(target)
                .map_err(built)
        }
        other => anyhow::bail!("this build has no `{other}` backend to verify"),
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::parse_wait;

    #[test]
    fn waits_parse() {
        assert_eq!(parse_wait("90s"), Ok(Duration::from_secs(90)));
        assert_eq!(parse_wait("10m"), Ok(Duration::from_secs(600)));
        assert_eq!(parse_wait("1h"), Ok(Duration::from_secs(3600)));
        assert_eq!(parse_wait("45"), Ok(Duration::from_secs(45)));
        assert!(parse_wait("10d").is_err());
        assert!(parse_wait("m").is_err());
    }
}
