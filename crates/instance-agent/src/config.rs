//! `config.toml` (IA §2.3) and the enrollment file (PS §5.1; spec 016 decision 5).
//!
//! A malformed value fails the boot with exit code 78 (`EX_CONFIG`), which systemd does not restart
//! (IA §2.4).

use std::path::{Path, PathBuf};

use ever_one_instance_proto::enroll::GateSettings;
use ever_one_instance_proto::link::RuntimeFlags;
use serde::{Deserialize, Serialize};

/// `EX_CONFIG`.
pub const EX_CONFIG: i32 = 78;

/// The default config path.
pub const CONFIG_PATH: &str = "/etc/ever-instance-agent/config.toml";

/// The enrollment file (spec 016 decision 5).
pub const ENROLL_PATH: &str = "/etc/ever-instance-agent/enroll/enroll.toml";

/// The image version file.
pub const IMAGE_VERSION_PATH: &str = "/etc/ever-instance-agent/image-version";

/// The controller's enrollment-response key, baked into the image (PS §4.3).
pub const ENROLL_KEY_PATH: &str = "/etc/ever-instance-agent/trust/enrollment-response.pub";

/// The registry's release-signing key, baked into the image.
pub const RELEASE_KEY_PATH: &str = "/etc/ever-instance-agent/trust/release-signing.pub";

/// A configuration problem: exit 78.
#[derive(Debug, thiserror::Error)]
#[error("{0}")]
pub struct ConfigError(pub String);

/// `enroll.toml` (PS §5.1).
#[derive(Clone, Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct EnrollFile {
    /// The controller's public enrollment base.
    pub platform_url: String,
    /// The instance (a bare `UUIDv7` or the caller's id).
    pub instance_id: String,
    /// The one-time token.
    pub token: String,
    /// A hint; the response is authoritative.
    #[serde(default)]
    pub mode: Option<String>,
}

impl std::fmt::Debug for EnrollFile {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("EnrollFile")
            .field("platform_url", &self.platform_url)
            .field("instance_id", &self.instance_id)
            .field("token", &"<redacted>")
            .field("mode", &self.mode)
            .finish()
    }
}

/// Endpoints from the enrollment response (`tailnet_endpoints`).
#[derive(Debug, Clone, Default, Deserialize, Serialize, PartialEq, Eq)]
pub struct Endpoints {
    /// `wss://…/v1/instance/link` (controller).
    pub link_url: String,
    /// `https://…` (controller).
    pub api_url: String,
    /// `https://…` (Ever One inference gateway).
    pub llm_url: String,
    /// `https://…` (Ever One secrets edge).
    pub bao_url: String,
}

/// `[identity]`.
#[derive(Debug, Clone, Deserialize, Serialize, PartialEq)]
#[serde(default)]
pub struct IdentityConfig {
    /// `key.pem`, `cert.pem`, `ca.pem`.
    pub dir: PathBuf,
    /// Renew at this fraction of the lifetime (⅔).
    pub renew_at_fraction: f64,
    /// Extra trust anchors (PEM) for the controller's and Ever One's endpoints, besides the public
    /// roots (the image's `trust/` directory; tests point it at their fake CA).
    pub server_ca: Option<PathBuf>,
}

impl Default for IdentityConfig {
    fn default() -> Self {
        Self {
            dir: PathBuf::from("/run/ever-instance-agent/tls"),
            renew_at_fraction: 0.667,
            server_ca: None,
        }
    }
}

/// `[paths]` (PS §8.1 is the authority).
#[derive(Debug, Clone, Deserialize, Serialize, PartialEq, Eq)]
#[serde(default)]
pub struct Paths {
    /// SQLite state.
    pub state_db: PathBuf,
    /// Unpacked releases.
    pub releases: PathBuf,
    /// Rendered per-runtime configs.
    pub rendered: PathBuf,
    /// Client repo mirrors.
    pub workspace: PathBuf,
    /// Per-task worktrees.
    pub tasks: PathBuf,
    /// The client memory checkout (read-only to `agent`).
    pub memory: PathBuf,
    /// `$HOME` of `agent`.
    pub home: PathBuf,
    /// Sockets, run files.
    pub run_dir: PathBuf,
    /// Transcripts.
    pub transcripts: PathBuf,
    /// Session recordings.
    pub recordings: PathBuf,
}

