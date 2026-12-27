//! Enrollment (IA §3.1–§3.3; spec 016 decisions 4–7): one call that exchanges the one-time token for
//! the instance identity, with the re-enroll hardening of spec 015 §2.10 #12 — the enrollment file
//! is read only from a directory no other user can enter, never while anyone else could write it.

use std::path::{Path, PathBuf};
use std::time::Instant;

use anyhow::Context as _;
use base64::Engine as _;
use ever_one_instance_proto::enroll::{
    EnrollRequest, EnrollResponse, EnrollmentRefused, HostFacts, RefusalReason,
};
use ever_one_instance_proto::{PROTO_VERSION, SIGNATURE_HEADER, canonical_json, paths};

use crate::config::{
    Config, ConfigError, Endpoints, EnrollFile, IdentityConfig, Paths, ReleaseConfig,
};
use crate::identity::{IdentityFiles, key_and_csr, write_private};

/// Where enrollment reads and writes.
#[derive(Debug, Clone)]
pub struct EnrollOptions {
    /// The enrollment file (its directory must be private).
    pub enroll_file: PathBuf,
    /// Where `config.toml` goes.
    pub config_path: PathBuf,
    /// Identity files.
    pub identity_dir: PathBuf,
    /// The controller's Ed25519 enrollment-response key.
    pub enroll_key: PathBuf,
    /// The image version file.
    pub image_version_file: PathBuf,
    /// Extra trust for the controller (tests, self-hosts with a private CA).
    pub server_ca: Option<PathBuf>,
    /// A token from `--token-file` / `--token-stdin` (re-enroll), with the enrollment file absent.
    pub token: Option<String>,
    /// The machine id (`--machine-id`; else the backend's metadata).
    pub machine_id: Option<String>,
    /// The runtime directory (`egress-policy.json`, the Tailscale key file).
    pub run_dir: PathBuf,
    /// The paths the rendered config carries.
    pub paths: Paths,
    /// Skip `tailscale up` (tests).
    pub skip_tailscale: bool,
    /// VM or pod (decision 5).
    pub material: Material,
    /// How long the file must be unchanged before it is read.
    pub settle: std::time::Duration,
    /// How long a parse failure is retried.
    pub parse_retry: std::time::Duration,
}

impl Default for EnrollOptions {
    fn default() -> Self {
        Self {
            enroll_file: PathBuf::from(crate::config::ENROLL_PATH),
            config_path: PathBuf::from(crate::config::CONFIG_PATH),
            identity_dir: IdentityConfig::default().dir,
            enroll_key: PathBuf::from(crate::config::ENROLL_KEY_PATH),
            image_version_file: PathBuf::from(crate::config::IMAGE_VERSION_PATH),
            server_ca: None,
            token: None,
            machine_id: None,
            run_dir: PathBuf::from("/run/ever-instance-agent"),
            paths: Paths::default(),
            skip_tailscale: false,
            material: Material::Vm,
            settle: std::time::Duration::from_secs(2),
            parse_retry: std::time::Duration::from_secs(60),
        }
    }
}

