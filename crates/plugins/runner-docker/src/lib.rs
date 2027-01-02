//! `runner-docker` — each job in its own container (spec 001 D10: the self-host option).
//!
//! `docker run -d --rm --name ever-one-<ref> --env-file <tmp> <image> runner`: the job's
//! environment goes through a temporary env file (not the command line, which other users can
//! read) that is deleted as soon as the container has started. Config: `image` (default
//! `ghcr.io/ever-co/ever-one-runner:latest`), `docker` (the CLI, default `docker`), `network`,
//! `memory` (e.g. `1g`), `cpus` (e.g. `1`).

use std::sync::{Arc, OnceLock};

use async_trait::async_trait;
use ever_one_core::OneError;
use ever_one_plugin_api::{
    Capability, Plugin, PluginContext, PluginError, PluginId, PluginManifest, PluginResult,
    Registrar, Registration,
};
use ever_one_runner_api::{EndedReason, JobHandle, JobSpec, JobState, Runner, Runners};
use serde::Deserialize;

/// The manifest.
pub static MANIFEST: PluginManifest = PluginManifest {
    id: PluginId::new("runner-docker"),
    name: "Docker runner",
    version: "0.1.0",
    description: "Runs each console session or job in its own container.",
    capabilities: &[Capability::HttpOutbound],
    permissions: &[],
    outbound_hosts: &[],
    env: &[
        "PATH",
        "HOME",
        "USERPROFILE",
        "SYSTEMROOT",
        "TEMP",
        "TMP",
        "APPDATA",
        "LOCALAPPDATA",
        "PROGRAMDATA",
        "DOCKER_HOST",
        "DOCKER_CONTEXT",
        "DOCKER_CONFIG",
        "DOCKER_CERT_PATH",
        "DOCKER_TLS_VERIFY",
    ],
    storage: &[],
};

/// The default runner image.
pub const DEFAULT_IMAGE: &str = "ghcr.io/ever-co/ever-one-runner:latest";

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct Settings {
    image: Option<String>,
    docker: Option<String>,
    network: Option<String>,
    memory: Option<String>,
    cpus: Option<String>,
}

/// The runner.
#[derive(Clone)]
pub struct Docker {
    cli: String,
    image: String,
    network: Option<String>,
    memory: Option<String>,
    cpus: Option<String>,
}

fn upstream(e: impl std::fmt::Display) -> OneError {
    OneError::Upstream {
        service: "docker".into(),
        message: e.to_string(),
    }
}

/// `ever-one-<ref>` with only `[a-z0-9-]`.
fn container_name(job_ref: &str) -> String {
    let safe: String = job_ref
        .to_ascii_lowercase()
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() { c } else { '-' })
        .take(48)
        .collect();
    format!("ever-one-{safe}")
}

/// An env file: `KEY=value` lines; values with newlines are refused (docker cannot carry them).
fn env_file(spec: &JobSpec) -> Result<String, OneError> {
    let mut out = String::new();
    for (k, v) in &spec.env {
        if v.contains('\n') || k.contains('=') {
            return Err(OneError::invalid(format!(
                "environment variable `{k}` cannot be passed to docker"
            )));
        }
        out.push_str(k);
        out.push('=');
        out.push_str(v);
        out.push('\n');
    }
    Ok(out)
}

/// A container's `State.Status` and exit code → lifecycle and readiness (R102). A paused or
/// restarting container still exists but cannot stream: running, not ready.
fn map_container(status: &str, code: i32) -> (JobState, Option<EndedReason>, bool) {
    match status {
        "created" => (JobState::Starting, None, false),
        "running" => (JobState::Running, None, true),
        "restarting" | "paused" => (JobState::Running, None, false),
        _ => (
            JobState::Ended,
            Some(if code == 0 {
                EndedReason::Completed
            } else {
                EndedReason::Crashed
            }),
            false,
        ),
    }
}

/// Whether the CLI's error says the container does not exist (Docker: `No such object` or `No
/// such container`; Podman says it in lower case). Only that means a `--rm` container is gone.
fn gone(stderr: &str) -> bool {
    let stderr = stderr.to_ascii_lowercase();
    stderr.contains("no such object") || stderr.contains("no such container")
}

/// `docker rm -f`'s answer → whether the container is stopped. One that does not exist is; any
/// other failure (a daemon that does not answer) leaves it running and is an error.
fn removed(answer: Result<String, OneError>) -> Result<(), OneError> {
    match answer {
        Ok(_) => Ok(()),
        Err(OneError::Upstream { message, .. }) if gone(&message) => Ok(()),
        Err(e) => Err(e),
    }
}

