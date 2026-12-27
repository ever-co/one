//! Release install (IA §10.2, minimal; spec 016 decision 31): download the bundle, check its sha256
//! and the registry's Ed25519 signature **with the image's key only**, unpack the `tar.zst` into
//! `/srv/agent/releases/<slug>@<version>/`, flip `current`, keep the last two. Then the release is
//! read: the action policy, the model classes, the loop policy, the budget, the MCP servers and the
//! system prompt (rendered the way the agent kit renders it).
//!
//! **The v0 signature contract** (agent-repo spec §8.4 says "signs the bundle digest"): Ed25519 over
//! the ASCII lowercase hex sha256 of the bundle, base64. Ever Ops' registry (M-CAT) signs the same.

use std::collections::BTreeMap;
use std::io::Read as _;
use std::path::{Path, PathBuf};

use anyhow::{Context as _, bail, ensure};
use base64::Engine as _;
use futures_util::StreamExt as _;
use serde::Deserialize;
use sha2::{Digest as _, Sha256};

use crate::config::ReleaseConfig;
use crate::policy::ReleasePolicy;

/// The largest bundle accepted (agent-repo spec §3.1: the runtime bundle is far smaller).
pub const MAX_BUNDLE_BYTES: u64 = 200 * 1024 * 1024;

/// An MCP server of `tools/mcp.toml` (agent-repo spec §5.6).
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct McpServer {
    /// Its name.
    pub name: String,
    /// `npm`, `oci` or `binary`.
    #[serde(default)]
    pub source: String,
    /// The package.
    #[serde(default)]
    pub package: String,
    /// Its pinned version.
    #[serde(default)]
    pub version: String,
    /// Arguments.
    #[serde(default)]
    pub args: Vec<String>,
    /// Non-secret environment.
    #[serde(default)]
    pub env: BTreeMap<String, String>,
    /// Secret names leased as `mcp/<name>` (decision 17).
    #[serde(default)]
    pub secrets: Vec<String>,
    /// Runtimes it is offered to (empty: all).
    #[serde(default)]
    pub runtimes: Vec<String>,
}

impl McpServer {
    /// The command line that starts it (before `mcp-exec` wraps it).
    #[must_use]
    pub fn command(&self) -> Vec<String> {
        let mut cmd = match self.source.as_str() {
            "npm" => vec![
                "npx".to_owned(),
                "--yes".to_owned(),
                format!("{}@{}", self.package, self.version),
            ],
            _ => vec![self.package.clone()],
        };
        cmd.extend(self.args.iter().cloned());
        cmd
    }
}

/// What the runtime needs from a release.
#[derive(Debug, Clone, Default)]
pub struct Release {
    /// `slug@version`.
    pub label: String,
    /// Where it is unpacked.
    pub dir: PathBuf,
    /// `[release].version`.
    pub version: String,
    /// `[agent]`: name, title, slug.
    pub agent: BTreeMap<String, String>,
    /// `[policy]` lists.
    pub policy: ReleasePolicy,
    /// `[models.classes]`: class → `[model, fallbacks…]`.
    pub models: BTreeMap<String, Vec<String>>,
    /// `[runtime].supported`.
    pub runtimes: Vec<String>,
    /// `[runtime].default`.
    pub default_runtime: String,
    /// `[policy]` loop numbers present in the release (`max_parallel_tasks`, …).
    pub loop_overrides: BTreeMap<String, u64>,
    /// `[models.budget].cost_usd_per_hour` in micros (0: none).
    pub hour_budget_usd_micros: u64,
    /// `[models.budget].warn_ratio`.
    pub warn_ratio: Option<f64>,
    /// `[models.budget].on_exhausted`.
    pub on_exhausted: Option<String>,
    /// `tools/mcp.toml`.
    pub mcp_servers: Vec<McpServer>,
}

/// A slug or a version that may name a directory: `[a-z0-9._-]`, ≤ 64, no leading dot, no `..`.
#[must_use]
pub fn safe_label_part(s: &str) -> bool {
    !s.is_empty()
        && s.len() <= 64
        && !s.starts_with('.')
        && !s.contains("..")
        && s.bytes().all(|b| {
            b.is_ascii_lowercase() || b.is_ascii_digit() || matches!(b, b'.' | b'_' | b'-')
        })
}