impl Default for Paths {
    fn default() -> Self {
        Self {
            state_db: PathBuf::from("/srv/state/ia/state.sqlite"),
            releases: PathBuf::from("/srv/agent/releases"),
            rendered: PathBuf::from("/srv/agent/runtime"),
            workspace: PathBuf::from("/srv/workspace"),
            tasks: PathBuf::from("/srv/work"),
            memory: PathBuf::from("/srv/memory"),
            home: PathBuf::from("/home/agent"),
            run_dir: PathBuf::from("/run/ever-instance-agent"),
            transcripts: PathBuf::from("/var/lib/ever-instance-agent/transcripts"),
            recordings: PathBuf::from("/var/lib/ever-instance-agent/recordings"),
        }
    }
}

/// `[link]`.
#[derive(Debug, Clone, Copy, Deserialize, Serialize, PartialEq, Eq)]
#[serde(default)]
pub struct LinkConfig {
    /// Health frame period.
    pub health_interval_secs: u64,
    /// Reconnect backoff ceiling.
    pub reconnect_backoff_max_secs: u64,
    /// Running tasks go `waiting_operator` (`link_lost`) after this long offline.
    pub offline_pause_after_minutes: u64,
}

impl Default for LinkConfig {
    fn default() -> Self {
        Self {
            health_interval_secs: 30,
            reconnect_backoff_max_secs: 60,
            offline_pause_after_minutes: 30,
        }
    }
}

/// `[meter]`.
#[derive(Debug, Clone, Copy, Deserialize, Serialize, PartialEq, Eq)]
#[serde(default)]
pub struct MeterConfig {
    /// Heartbeat period while `working`.
    pub heartbeat_secs: u64,
    /// Spool capacity.
    pub outbox_max_events: u64,
    /// Spool age limit.
    pub outbox_max_age_days: u64,
}

impl Default for MeterConfig {
    fn default() -> Self {
        Self {
            heartbeat_secs: 60,
            outbox_max_events: 100_000,
            outbox_max_age_days: 7,
        }
    }
}

/// `[relay]`.
#[derive(Debug, Clone, Deserialize, Serialize, PartialEq, Eq)]
#[serde(default)]
pub struct RelayConfig {
    /// Loopback listen addresses.
    pub listen: Vec<String>,
}

impl Default for RelayConfig {
    fn default() -> Self {
        Self {
            listen: vec!["127.0.0.1:8787".to_owned()],
        }
    }
}

/// `[metrics]`.
#[derive(Debug, Clone, Deserialize, Serialize, PartialEq, Eq)]
#[serde(default)]
pub struct MetricsConfig {
    /// Listen addresses (loopback; the tailnet address once the device exists).
    pub listen: Vec<String>,
}

impl Default for MetricsConfig {
    fn default() -> Self {
        Self {
            listen: vec!["127.0.0.1:9469".to_owned()],
        }
    }
}

/// `[adapters]`.
#[derive(Debug, Clone, Deserialize, Serialize, PartialEq, Eq)]
#[serde(default)]
pub struct AdaptersConfig {
    /// Enabled runtimes (all four; `ever-zero` reserved).
    pub enabled: Vec<String>,
    /// `systemd` (VM guests) or `direct` (pods, containers, tests).
    pub launcher: String,
    /// `cli` (default) or `sdk` (Q-NEW-I3).
    pub claude_code_driver: String,
    /// Override binaries (tests and the container e2e): runtime → path.
    pub binaries: std::collections::BTreeMap<String, PathBuf>,
    /// The `OpenHands` agent-server (decision 24).
    pub openhands: OpenHandsConfig,
    /// The `OpenClaw` Gateway's loopback port (IA §6.7).
    pub openclaw_port: u16,
}