/// Why enrollment did not happen.
#[derive(Debug, thiserror::Error)]
pub enum EnrollError {
    /// A configuration problem: exit 78.
    #[error(transparent)]
    Config(#[from] ConfigError),
    /// The enrollment material could be read or written by someone else (`enroll.material_exposed`).
    #[error("enroll.material_exposed: {0}")]
    Exposed(String),
    /// The controller refused (`401 enrollment_refused`).
    #[error("enrollment_refused: {0:?}")]
    Refused(RefusalReason),
    /// The response's signature did not verify.
    #[error("the enrollment response's signature does not verify")]
    BadSignature,
    /// Transport or controller trouble (retryable with the same token while it lives).
    #[error("{0:#}")]
    Other(#[from] anyhow::Error),
}

impl EnrollError {
    /// The process exit status (`sysexits`).
    #[must_use]
    pub const fn exit_code(&self) -> i32 {
        match self {
            Self::Config(_) | Self::Exposed(_) => crate::config::EX_CONFIG,
            Self::Refused(RefusalReason::TokenInvalid) => 65,
            Self::Refused(RefusalReason::BindingMismatch) => 66,
            Self::Refused(RefusalReason::ImageMismatch) => 67,
            Self::Refused(RefusalReason::InstanceState) => 68,
            Self::Refused(RefusalReason::IdentityUnavailable) => 69,
            Self::BadSignature => 77,
            Self::Other(_) => 75,
        }
    }
}

/// What a successful enrollment produced.
#[derive(Debug, Clone)]
pub struct Enrolled {
    /// The rendered configuration.
    pub config: Config,
    /// The certificate serial.
    pub serial: String,
    /// Milliseconds the exchange took.
    pub enroll_ms: u64,
}

/// Where the enrollment material comes from (spec 016 decision 5).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Material {
    /// A VM: cloud-init or the Proxmox guest agent wrote it into the root-only directory.
    Vm,
    /// A pod: a Kubernetes Secret mounted read-only as the directory; never changed or deleted.
    Pod,
}

#[cfg(unix)]
fn exposed(what: String) -> EnrollError {
    EnrollError::Exposed(what)
}

/// Spec 016 decision 5, VM: the directory is a root-owned (or, in tests, this process's) directory no
/// one else can enter; the file, opened without following links and checked on its descriptor, is a
/// regular file of the same owner that nobody else can write; a file left readable is narrowed to
/// 0600 before it is read. Pod: the file resolves inside the mount, is 0400/0440 and is only read.
///
/// # Errors
/// [`EnrollError::Exposed`] naming what is wrong.
#[cfg(unix)]
pub fn read_material(file: &Path, material: Material) -> Result<String, EnrollError> {
    use std::io::Read as _;
    use std::os::unix::fs::{MetadataExt as _, OpenOptionsExt as _, PermissionsExt as _};
    let me = nix::unistd::geteuid().as_raw();
    let owner_ok = |uid: u32| uid == 0 || uid == me;
    let dir = file
        .parent()
        .ok_or_else(|| exposed(format!("{} has no directory", file.display())))?;
    let dmeta =
        std::fs::symlink_metadata(dir).map_err(|e| exposed(format!("{}: {e}", dir.display())))?;
    match material {
        Material::Vm => {
            if !dmeta.file_type().is_dir() || !owner_ok(dmeta.uid()) || dmeta.mode() & 0o077 != 0 {
                return Err(exposed(format!(
                    "{} must be a 0700 directory of root (it is mode {:o}, uid {})",
                    dir.display(),
                    dmeta.mode() & 0o7777,
                    dmeta.uid()
                )));
            }
        }
        Material::Pod => {
            // A Secret volume's files are links into `..data/`: the target must stay in the mount.
            let mount = std::fs::canonicalize(dir)
                .map_err(|e| exposed(format!("{}: {e}", dir.display())))?;
            let target = std::fs::canonicalize(file)
                .map_err(|e| exposed(format!("{}: {e}", file.display())))?;
            if !target.starts_with(&mount) {
                return Err(exposed(format!(
                    "{} leaves the mounted Secret",
                    file.display()
                )));
            }
        }
    }
    let mut options = std::fs::OpenOptions::new();
    options.read(true);
    if material == Material::Vm {
        options.custom_flags(nix::fcntl::OFlag::O_NOFOLLOW.bits());
    }
    let mut handle = options
        .open(file)
        .map_err(|e| exposed(format!("open {}: {e}", file.display())))?;
    let fmeta = handle
        .metadata()
        .map_err(|e| exposed(format!("{}: {e}", file.display())))?;
    if !fmeta.file_type().is_file() || !owner_ok(fmeta.uid()) {
        return Err(exposed(format!(
            "{} must be a regular file of root (uid {})",
            file.display(),
            fmeta.uid()
        )));
    }
    let mode = fmeta.mode() & 0o7777;
    match material {
        Material::Vm => {
            if mode & 0o022 != 0 {
                return Err(exposed(format!(
                    "{} is writable by others (mode {mode:o})",
                    file.display()
                )));
            }
            if mode & 0o044 != 0 {
                handle
                    .set_permissions(std::fs::Permissions::from_mode(0o600))
                    .map_err(|e| exposed(format!("narrow {}: {e}", file.display())))?;
            }
        }
        Material::Pod => {
            if mode & 0o237 != 0 {
                return Err(exposed(format!(
                    "{} must be 0400 or 0440 (it is {mode:o})",
                    file.display()
                )));
            }
        }
    }
    let mut text = String::new();
    handle
        .read_to_string(&mut text)
        .map_err(|e| exposed(format!("read {}: {e}", file.display())))?;
    Ok(text)
}

/// On platforms without Unix modes the check has nothing to read (development builds only).
///
/// # Errors
/// The file cannot be read.
#[cfg(not(unix))]
pub fn read_material(file: &Path, _material: Material) -> Result<String, EnrollError> {
    std::fs::read_to_string(file)
        .map_err(|e| EnrollError::Exposed(format!("{}: {e}", file.display())))
}

/// Waits until the file's size and mtime have not changed for `settle` (a guest-agent delivery is
/// several writes), at most `limit`.
pub async fn wait_stable(file: &Path, settle: std::time::Duration, limit: std::time::Duration) {
    let deadline = tokio::time::Instant::now() + limit;
    let stamp = |p: &Path| {
        std::fs::metadata(p)
            .ok()
            .map(|m| (m.len(), m.modified().ok()))
    };
    let mut last = stamp(file);
    let mut since = tokio::time::Instant::now();
    while tokio::time::Instant::now() < deadline {
        tokio::time::sleep(std::time::Duration::from_millis(200)).await;
        let now = stamp(file);
        if now != last {
            last = now;
            since = tokio::time::Instant::now();
        } else if since.elapsed() >= settle {
            return;
        }
    }
}

/// The controller's Ed25519 key: a `PUBLIC KEY` PEM (SPKI) or 32 raw bytes in base64.
///
/// # Errors
/// An unreadable or malformed key.
pub fn load_ed25519_public(path: &Path) -> anyhow::Result<Vec<u8>> {
    let text = std::fs::read_to_string(path).with_context(|| format!("read {}", path.display()))?;
    let body: String = text
        .lines()
        .filter(|l| !l.starts_with("-----"))
        .collect::<Vec<_>>()
        .join("");
    let bytes = base64::engine::general_purpose::STANDARD
        .decode(body.trim())
        .context("the key is not base64")?;
    match bytes.len() {
        32 => Ok(bytes),
        // SPKI for Ed25519: a 12-byte prefix, then the key.
        44 => Ok(bytes[12..].to_vec()),
        n => anyhow::bail!("an Ed25519 public key is 32 bytes (or a 44-byte SPKI), got {n}"),
    }
}

/// Verifies `Ever-Signature` (base64 Ed25519 over [`canonical_json`] of the body).
#[must_use]
pub fn verify_signature(public: &[u8], body: &serde_json::Value, signature_b64: &str) -> bool {
    let Ok(signature) = base64::engine::general_purpose::STANDARD.decode(signature_b64.trim())
    else {
        return false;
    };
    ring::signature::UnparsedPublicKey::new(&ring::signature::ED25519, public)
        .verify(canonical_json(body).as_bytes(), &signature)
        .is_ok()
}

fn read_trimmed(path: &str) -> Option<String> {
    std::fs::read_to_string(path)
        .ok()
        .map(|s| s.trim().to_owned())
        .filter(|s| !s.is_empty())
}

/// What the machine says about itself (IA §3.3 `host_facts`).
#[must_use]
pub fn host_facts(machine_id: &str) -> HostFacts {
    let backend = if std::env::var_os("KUBERNETES_SERVICE_HOST").is_some() {
        "k8s"
    } else if read_trimmed("/sys/class/dmi/id/sys_vendor")
        .is_some_and(|v| v.to_ascii_lowercase().contains("hetzner"))
    {
        "hetzner"
    } else if read_trimmed("/sys/class/dmi/id/product_name")
        .is_some_and(|v| v.contains("QEMU") || v.contains("Standard PC"))
    {
        "proxmox"
    } else {
        "unknown"
    };
    let mem_mb = std::fs::read_to_string("/proc/meminfo")
        .ok()
        .and_then(|m| {
            m.lines()
                .find(|l| l.starts_with("MemTotal:"))
                .and_then(|l| l.split_whitespace().nth(1))
                .and_then(|kb| kb.parse::<u64>().ok())
        })
        .map_or(0, |kb| kb / 1024);
    HostFacts {
        provider_server_id: machine_id.to_owned(),
        boot_id: read_trimmed("/proc/sys/kernel/random/boot_id").unwrap_or_default(),
        backend: backend.to_owned(),
        isolation: if backend == "k8s" { "sandbox" } else { "vm" }.to_owned(),
        arch: std::env::consts::ARCH.to_owned(),
        vcpu: std::thread::available_parallelism()
            .map_or(1, |n| u32::try_from(n.get()).unwrap_or(1)),
        mem_mb,
        disk_gb: 0,
        ts_hostname: read_trimmed("/etc/hostname").unwrap_or_default(),
        agent_version: crate::VERSION.to_owned(),
        instance_proto_version: PROTO_VERSION.to_owned(),
    }
}

/// The machine id: `--machine-id`, else the SMBIOS serial / product UUID the backend set.
fn machine_id(opts: &EnrollOptions) -> String {
    opts.machine_id
        .clone()
        .or_else(|| read_trimmed("/sys/class/dmi/id/product_serial"))
        .or_else(|| read_trimmed("/sys/class/dmi/id/product_uuid"))
        .unwrap_or_else(|| "unknown".to_owned())
}

/// Enrolls (IA §3.2).
///
/// # Errors
/// [`EnrollError`]; the caller exits with [`EnrollError::exit_code`].
pub async fn enroll(opts: &EnrollOptions) -> Result<Enrolled, EnrollError> {
    let result = enroll_once(opts).await;
    if let Err(error) = &result
        && opts.material == Material::Vm
        && opts.token.is_none()
        && matches!(
            error,
            EnrollError::Exposed(_)
                | EnrollError::Refused(
                    RefusalReason::BindingMismatch
                        | RefusalReason::ImageMismatch
                        | RefusalReason::InstanceState
                )
        )
        && std::fs::symlink_metadata(&opts.enroll_file).is_ok()
    {
        // Kept for the investigation, out of the path unit's way.
        let aside = opts.enroll_file.with_extension("toml.rejected");
        let _ = std::fs::rename(&opts.enroll_file, &aside);
        tracing::error!(file = %aside.display(), %error, "enroll: the enrollment file was set aside");
    }
    result
}

#[allow(clippy::too_many_lines, reason = "IA §3.2, one step after another")]
async fn enroll_once(opts: &EnrollOptions) -> Result<Enrolled, EnrollError> {
    let started = Instant::now();
    let (file, from_file) = if let Some(token) = &opts.token {
        // A re-enrollment with a token handed over on a descriptor: the rest comes from the config.
        let config = Config::load(&opts.config_path)?;
        (
            EnrollFile {
                platform_url: config.platform_url.clone(),
                instance_id: config.instance_id.clone(),
                token: token.trim().to_owned(),
                mode: Some(config.mode.clone()),
            },
            false,
        )
    } else {
        (read_enroll_file(opts).await?, opts.material == Material::Vm)
    };
    if !ever_one_instance_proto::enroll::plausible_token(&file.token) {
        return Err(ConfigError("the token is not an etie_ token".into()).into());
    }
    let image_version = std::fs::read_to_string(&opts.image_version_file)
        .map(|s| s.trim().to_owned())
        .unwrap_or_default();
    let machine = machine_id(opts);
    let (key, csr) = key_and_csr(&file.instance_id)?;
    let request = EnrollRequest {
        instance_id: file.instance_id.clone(),
        machine_id: machine.clone(),
        token: file.token.clone(),
        csr,
        image_version: image_version.clone(),
        selftest: serde_json::json!({ "doctor": "skipped" }),
        host_facts: host_facts(&machine),
    };
    let public = load_ed25519_public(&opts.enroll_key)?;
    let tls = crate::identity::anonymous_tls(opts.server_ca.as_deref())?;
    let client = reqwest::Client::builder()
        .use_preconfigured_tls(tls)
        .timeout(std::time::Duration::from_secs(60))
        .build()
        .context("the HTTP client")?;
    let url = format!(
        "{}{}",
        file.platform_url.trim_end_matches('/'),
        paths::ENROLL
    );
    let response = client
        .post(&url)
        .json(&request)
        .send()
        .await
        .map_err(|e| anyhow::anyhow!("POST {}: {}", paths::ENROLL, e.without_url()))?;
    drop(request);
    let status = response.status();
    let signature = response
        .headers()
        .get(SIGNATURE_HEADER)
        .and_then(|v| v.to_str().ok())
        .map(str::to_owned);
    let body: serde_json::Value = response.json().await.context("the enrollment response")?;
    if status == reqwest::StatusCode::UNAUTHORIZED {
        let refused: EnrollmentRefused =
            serde_json::from_value(body).context("the refusal body")?;
        if refused.reason == RefusalReason::TokenInvalid && from_file {
            // The token is dead: the file must not linger.
            let _ = std::fs::remove_file(&opts.enroll_file);
        }
        return Err(EnrollError::Refused(refused.reason));
    }
    if !status.is_success() {
        return Err(anyhow::anyhow!("the controller answered {status}").into());
    }
    let Some(signature) = signature else {
        return Err(EnrollError::BadSignature);
    };
    if !verify_signature(&public, &body, &signature) {
        return Err(EnrollError::BadSignature);
    }
    let response: EnrollResponse =
        serde_json::from_value(body).context("the enrollment response")?;
    let info = crate::identity::cert_info(&response.client_cert)?;
    if info.instance_id.as_deref() != Some(file.instance_id.as_str()) {
        return Err(anyhow::anyhow!("the certificate does not name this instance").into());
    }
    let files = IdentityFiles::in_dir(&opts.identity_dir);
    write_private(&files.key, key.serialize_pem().as_bytes()).context("key.pem")?;
    write_private(&files.cert, response.client_cert.as_bytes()).context("cert.pem")?;
    write_private(&files.ca, response.ca_chain.as_bytes()).context("ca.pem")?;
    let registry_key = response
        .telemetry
        .get("registry_key")
        .and_then(serde_json::Value::as_str)
        .unwrap_or_default()
        .to_owned();
    let mut config = Config::parse(&format!(
        "instance_id = {}\n",
        toml_string(&file.instance_id)
    ))?;
    config.machine_id = machine;
    config.mode.clone_from(&response.mode);
    config.managed = response.managed;
    config.gate_mode.clone_from(&response.gate_mode);
    config.gate = response.gate.clone();
    config.retention_days = response.retention_days;
    config.platform_url.clone_from(&file.platform_url);
    config.image = image_version;
    config.runtime_flags = response.runtime_flags;
    config.endpoints = Endpoints {
        link_url: response.tailnet_endpoints.link_url.clone(),
        api_url: response.tailnet_endpoints.api_url.clone(),
        llm_url: response.tailnet_endpoints.llm_url.clone(),
        bao_url: response.tailnet_endpoints.bao_url.clone(),
    };
    config.identity = IdentityConfig {
        dir: opts.identity_dir.clone(),
        server_ca: opts.server_ca.clone(),
        ..IdentityConfig::default()
    };
    config.paths = opts.paths.clone();
    config.release = ReleaseConfig {
        agent_slug: response.release.agent_slug.clone(),
        version: response.release.version.clone(),
        runtime: String::new(),
        bundle_url: response.release.bundle_url.clone(),
        sha256: response.release.sha256.clone(),
        signature: response.release.signature.clone(),
        registry_key,
    };
    config.validate()?;
    write_config(&opts.config_path, &config.render()?)?;
    let _ = std::fs::create_dir_all(&opts.run_dir);
    std::fs::write(
        opts.run_dir.join("egress-policy.json"),
        serde_json::to_vec_pretty(&response.egress_policy).unwrap_or_default(),
    )
    .context("egress-policy.json")?;
    if !opts.skip_tailscale && !response.tailscale_auth_key.is_empty() {
        tailscale_up(
            &opts.run_dir,
            &response.tailscale_auth_key,
            &file.instance_id,
        )?;
    }
    if from_file {
        std::fs::remove_file(&opts.enroll_file).context("delete enroll.toml")?;
    }
    hand_over(&files, &opts.config_path);
    let enroll_ms = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);
    tracing::info!(
        instance = %file.instance_id,
        serial = %info.serial,
        not_after = %info.not_after,
        release = %config.release.label(),
        "ever-instance-agent: enrolled"
    );
    Ok(Enrolled {
        config,
        serial: info.serial,
        enroll_ms,
    })
}