/// The ASCII lowercase hex sha256.
#[must_use]
pub fn sha256_hex(bytes: &[u8]) -> String {
    hex::encode(Sha256::digest(bytes))
}

/// Verifies the registry signature: Ed25519 over the hex digest.
#[must_use]
pub fn verify_bundle_signature(public: &[u8], sha256_hex: &str, signature_b64: &str) -> bool {
    let Ok(signature) = base64::engine::general_purpose::STANDARD.decode(signature_b64.trim())
    else {
        return false;
    };
    ring::signature::UnparsedPublicKey::new(&ring::signature::ED25519, public)
        .verify(sha256_hex.as_bytes(), &signature)
        .is_ok()
}

/// Downloads a bundle (bounded).
///
/// # Errors
/// Transport, status or size.
pub async fn download(http: &reqwest::Client, url: &str) -> anyhow::Result<Vec<u8>> {
    let response = http
        .get(url)
        .send()
        .await
        .map_err(|e| anyhow::anyhow!("download: {}", e.without_url()))?;
    ensure!(
        response.status().is_success(),
        "download: HTTP {}",
        response.status()
    );
    let mut body = Vec::new();
    let mut stream = response.bytes_stream();
    while let Some(chunk) = stream.next().await {
        let chunk = chunk.map_err(|e| anyhow::anyhow!("download: {}", e.without_url()))?;
        body.extend_from_slice(&chunk);
        ensure!(
            body.len() as u64 <= MAX_BUNDLE_BYTES,
            "the bundle is larger than {MAX_BUNDLE_BYTES} bytes"
        );
    }
    Ok(body)
}

/// Unpacks a `tar.zst` into `dest` (created). Only regular files and directories; no absolute
/// paths, no `..`, no links.
///
/// # Errors
/// A malformed archive or an entry that tries to leave `dest`.
pub fn unpack(bundle: &[u8], dest: &Path) -> anyhow::Result<()> {
    let mut decoder = ruzstd::decoding::StreamingDecoder::new(bundle)
        .map_err(|e| anyhow::anyhow!("zstd: {e}"))?;
    let mut tar_bytes = Vec::new();
    decoder.read_to_end(&mut tar_bytes).context("zstd")?;
    std::fs::create_dir_all(dest).with_context(|| format!("create {}", dest.display()))?;
    let mut archive = tar::Archive::new(tar_bytes.as_slice());
    for entry in archive.entries().context("tar")? {
        let mut entry = entry.context("tar entry")?;
        let kind = entry.header().entry_type();
        let path = entry.path().context("tar path")?.into_owned();
        ensure!(
            path.components().all(|c| matches!(
                c,
                std::path::Component::Normal(_) | std::path::Component::CurDir
            )),
            "the bundle entry {} leaves the release directory",
            path.display()
        );
        if kind.is_dir() {
            std::fs::create_dir_all(dest.join(&path))?;
        } else if kind.is_file() {
            let target = dest.join(&path);
            if let Some(parent) = target.parent() {
                std::fs::create_dir_all(parent)?;
            }
            let mut bytes = Vec::new();
            entry.read_to_end(&mut bytes)?;
            std::fs::write(&target, bytes)
                .with_context(|| format!("write {}", target.display()))?;
        } else if !matches!(
            kind,
            tar::EntryType::XGlobalHeader | tar::EntryType::XHeader
        ) {
            bail!(
                "the bundle entry {} is not a file or a directory",
                path.display()
            );
        }
    }
    Ok(())
}