/// `[adapters.openhands]`.
#[derive(Debug, Clone, Deserialize, Serialize, PartialEq, Eq)]
#[serde(default)]
pub struct OpenHandsConfig {
    /// Where the agent-server listens (loopback).
    pub url: String,
    /// The pinned image (`versions.lock.toml`); empty: the server is managed elsewhere.
    pub image: String,
    /// The relay as the container reaches it.
    pub relay_from_container: String,
}

impl Default for OpenHandsConfig {
    fn default() -> Self {
        Self {
            url: "http://127.0.0.1:3000".to_owned(),
            image: "ghcr.io/openhands/agent-server@sha256:109c8de51219d6fa7cc46bc945e20536b1fee276652091c89531480437b6f293".to_owned(),
            relay_from_container: "10.0.2.2:8787".to_owned(),
        }
    }
}

impl Default for AdaptersConfig {
    fn default() -> Self {
        Self {
            enabled: vec![
                "claude-code".to_owned(),
                "codex".to_owned(),
                "openclaw".to_owned(),
                "openhands".to_owned(),
            ],
            launcher: "systemd".to_owned(),
            claude_code_driver: "cli".to_owned(),
            binaries: std::collections::BTreeMap::new(),
            openhands: OpenHandsConfig::default(),
            openclaw_port: 18789,
        }
    }
}

/// `[sessions]`.
#[derive(Debug, Clone, Deserialize, Serialize, PartialEq, Eq)]
#[serde(default)]
pub struct SessionsConfig {
    /// The `agent` tmux server's socket.
    pub tmux_socket: PathBuf,
    /// Record attaches.
    pub record: bool,
}

impl Default for SessionsConfig {
    fn default() -> Self {
        Self {
            tmux_socket: PathBuf::from("/run/ever-instance-agent/tmux/agent.sock"),
            record: true,
        }
    }
}

/// The task-loop policy (the release's `[policy]` with IA §7.3's defaults).
#[derive(Debug, Clone, Deserialize, Serialize, PartialEq)]
#[serde(default)]
pub struct LoopPolicy {
    /// Slots (Q-NEW-I8: 1 for coding tiers).
    pub max_parallel_tasks: u32,
    /// Retries with resume.
    pub max_retries: u32,
    /// Idle while `working` → stall.
    pub idle_timeout_minutes: u64,
    /// No progress → `task.stuck`.
    pub stuck_after_minutes: u64,
    /// Accumulated working time cap.
    pub max_task_minutes: u64,
    /// `pause_task` or `downgrade_class`.
    pub on_exhausted: String,
    /// The hourly model budget, USD micros (0 = no local counter).
    pub hour_budget_usd_micros: u64,
    /// `budget.80` threshold.
    pub warn_ratio: f64,
    /// The run stop grace.
    pub stop_grace_secs: u64,
}

impl Default for LoopPolicy {
    fn default() -> Self {
        Self {
            max_parallel_tasks: 1,
            max_retries: 3,
            idle_timeout_minutes: 5,
            stuck_after_minutes: 30,
            max_task_minutes: 240,
            on_exhausted: "pause_task".to_owned(),
            hour_budget_usd_micros: 0,
            warn_ratio: 0.8,
            stop_grace_secs: 120,
        }
    }
}

/// The installed release (`slug@version`), set by enrollment and upgrades.
#[derive(Debug, Clone, Default, Deserialize, Serialize, PartialEq, Eq)]
#[serde(default)]
pub struct ReleaseConfig {
    /// `juno-caldris`.
    pub agent_slug: String,
    /// `1.4.0`.
    pub version: String,
    /// The release's runtime (`claude-code`, `codex`, …), from its `agent.lock.json`.
    pub runtime: String,
    /// Where the signed bundle is.
    pub bundle_url: String,
    /// Its sha256.
    pub sha256: String,
    /// The registry's Ed25519 signature (base64) over the sha256.
    pub signature: String,
    /// The registry's key (base64), when the controller sends it (else the image's).
    pub registry_key: String,
}