/// The enrollment file, once stable; a parse failure is retried for up to a minute (a delivery may
/// still be in flight), then it is a configuration error.
async fn read_enroll_file(opts: &EnrollOptions) -> Result<EnrollFile, EnrollError> {
    let deadline = tokio::time::Instant::now() + opts.parse_retry;
    loop {
        wait_stable(&opts.enroll_file, opts.settle, opts.parse_retry).await;
        let text = read_material(&opts.enroll_file, opts.material)?;
        match EnrollFile::parse(&text) {
            Ok(file) => return Ok(file),
            Err(e) if tokio::time::Instant::now() >= deadline => return Err(e.into()),
            Err(_) => tokio::time::sleep(std::time::Duration::from_millis(500)).await,
        }
    }
}

fn toml_string(s: &str) -> String {
    serde_json::Value::String(s.to_owned()).to_string()
}

fn write_config(path: &Path, text: &str) -> anyhow::Result<()> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let tmp = path.with_extension("tmp");
    std::fs::write(&tmp, text).with_context(|| format!("write {}", tmp.display()))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        std::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(0o640))?;
    }
    std::fs::rename(&tmp, path).with_context(|| format!("write {}", path.display()))
}

/// `tailscale up` with the single-use key from a 0600 file (never on the command line).
fn tailscale_up(run_dir: &Path, auth_key: &str, instance_id: &str) -> anyhow::Result<()> {
    let Some(tailscale) = which("tailscale") else {
        tracing::warn!("tailscale is not installed: the tailnet join is skipped");
        return Ok(());
    };
    let key_file = run_dir.join("ts-authkey");
    write_private(&key_file, auth_key.as_bytes())?;
    let short: String = instance_id
        .chars()
        .filter(char::is_ascii_alphanumeric)
        .rev()
        .take(10)
        .collect::<Vec<_>>()
        .into_iter()
        .rev()
        .collect::<String>()
        .to_ascii_lowercase();
    let status = std::process::Command::new(tailscale)
        .arg("up")
        .arg(format!("--auth-key=file:{}", key_file.display()))
        .arg(format!("--hostname=ag-{short}"))
        .arg("--ssh")
        .arg("--accept-dns=true")
        .status();
    let _ = std::fs::remove_file(&key_file);
    match status {
        Ok(s) if s.success() => Ok(()),
        Ok(s) => anyhow::bail!("tailscale up exited {s}"),
        Err(e) => anyhow::bail!("tailscale up: {e}"),
    }
}