/// Installs the pinned release (or finds it installed): verify, unpack, flip `current`, prune.
///
/// # Errors
/// A digest or signature mismatch, or I/O.
pub async fn install(
    pin: &ReleaseConfig,
    releases: &Path,
    release_key: &Path,
    http: &reqwest::Client,
) -> anyhow::Result<Release> {
    ensure!(!pin.agent_slug.is_empty(), "no release is pinned");
    ensure!(
        safe_label_part(&pin.agent_slug) && safe_label_part(&pin.version),
        "release.verify_failed: an unsafe release slug or version"
    );
    let label = pin.label();
    let dir = releases.join(&label);
    let marker = dir.join(".verified");
    if std::fs::read_to_string(&marker).is_ok_and(|s| s.trim() == pin.sha256) {
        flip_current(releases, &label)?;
        return load(&dir, &label);
    }
    // The image's key only: nothing the controller sends can replace it (decision 31).
    let key = crate::enroll::load_ed25519_public(release_key).context("the image's release key")?;
    let bundle = download(http, &pin.bundle_url).await?;
    let digest = sha256_hex(&bundle);
    ensure!(
        digest.eq_ignore_ascii_case(pin.sha256.trim()),
        "release.verify_failed: sha256 {digest} is not the pinned {}",
        pin.sha256
    );
    ensure!(
        verify_bundle_signature(&key, &digest, &pin.signature),
        "release.verify_failed: the registry signature does not verify"
    );
    let staging = releases.join(format!(".staging-{}", ulid::Ulid::new()));
    let unpacked = unpack(&bundle, &staging);
    if let Err(error) = unpacked {
        let _ = std::fs::remove_dir_all(&staging);
        return Err(error);
    }
    // The signature covers the digest; the bundle's own `agent.toml` binds the digest to the
    // pinned slug and version, so a signed bundle cannot be installed under another label.
    match load(&staging, &label) {
        Ok(r) if r.agent.get("slug") == Some(&pin.agent_slug) && r.version == pin.version => {}
        Ok(_) => {
            let _ = std::fs::remove_dir_all(&staging);
            bail!("release.verify_failed: the bundle is not {label}");
        }
        Err(error) => {
            let _ = std::fs::remove_dir_all(&staging);
            return Err(error);
        }
    }
    std::fs::write(staging.join(".verified"), &digest)?;
    if dir.exists() {
        std::fs::remove_dir_all(&dir).with_context(|| format!("replace {}", dir.display()))?;
    }
    std::fs::rename(&staging, &dir).with_context(|| format!("install {}", dir.display()))?;
    flip_current(releases, &label)?;
    prune(releases, &label);
    load(&dir, &label)
}

fn flip_current(releases: &Path, label: &str) -> anyhow::Result<()> {
    let previous = std::fs::read_to_string(releases.join("current.label")).unwrap_or_default();
    if previous.trim() != label {
        std::fs::write(releases.join("previous.label"), previous.trim())?;
    }
    std::fs::write(releases.join("current.label"), label)?;
    #[cfg(unix)]
    {
        let tmp = releases.join(".current.tmp");
        let _ = std::fs::remove_file(&tmp);
        std::os::unix::fs::symlink(label, &tmp)?;
        std::fs::rename(&tmp, releases.join("current"))?;
    }
    Ok(())
}

/// Keeps the current and the previous release (IA §10.2 step 6).
fn prune(releases: &Path, current: &str) {
    let previous = std::fs::read_to_string(releases.join("previous.label")).unwrap_or_default();
    let Ok(entries) = std::fs::read_dir(releases) else {
        return;
    };
    for entry in entries.flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        let keep = name == current
            || name == previous.trim()
            || !name.contains('@')
            || !entry.file_type().is_ok_and(|t| t.is_dir());
        if !keep {
            let _ = std::fs::remove_dir_all(entry.path());
        }
    }
}

fn strings(value: Option<&toml::Value>) -> Vec<String> {
    value
        .and_then(toml::Value::as_array)
        .map(|a| {
            a.iter()
                .filter_map(|v| v.as_str().map(str::to_owned))
                .collect()
        })
        .unwrap_or_default()
}