impl ReleaseConfig {
    /// `slug@version`, or `none`.
    #[must_use]
    pub fn label(&self) -> String {
        if self.agent_slug.is_empty() {
            "none".to_owned()
        } else {
            format!("{}@{}", self.agent_slug, self.version)
        }
    }
}

/// `config.toml` (IA §2.3).
#[derive(Debug, Clone, Deserialize, Serialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct Config {
    /// 1.
    #[serde(default = "one")]
    pub schema_version: u32,
    /// The instance.
    pub instance_id: String,
    /// Ever One's machine id.
    #[serde(default)]
    pub machine_id: String,
    /// `production`, `trial` or `eval`.
    #[serde(default = "production")]
    pub mode: String,
    /// Operated (`true`) or automated (`false`) (IA §7.4).
    #[serde(default = "yes")]
    pub managed: bool,
    /// The gate mode: `buyer_approves`, `provider_decides` or `no_gate` (IA §7.4).
    #[serde(default = "buyer_approves")]
    pub gate_mode: String,
    /// The engagement's export retention in days (7–180); informational here.
    #[serde(default = "thirty")]
    pub retention_days: u16,
    /// The controller's public base.
    #[serde(default)]
    pub platform_url: String,
    /// The image (`ever-agent-base-2026.10`).
    #[serde(default)]
    pub image: String,
    /// `[gate]`.
    #[serde(default)]
    pub gate: GateSettings,
    /// Runtime allowances (1.1.0).
    #[serde(default)]
    pub runtime_flags: RuntimeFlags,
    /// `[endpoints]`.
    #[serde(default)]
    pub endpoints: Endpoints,
    /// `[identity]`.
    #[serde(default)]
    pub identity: IdentityConfig,
    /// `[paths]`.
    #[serde(default)]
    pub paths: Paths,
    /// `[link]`.
    #[serde(default)]
    pub link: LinkConfig,
    /// `[meter]`.
    #[serde(default)]
    pub meter: MeterConfig,
    /// `[relay]`.
    #[serde(default)]
    pub relay: RelayConfig,
    /// `[metrics]`.
    #[serde(default)]
    pub metrics: MetricsConfig,
    /// `[adapters]`.
    #[serde(default)]
    pub adapters: AdaptersConfig,
    /// `[sessions]`.
    #[serde(default)]
    pub sessions: SessionsConfig,
    /// `[policy]`.
    #[serde(default)]
    pub policy: LoopPolicy,
    /// `[release]`.
    #[serde(default)]
    pub release: ReleaseConfig,
    /// `[log]` level.
    #[serde(default = "info")]
    pub log_level: String,
}

const fn one() -> u32 {
    1
}
const fn yes() -> bool {
    true
}
const fn thirty() -> u16 {
    30
}
fn production() -> String {
    "production".to_owned()
}
fn buyer_approves() -> String {
    "buyer_approves".to_owned()
}
fn info() -> String {
    "info".to_owned()
}

impl Config {
    /// Parses and checks `config.toml`.
    ///
    /// # Errors
    /// What is wrong (exit 78).
    pub fn parse(text: &str) -> Result<Self, ConfigError> {
        let config: Self =
            toml::from_str(text).map_err(|e| ConfigError(format!("config.toml: {e}")))?;
        config.validate()?;
        Ok(config)
    }

    /// Reads and checks a config file.
    ///
    /// # Errors
    /// The file cannot be read, or [`Self::parse`] fails.
    pub fn load(path: &Path) -> Result<Self, ConfigError> {
        let text = std::fs::read_to_string(path)
            .map_err(|e| ConfigError(format!("{}: {e}", path.display())))?;
        Self::parse(&text)
    }