/// What the docker CLI inherits from this process: how to find docker and talk to it, never the
/// server's own secrets.
const PASS_ENV: [&str; 14] = [
    "PATH",
    "HOME",
    "USERPROFILE",
    "SYSTEMROOT",
    "TEMP",
    "TMP",
    "APPDATA",
    "LOCALAPPDATA",
    "PROGRAMDATA",
    "DOCKER_HOST",
    "DOCKER_CONTEXT",
    "DOCKER_CONFIG",
    "DOCKER_CERT_PATH",
    "DOCKER_TLS_VERIFY",
];

impl Docker {
    async fn cli(&self, args: &[&str]) -> Result<String, OneError> {
        let out = tokio::process::Command::new(&self.cli)
            .args(args)
            .env_clear()
            .envs(PASS_ENV.iter().filter_map(|k| {
                ever_one_plugin_api::env::var(&crate::MANIFEST, k)
                    .ok()
                    .map(|v| ((*k).to_owned(), v))
            }))
            .output()
            .await
            .map_err(upstream)?;
        if out.status.success() {
            Ok(String::from_utf8_lossy(&out.stdout).trim().to_owned())
        } else {
            Err(upstream(
                String::from_utf8_lossy(&out.stderr).trim().to_owned(),
            ))
        }
    }
}

#[async_trait]
impl Runner for Docker {
    fn id(&self) -> &'static str {
        "docker"
    }

    async fn start(&self, spec: &JobSpec) -> Result<JobHandle, OneError> {
        let name = container_name(&spec.job_ref);
        // Idempotent: an existing container for this ref is the job, in whatever state it is.
        if let Ok(id) = self.cli(&["inspect", "-f", "{{.Id}}", &name]).await {
            return self.status(&id).await;
        }
        let path = std::env::temp_dir().join(format!("{name}-{}.env", ulid::Ulid::new()));
        // Owner-only from the first byte: the file holds the runner token and the Git token.
        let contents = env_file(spec)?;
        let mut options = tokio::fs::OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        options.mode(0o600);
        let mut file = options.open(&path).await.map_err(upstream)?;
        tokio::io::AsyncWriteExt::write_all(&mut file, contents.as_bytes())
            .await
            .map_err(upstream)?;
        drop(file);
        let path_str = path.to_string_lossy().into_owned();
        let mut args: Vec<String> = vec![
            "run".into(),
            "-d".into(),
            "--rm".into(),
            "--name".into(),
            name.clone(),
            "--env-file".into(),
            path_str,
            "--label".into(),
            "ever-one.job=1".into(),
        ];
        if let Some(n) = &self.network {
            args.extend(["--network".into(), n.clone()]);
        }
        if let Some(m) = &self.memory {
            args.extend(["--memory".into(), m.clone()]);
        }
        if let Some(c) = &self.cpus {
            args.extend(["--cpus".into(), c.clone()]);
        }
        args.extend([self.image.clone(), "runner".into()]);
        let result = self
            .cli(&args.iter().map(String::as_str).collect::<Vec<_>>())
            .await;
        let _ = tokio::fs::remove_file(&path).await;
        let id = result?;
        // Just started: the agent inside has not dialled the relay yet.
        Ok(JobHandle::new(id, "docker", JobState::Starting, None))
    }

    async fn status(&self, id: &str) -> Result<JobHandle, OneError> {
        let state = match self
            .cli(&["inspect", "-f", "{{.State.Status}} {{.State.ExitCode}}", id])
            .await
        {
            Ok(s) => s,
            // `--rm` removes a finished container: gone means ended.
            Err(OneError::Upstream { message, .. }) if gone(&message) => "exited 0".into(),
            // Anything else (the daemon restarting, `DOCKER_HOST` unreachable) is not an answer:
            // the caller asks again later rather than ending a container that may be working.
            Err(e) => return Err(e),
        };
        let mut parts = state.split_whitespace();
        let status = parts.next().unwrap_or("exited");
        let code: i32 = parts.next().and_then(|c| c.parse().ok()).unwrap_or(0);
        let (state, ended_reason, ready) = map_container(status, code);
        Ok(JobHandle::new(id, "docker", state, ended_reason).ready_when(ready))
    }

    async fn end(&self, id: &str, _reason: EndedReason) -> Result<(), OneError> {
        removed(self.cli(&["rm", "-f", id]).await)
    }
}