/// Reads an unpacked release.
///
/// # Errors
/// A missing or malformed `agent.toml`.
pub fn load(dir: &Path, label: &str) -> anyhow::Result<Release> {
    let text =
        std::fs::read_to_string(dir.join("agent.toml")).context("the release's agent.toml")?;
    let manifest: toml::Value = toml::from_str(&text).context("the release's agent.toml")?;
    let mut release = Release {
        label: label.to_owned(),
        dir: dir.to_path_buf(),
        ..Release::default()
    };
    manifest
        .get("release")
        .and_then(|r| r.get("version"))
        .and_then(toml::Value::as_str)
        .unwrap_or_default()
        .clone_into(&mut release.version);
    if let Some(agent) = manifest.get("agent").and_then(toml::Value::as_table) {
        for key in ["name", "title", "slug"] {
            if let Some(v) = agent.get(key).and_then(toml::Value::as_str) {
                release.agent.insert(key.to_owned(), v.to_owned());
            }
        }
    }
    let policy = manifest.get("policy");
    release.policy = ReleasePolicy {
        auto_approved: strings(policy.and_then(|p| p.get("auto_approved"))),
        outbound_requires_approval: strings(
            policy.and_then(|p| p.get("outbound_requires_approval")),
        ),
        forbidden: strings(policy.and_then(|p| p.get("forbidden"))),
    };
    for key in [
        "max_parallel_tasks",
        "max_task_minutes",
        "idle_timeout_minutes",
        "stuck_after_minutes",
        "max_retries",
    ] {
        if let Some(n) = policy
            .and_then(|p| p.get(key))
            .and_then(toml::Value::as_integer)
            .and_then(|n| u64::try_from(n).ok())
        {
            release.loop_overrides.insert(key.to_owned(), n);
        }
    }
    let runtime = manifest.get("runtime");
    release.runtimes = strings(runtime.and_then(|r| r.get("supported")));
    runtime
        .and_then(|r| r.get("default"))
        .and_then(toml::Value::as_str)
        .unwrap_or_default()
        .clone_into(&mut release.default_runtime);
    if let Some(classes) = manifest
        .get("models")
        .and_then(|m| m.get("classes"))
        .and_then(toml::Value::as_table)
    {
        for (class, spec) in classes {
            let mut list: Vec<String> = spec
                .get("model")
                .and_then(toml::Value::as_str)
                .map(str::to_owned)
                .into_iter()
                .collect();
            list.extend(strings(spec.get("fallbacks")));
            release.models.insert(class.clone(), list);
        }
    }
    if let Some(budget) = manifest.get("models").and_then(|m| m.get("budget")) {
        if let Some(usd) = budget.get("cost_usd_per_hour").and_then(|v| {
            #[allow(clippy::cast_precision_loss, reason = "a USD amount")]
            v.as_float().or_else(|| v.as_integer().map(|i| i as f64))
        }) {
            #[allow(
                clippy::cast_possible_truncation,
                clippy::cast_sign_loss,
                reason = "a non-negative USD amount in micros"
            )]
            {
                release.hour_budget_usd_micros = (usd.max(0.0) * 1_000_000.0).round() as u64;
            }
        }
        release.warn_ratio = budget.get("warn_ratio").and_then(toml::Value::as_float);
        release.on_exhausted = budget
            .get("on_exhausted")
            .and_then(toml::Value::as_str)
            .map(str::to_owned);
    }
    if let Ok(text) = std::fs::read_to_string(dir.join("tools/mcp.toml")) {
        #[derive(Deserialize)]
        struct McpToml {
            #[serde(default)]
            server: Vec<McpServer>,
        }
        let parsed: McpToml = toml::from_str(&text).context("the release's tools/mcp.toml")?;
        release.mcp_servers = parsed.server;
    }
    Ok(release)
}

impl Release {
    fn template(&self, runtime: &str, file: &str) -> Option<String> {
        let over = self.dir.join("prompts").join(runtime).join(file);
        std::fs::read_to_string(over)
            .or_else(|_| std::fs::read_to_string(self.dir.join("prompts/common").join(file)))
            .ok()
    }

    /// `AGENT.md` without its front matter.
    #[must_use]
    pub fn agent_md(&self) -> String {
        let text = std::fs::read_to_string(self.dir.join("AGENT.md")).unwrap_or_default();
        if let Some(rest) = text.strip_prefix("---\n")
            && let Some((_, body)) = rest.split_once("\n---")
        {
            return body.trim_start_matches('\n').trim_start().to_owned();
        }
        text
    }