    /// The checks a value cannot express by type.
    ///
    /// # Errors
    /// The first broken rule.
    pub fn validate(&self) -> Result<(), ConfigError> {
        let bad = |m: &str| Err(ConfigError(m.to_owned()));
        if self.schema_version != 1 {
            return bad("schema_version must be 1");
        }
        if self.instance_id.is_empty() || self.instance_id.len() > 64 {
            return bad("instance_id is required (≤ 64 characters)");
        }
        if !matches!(self.mode.as_str(), "production" | "trial" | "eval") {
            return bad("mode is production, trial or eval");
        }
        if !matches!(
            self.gate_mode.as_str(),
            "buyer_approves" | "provider_decides" | "no_gate"
        ) {
            return bad("gate_mode is buyer_approves, provider_decides or no_gate");
        }
        if !(0.1..=0.95).contains(&self.identity.renew_at_fraction) {
            return bad("identity.renew_at_fraction is 0.1–0.95");
        }
        if !matches!(self.adapters.launcher.as_str(), "systemd" | "direct") {
            return bad("adapters.launcher is systemd or direct");
        }
        if !matches!(self.adapters.claude_code_driver.as_str(), "cli" | "sdk") {
            return bad("adapters.claude_code_driver is cli or sdk");
        }
        if !matches!(
            self.policy.on_exhausted.as_str(),
            "pause_task" | "downgrade_class"
        ) {
            return bad("policy.on_exhausted is pause_task or downgrade_class");
        }
        if self.policy.max_parallel_tasks == 0 || self.policy.max_parallel_tasks > 8 {
            return bad("policy.max_parallel_tasks is 1–8");
        }
        if self.link.health_interval_secs == 0 || self.meter.heartbeat_secs == 0 {
            return bad("link.health_interval_secs and meter.heartbeat_secs must be positive");
        }
        for listen in self.relay.listen.iter().chain(&self.metrics.listen) {
            let ok = listen
                .parse::<std::net::SocketAddr>()
                .is_ok_and(|a| a.ip().is_loopback() || !a.ip().is_unspecified());
            if !ok {
                return Err(ConfigError(format!(
                    "`{listen}` is not a specific listen address"
                )));
            }
        }
        for url in [
            &self.endpoints.link_url,
            &self.endpoints.api_url,
            &self.endpoints.llm_url,
            &self.endpoints.bao_url,
        ] {
            if !url.is_empty() && !url.starts_with("https://") && !url.starts_with("wss://") {
                return Err(ConfigError(format!(
                    "endpoint `{url}` must be https or wss"
                )));
            }
        }
        Ok(())
    }

    /// Renders the file (owner `ever-agent`, 0640; the enroller writes it).
    ///
    /// # Errors
    /// Serialisation (never for a valid config).
    pub fn render(&self) -> Result<String, ConfigError> {
        toml::to_string_pretty(self).map_err(|e| ConfigError(e.to_string()))
    }
}

/// Whether `enroll.toml`'s `platform_url` may be enrolled with: an `https` URL, or plain `http` to
/// `127.0.0.1`, a test controller on this machine (the one plain-http form the provisioner writes).
///
/// The URL is judged as the enrolment request is sent, by what a URL parser reads in it. A user
/// name or password is refused, so `http://127.0.0.1@evil.example.com` (whose host is
/// `evil.example.com`) is not this machine, and neither is `http://127.0.0.1.evil.example.com`.
/// Over plain `http` to another host, the request would carry the one-time enrolment token in
/// the clear.
fn enrolment_url_ok(raw: &str) -> bool {
    let Ok(url) = reqwest::Url::parse(raw) else {
        return false;
    };
    if !url.username().is_empty() || url.password().is_some() || url.host().is_none() {
        return false;
    }
    match url.scheme() {
        "https" => true,
        "http" => url.host_str() == Some("127.0.0.1"),
        _ => false,
    }
}

impl EnrollFile {
    /// Parses `enroll.toml`.
    ///
    /// # Errors
    /// Malformed TOML or values (exit 78).
    pub fn parse(text: &str) -> Result<Self, ConfigError> {
        let file: Self = toml::from_str(text)
            .map_err(|e| ConfigError(format!("enroll.toml: {}", e.message())))?;
        if !enrolment_url_ok(&file.platform_url) {
            return Err(ConfigError(
                "enroll.toml: platform_url must be https, with no user name or password (plain \
                 http only to 127.0.0.1, for tests)"
                    .into(),
            ));
        }
        if !ever_one_instance_proto::enroll::plausible_token(&file.token) {
            return Err(ConfigError(
                "enroll.toml: the token is not an etie_ token".into(),
            ));
        }
        if file.instance_id.is_empty() || file.instance_id.len() > 64 {
            return Err(ConfigError("enroll.toml: instance_id is required".into()));
        }
        Ok(file)
    }
}