fn which(name: &str) -> Option<PathBuf> {
    std::env::var_os("PATH").and_then(|paths| {
        std::env::split_paths(&paths)
            .map(|p| p.join(name))
            .find(|p| p.is_file())
    })
}

/// Root enrolls; the supervisor (`ever-agent`) owns the identity and the config afterwards.
#[cfg(unix)]
fn hand_over(files: &IdentityFiles, config: &Path) {
    if !nix::unistd::geteuid().is_root() {
        return;
    }
    let Ok(Some(user)) = nix::unistd::User::from_name("ever-agent") else {
        return;
    };
    for path in [&files.key, &files.cert, &files.ca, &config.to_path_buf()] {
        if let Err(error) = nix::unistd::chown(path.as_path(), Some(user.uid), Some(user.gid)) {
            tracing::warn!(%error, path = %path.display(), "hand the identity to ever-agent");
        }
    }
    if let Some(dir) = files.key.parent() {
        let _ = nix::unistd::chown(dir, Some(user.uid), Some(user.gid));
    }
}

#[cfg(not(unix))]
fn hand_over(_files: &IdentityFiles, _config: &Path) {}

#[cfg(test)]
mod tests {
    use base64::Engine as _;

    use super::{load_ed25519_public, verify_signature};

    #[test]
    fn signatures_cover_the_canonical_body() {
        use ring::signature::KeyPair as _;
        let rng = ring::rand::SystemRandom::new();
        let pkcs8 = ring::signature::Ed25519KeyPair::generate_pkcs8(&rng).unwrap();
        let pair = ring::signature::Ed25519KeyPair::from_pkcs8(pkcs8.as_ref()).unwrap();
        let body = serde_json::json!({"b": 1, "a": "x"});
        let sig = base64::engine::general_purpose::STANDARD.encode(
            pair.sign(ever_one_instance_proto::canonical_json(&body).as_bytes())
                .as_ref(),
        );
        let public = pair.public_key().as_ref().to_vec();
        assert!(verify_signature(&public, &body, &sig));
        assert!(!verify_signature(
            &public,
            &serde_json::json!({"b": 2, "a": "x"}),
            &sig
        ));
        let dir = std::env::temp_dir().join(format!("ia-key-{}", ulid::Ulid::new()));
        std::fs::create_dir_all(&dir).unwrap();
        let raw = dir.join("raw.pub");
        std::fs::write(
            &raw,
            base64::engine::general_purpose::STANDARD.encode(&public),
        )
        .unwrap();
        assert_eq!(load_ed25519_public(&raw).unwrap(), public);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[cfg(unix)]
    #[test]
    fn exposed_material_is_refused_and_readable_files_are_narrowed() {
        use super::{Material, read_material};
        use std::os::unix::fs::PermissionsExt as _;
        let dir = std::env::temp_dir().join(format!("ia-enroll-{}", ulid::Ulid::new()));
        let enroll = dir.join("enroll");
        std::fs::create_dir_all(&enroll).unwrap();
        let file = enroll.join("enroll.toml");
        std::fs::write(&file, "x = 1").unwrap();
        std::fs::set_permissions(&enroll, std::fs::Permissions::from_mode(0o755)).unwrap();
        assert!(
            read_material(&file, Material::Vm).is_err(),
            "an open directory"
        );
        std::fs::set_permissions(&enroll, std::fs::Permissions::from_mode(0o700)).unwrap();
        std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o666)).unwrap();
        assert!(
            read_material(&file, Material::Vm).is_err(),
            "a world-writable file"
        );
        std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o644)).unwrap();
        assert_eq!(read_material(&file, Material::Vm).unwrap(), "x = 1");
        let mode = std::fs::metadata(&file).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600, "a readable file is narrowed before it is read");
        // A link is never followed on a VM.
        let elsewhere = dir.join("elsewhere.toml");
        std::fs::write(&elsewhere, "y = 2").unwrap();
        let link = enroll.join("link.toml");
        std::os::unix::fs::symlink(&elsewhere, &link).unwrap();
        assert!(read_material(&link, Material::Vm).is_err(), "a symlink");
        // A pod's Secret: 0440 accepted, nothing changed; a link leaving the mount refused.
        std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o440)).unwrap();
        assert_eq!(read_material(&file, Material::Pod).unwrap(), "x = 1");
        assert_eq!(
            std::fs::metadata(&file).unwrap().permissions().mode() & 0o777,
            0o440
        );
        assert!(
            read_material(&link, Material::Pod).is_err(),
            "out of the mount"
        );
        let _ = std::fs::remove_dir_all(dir);
    }
}