    /// The system prompt for `runtime` (agent-repo spec §5.4, IA §6.3; the kit's `render_system`).
    ///
    /// # Errors
    /// A template that does not render.
    pub fn system_prompt(&self, runtime: &str) -> anyhow::Result<String> {
        let Some(template) = self.template(runtime, "system.md") else {
            return Ok(self.agent_md());
        };
        let mut env = minijinja::Environment::new();
        env.add_template_owned("system", template)
            .map_err(|e| anyhow::anyhow!("system.md: {e}"))?;
        let version = self.label.split_once('@').map_or("", |(_, v)| v);
        env.get_template("system")
            .and_then(|t| {
                t.render(minijinja::context! {
                    agent_md => self.agent_md(),
                    agent => minijinja::context! {
                        name => self.agent.get("name").cloned().unwrap_or_default(),
                        title => self.agent.get("title").cloned().unwrap_or_default(),
                        slug => self.agent.get("slug").cloned().unwrap_or_default(),
                    },
                    runtime => runtime,
                    release => version,
                })
            })
            .map_err(|e| anyhow::anyhow!("rendering system.md: {e}"))
    }

    /// The brief (the kit's `render_brief`): `context` is what `ever.get_task` returns.
    ///
    /// # Errors
    /// A template that does not render.
    pub fn brief(&self, runtime: &str, context: &serde_json::Value) -> anyhow::Result<String> {
        let Some(template) = self.template(runtime, "brief.md.j2") else {
            return Ok(format!(
                "# Task {}: {}\n\n{}",
                context["task"]["id"].as_str().unwrap_or_default(),
                context["task"]["title"].as_str().unwrap_or_default(),
                context["task"]["body"].as_str().unwrap_or_default()
            ));
        };
        let mut env = minijinja::Environment::new();
        env.add_template_owned("brief", template)
            .map_err(|e| anyhow::anyhow!("brief.md.j2: {e}"))?;
        env.get_template("brief")
            .and_then(|t| t.render(minijinja::value::Value::from_serialize(context)))
            .map_err(|e| anyhow::anyhow!("rendering brief.md.j2: {e}"))
    }

    /// `AGENT.md` §Definition of done, verbatim.
    #[must_use]
    pub fn definition_of_done(&self) -> String {
        let text = self.agent_md();
        let mut out = Vec::new();
        let mut inside = false;
        for line in text.lines() {
            if let Some(heading) = line.strip_prefix("## ") {
                inside = heading.trim().eq_ignore_ascii_case("Definition of done");
                continue;
            }
            if inside {
                out.push(line);
            }
        }
        out.join("\n").trim().to_owned()
    }

    /// The models a run of `class` may use (IA §4.4 item 3): the class's list plus every `cheap` one.
    #[must_use]
    pub fn allowed_models(&self, class: &str) -> Vec<String> {
        let mut out = self.models.get(class).cloned().unwrap_or_default();
        for m in self.models.get("cheap").into_iter().flatten() {
            if !out.contains(m) {
                out.push(m.clone());
            }
        }
        out
    }

    /// The first model of `class` a runtime can call (`anthropic/…` for Claude Code, `openai/…` for
    /// Codex; any for the others), and the usable fallbacks.
    #[must_use]
    pub fn model_for(&self, class: &str, providers: &[&str]) -> (String, Vec<String>) {
        let list = self
            .models
            .get(class)
            .or_else(|| self.models.get("code"))
            .cloned()
            .unwrap_or_default();
        let usable: Vec<String> = list
            .into_iter()
            .filter(|m| {
                providers.is_empty()
                    || providers
                        .iter()
                        .any(|p| m.split_once('/').is_some_and(|(prov, _)| prov == *p))
            })
            .collect();
        let mut it = usable.into_iter();
        let first = it.next().unwrap_or_default();
        (first, it.collect())
    }
}

#[cfg(test)]
mod tests {
    use super::{Release, load, sha256_hex, unpack, verify_bundle_signature};

    pub(crate) fn pack(files: &[(&str, &str)]) -> Vec<u8> {
        let mut tar = tar::Builder::new(Vec::new());
        for (path, body) in files {
            let mut header = tar::Header::new_gnu();
            header.set_size(body.len() as u64);
            header.set_mode(0o644);
            header.set_cksum();
            tar.append_data(&mut header, path, body.as_bytes()).unwrap();
        }
        let raw = tar.into_inner().unwrap();
        ruzstd::encoding::compress_to_vec(
            raw.as_slice(),
            ruzstd::encoding::CompressionLevel::Fastest,
        )
    }