#[cfg(test)]
mod tests {
    use super::{Config, EnrollFile};

    #[test]
    fn a_minimal_config_takes_the_spec_defaults_and_bad_values_fail() {
        let c = Config::parse("instance_id = \"0192f4a0\"\n").unwrap();
        assert_eq!(c.policy.max_parallel_tasks, 1);
        assert_eq!(c.meter.heartbeat_secs, 60);
        assert_eq!(c.adapters.enabled.len(), 4);
        assert!(
            !c.runtime_flags.openclaw_allowed,
            "OpenClaw is off by default"
        );
        let rendered = c.render().unwrap();
        assert_eq!(Config::parse(&rendered).unwrap(), c);
        assert!(Config::parse("instance_id = \"x\"\nmode = \"prod\"\n").is_err());
        assert!(Config::parse("instance_id = \"x\"\nnope = 1\n").is_err());
        assert!(
            Config::parse("instance_id = \"x\"\n[relay]\nlisten = [\"0.0.0.0:8787\"]\n").is_err()
        );
        assert!(
            Config::parse("instance_id = \"x\"\n[endpoints]\nlink_url = \"ws://plain\"\napi_url = \"\"\nllm_url = \"\"\nbao_url = \"\"\n")
                .is_err()
        );
    }

    #[test]
    fn the_enroll_file_never_shows_its_token() {
        let f = EnrollFile::parse(
            "platform_url = \"https://ops-instance.ever.co\"\ninstance_id = \"i\"\ntoken = \"etie_aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa\"\nmode = \"trial\"\n",
        )
        .unwrap();
        assert!(!format!("{f:?}").contains("etie_"));
        assert!(EnrollFile::parse("platform_url = \"http://evil\"\ninstance_id = \"i\"\ntoken = \"etie_aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa\"\n").is_err());
    }

    /// An `enroll.toml` naming `platform_url`.
    fn enroll_with(platform_url: &str) -> String {
        format!(
            "platform_url = \"{platform_url}\"\ninstance_id = \"i\"\ntoken = \"etie_aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa\"\n"
        )
    }

    #[test]
    fn plain_http_enrolment_to_a_name_that_starts_like_127_0_0_1_is_refused() {
        for url in [
            "http://127.0.0.1.evil.example.com",
            "http://127.0.0.1.evil.example.com:8970/enroll",
        ] {
            assert!(EnrollFile::parse(&enroll_with(url)).is_err(), "{url}");
        }
    }

    #[test]
    fn plain_http_enrolment_with_a_user_name_in_front_of_127_0_0_1_is_refused() {
        // The host is what follows the `@`.
        for url in [
            "http://127.0.0.1@evil.example.com",
            "http://127.0.0.1:8970@evil.example.com",
            "http://admin@127.0.0.1:8970",
            "https://127.0.0.1@m-instance.ever.co",
        ] {
            assert!(EnrollFile::parse(&enroll_with(url)).is_err(), "{url}");
        }
    }

    #[test]
    fn enrolment_is_over_https_or_plain_http_to_127_0_0_1_only() {
        for url in [
            "https://m-instance.ever.co",
            "http://127.0.0.1:8970",
            "http://127.0.0.1:8970/",
        ] {
            assert!(EnrollFile::parse(&enroll_with(url)).is_ok(), "{url}");
        }
        for url in [
            "http://localhost:8970",
            "http://127.0.0.2:8970",
            "ftp://127.0.0.1",
            "https://",
        ] {
            assert!(EnrollFile::parse(&enroll_with(url)).is_err(), "{url}");
        }
    }
}