/// The plugin.
#[derive(Default)]
pub struct DockerRunnerPlugin {
    runner: OnceLock<Docker>,
}

impl DockerRunnerPlugin {
    /// A fresh plugin.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }
}

#[async_trait]
impl Plugin for DockerRunnerPlugin {
    fn manifest(&self) -> &'static PluginManifest {
        &MANIFEST
    }

    async fn init(&self, cx: &PluginContext) -> PluginResult<()> {
        // Opt-in: a docker runner registers only when configured.
        if cx.config().is_null() {
            return Ok(());
        }
        let s: Settings = serde_json::from_value(cx.config().clone())
            .map_err(|e| PluginError::config(MANIFEST.id, e))?;
        let runner = Docker {
            cli: s.docker.unwrap_or_else(|| "docker".into()),
            image: s.image.unwrap_or_else(|| DEFAULT_IMAGE.into()),
            network: s.network,
            memory: s.memory,
            cpus: s.cpus,
        };
        cx.resources()
            .require::<Runners>(MANIFEST.id)?
            .register(Arc::new(runner.clone()));
        let _ = self.runner.set(runner);
        Ok(())
    }

    fn register(&self, _registrar: &mut Registrar<'_>) -> PluginResult<Vec<Registration>> {
        Ok(Vec::new())
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, reason = "tests")]

    #[test]
    fn what_a_child_inherits_is_declared() {
        assert!(
            super::PASS_ENV
                .iter()
                .all(|n| super::MANIFEST.env.contains(n))
        );
    }
    use std::collections::BTreeMap;

    use ever_one_runner_api::{EndedReason, JobHandle, JobSpec, JobState};

    use super::{container_name, env_file, gone, map_container, removed, upstream};

    #[test]
    fn only_a_missing_container_is_gone() {
        for missing in [
            "Error: No such object: ever-one-01abc",
            "Error response from daemon: No such container: 4f1c",
            "Error: no such object: \"ever-one-01abc\"",
        ] {
            assert!(gone(missing), "{missing}");
        }
        // The daemon or its endpoint failing says nothing about the container.
        for failure in [
            "Cannot connect to the Docker daemon at unix:///var/run/docker.sock. Is the docker daemon running?",
            "error during connect: Get \"https://10.0.0.5:2376/v1.47/containers/4f1c/json\": dial tcp: i/o timeout",
            "Error response from daemon: client version 1.47 is too new",
            "program not found",
        ] {
            assert!(!gone(failure), "{failure}");
        }
    }

    #[test]
    fn a_container_docker_did_not_remove_is_not_stopped() {
        assert!(removed(Ok("4f1c".into())).is_ok());
        assert!(
            removed(Err(upstream(
                "Error response from daemon: No such container: 4f1c"
            )))
            .is_ok()
        );
        assert!(
            removed(Err(upstream(
                "Cannot connect to the Docker daemon at unix:///var/run/docker.sock. Is the docker daemon running?"
            )))
            .is_err()
        );
    }

    #[test]
    fn paused_and_restarting_containers_are_not_ready() {
        let handle = |status: &str, code: i32| {
            let (state, reason, ready) = map_container(status, code);
            JobHandle::new("c", "docker", state, reason).ready_when(ready)
        };
        let running = handle("running", 0);
        assert_eq!((running.state, running.ready), (JobState::Running, true));
        for status in ["paused", "restarting"] {
            let h = handle(status, 0);
            assert_eq!((h.state, h.ready), (JobState::Running, false), "{status}");
        }
        let created = handle("created", 0);
        assert_eq!((created.state, created.ready), (JobState::Starting, false));
        let crashed = handle("exited", 1);
        assert_eq!(
            (crashed.state, crashed.ended_reason, crashed.ready),
            (JobState::Ended, Some(EndedReason::Crashed), false)
        );
        assert_eq!(handle("dead", 0).ended_reason, Some(EndedReason::Completed));
    }

    #[test]
    fn names_are_docker_safe_and_env_files_refuse_newlines() {
        assert_eq!(container_name("01ABC_x"), "ever-one-01abc-x");
        let mut env = BTreeMap::new();
        env.insert("A".into(), "1".into());
        let spec = JobSpec {
            kind: "console".into(),
            job_ref: "r".into(),
            data_repo: None,
            env,
            payload: serde_json::Value::Null,
        };
        assert_eq!(env_file(&spec).unwrap(), "A=1\n");
        let mut bad = spec.clone();
        bad.env.insert("B".into(), "x\ny".into());
        assert!(env_file(&bad).is_err());
    }
}