    const AGENT_TOML: &str = r#"
[agent]
name = "Juno"
title = "Engineer"
slug = "juno"
[runtime]
supported = ["claude-code", "codex"]
default = "claude-code"
[models.classes.code]
model = "anthropic/claude-sonnet-5-5"
fallbacks = ["openai/gpt-5-codex"]
[models.classes.cheap]
model = "anthropic/claude-haiku-5-5"
fallbacks = ["openai/gpt-5-mini"]
[models.budget]
cost_usd_per_hour = 10.0
warn_ratio = 0.8
on_exhausted = "pause_task"
[policy]
auto_approved = ["pr.draft"]
outbound_requires_approval = ["pr.ready"]
forbidden = ["pr.merge"]
max_retries = 2
"#;

    #[test]
    fn a_bundle_unpacks_and_reads() {
        let dir = std::env::temp_dir().join(format!("ia-release-{}", ulid::Ulid::new()));
        let bundle = pack(&[
            ("agent.toml", AGENT_TOML),
            (
                "AGENT.md",
                "---\nname: x\n---\n# Juno\n\n## Definition of done\nTests pass.\n",
            ),
            (
                "prompts/common/system.md",
                "You are {{ agent.name }} on {{ runtime }}, release {{ release }}.\n{{ agent_md }}",
            ),
            (
                "tools/mcp.toml",
                "[[server]]\nname = \"playwright\"\nsource = \"npm\"\npackage = \"@playwright/mcp\"\nversion = \"0.0.41\"\nargs = [\"--headless\"]\nsecrets = [\"TOKEN\"]\n",
            ),
        ]);
        unpack(&bundle, &dir.join("juno@1.0.0")).unwrap();
        let r: Release = load(&dir.join("juno@1.0.0"), "juno@1.0.0").unwrap();
        assert_eq!(r.policy.forbidden, vec!["pr.merge"]);
        assert_eq!(r.loop_overrides["max_retries"], 2);
        assert_eq!(r.hour_budget_usd_micros, 10_000_000);
        assert_eq!(r.allowed_models("code").len(), 4);
        assert_eq!(r.model_for("code", &["openai"]).0, "openai/gpt-5-codex");
        assert_eq!(
            r.mcp_servers[0].command(),
            vec!["npx", "--yes", "@playwright/mcp@0.0.41", "--headless"]
        );
        let system = r.system_prompt("codex").unwrap();
        assert!(
            system.starts_with("You are Juno on codex, release 1.0.0."),
            "{system}"
        );
        assert!(!system.contains("name: x"), "front matter is dropped");
        assert_eq!(r.definition_of_done(), "Tests pass.");
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn hostile_archives_and_bad_signatures_are_refused() {
        use base64::Engine as _;
        use ring::signature::KeyPair as _;
        let dir = std::env::temp_dir().join(format!("ia-release-{}", ulid::Ulid::new()));
        let mut tar = tar::Builder::new(Vec::new());
        let mut header = tar::Header::new_gnu();
        header.set_size(1);
        header.set_mode(0o644);
        // `append_data` refuses `..`; write the name by hand as a hostile packer would.
        header.as_gnu_mut().unwrap().name[..9].copy_from_slice(b"../escape");
        header.set_cksum();
        tar.append(&header, &b"x"[..]).unwrap();
        let raw = tar.into_inner().unwrap();
        let bundle = ruzstd::encoding::compress_to_vec(
            raw.as_slice(),
            ruzstd::encoding::CompressionLevel::Fastest,
        );
        assert!(unpack(&bundle, &dir).is_err());
        assert!(!dir.parent().unwrap().join("escape").exists());
        let rng = ring::rand::SystemRandom::new();
        let pkcs8 = ring::signature::Ed25519KeyPair::generate_pkcs8(&rng).unwrap();
        let key = ring::signature::Ed25519KeyPair::from_pkcs8(pkcs8.as_ref()).unwrap();
        let digest = sha256_hex(b"bundle");
        let sig =
            base64::engine::general_purpose::STANDARD.encode(key.sign(digest.as_bytes()).as_ref());
        assert!(verify_bundle_signature(
            key.public_key().as_ref(),
            &digest,
            &sig
        ));
        assert!(!verify_bundle_signature(
            key.public_key().as_ref(),
            &sha256_hex(b"other"),
            &sig
        ));
        let _ = std::fs::remove_dir_all(dir);
    }
}
