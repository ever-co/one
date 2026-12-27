//! `runner-local` — jobs on this machine (spec 001 D10: the self-host default).
//!
//! `mode: "in-process"` (default) runs the runner agent as a task inside this process — the
//! simplest single-binary self-host (`ever-one serve --with-worker`). `mode: "process"` starts
//! `ever-one runner` as a child process with **only** the job's environment, for isolation.

use std::collections::HashMap;
use std::sync::{Arc, Mutex, OnceLock, PoisonError};

use async_trait::async_trait;
use ever_one_core::OneError;
use ever_one_plugin_api::{
    Plugin, PluginContext, PluginError, PluginId, PluginManifest, PluginResult, Registrar,
    Registration,
};
use ever_one_runner_api::{EndedReason, JobHandle, JobSpec, JobState, Runner, Runners};
use serde::Deserialize;
use serde_json::Value;
use tokio_util::sync::CancellationToken;

/// What a runner process inherits from this one: enough to find programs and a temp dir.
const PASS_ENV: [&str; 7] = [
    "PATH",
    "HOME",
    "USERPROFILE",
    "SYSTEMROOT",
    "TEMP",
    "TMP",
    "LANG",
];

/// The manifest.
pub static MANIFEST: PluginManifest = PluginManifest {
    id: PluginId::new("runner-local"),
    name: "Local runner",
    version: "0.1.0",
    description: "Runs console sessions and jobs on this machine (in-process or as child processes).",
    capabilities: &[],
    permissions: &[],
    outbound_hosts: &[],
    env: &[
        "PATH",
        "HOME",
        "USERPROFILE",
        "SYSTEMROOT",
        "TEMP",
        "TMP",
        "LANG",
    ],
    storage: &[],
};

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct Settings {
    /// Offer this runner. Jobs run as the server's own OS user, next to its database URL and seal
    /// keys, so it is offered only on a developer's machine (a loopback public URL) unless the
    /// operator turns it on (a single-tenant install that trusts every member).
    enabled: Option<bool>,
    /// `in-process` or `process`. Default: `in-process` when the public URL is loopback (a
    /// developer's machine), `process` otherwise.
    mode: Option<String>,
    /// The binary for `process` mode (default: this executable).
    binary: Option<String>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Mode {
    InProcess,
    Process,
}

struct Job {
    cancel: CancellationToken,
    done: Arc<Mutex<Option<i32>>>,
}

/// The runner.
#[derive(Clone)]
pub struct Local {
    mode: Mode,
    binary: String,
    jobs: Arc<Mutex<HashMap<String, Job>>>,
}

impl Local {
    fn with<T>(&self, f: impl FnOnce(&mut HashMap<String, Job>) -> T) -> T {
        f(&mut self.jobs.lock().unwrap_or_else(PoisonError::into_inner))
    }
}

#[async_trait]
impl Runner for Local {
    fn id(&self) -> &'static str {
        "local"
    }

    async fn start(&self, spec: &JobSpec) -> Result<JobHandle, OneError> {
        if self.with(|jobs| jobs.contains_key(&spec.job_ref)) {
            return self.status(&spec.job_ref).await;
        }
        let cancel = CancellationToken::new();
        let done = Arc::new(Mutex::new(None));
        match self.mode {
            Mode::InProcess => {
                let cfg = ever_one_runner_agent::AgentConfig::from_env(&spec.env)
                    .map_err(|e| OneError::invalid(e.to_string()))?;
                let (c, d) = (cancel.clone(), done.clone());
                tokio::spawn(async move {
                    let code = Box::pin(ever_one_runner_agent::run_until(cfg, c))
                        .await
                        .unwrap_or(1);
                    *d.lock().unwrap_or_else(PoisonError::into_inner) = Some(code);
                });
            }
            Mode::Process => {
                let mut child = tokio::process::Command::new(&self.binary)
                    .arg("runner")
                    .env_clear()
                    .envs(&spec.env)
                    .envs(PASS_ENV.iter().filter_map(|k| {
                        ever_one_plugin_api::env::var(&crate::MANIFEST, k)
                            .ok()
                            .map(|v| ((*k).to_owned(), v))
                    }))
                    .kill_on_drop(true)
                    .spawn()
                    .map_err(|e| OneError::Upstream {
                        service: "runner-local".into(),
                        message: e.to_string(),
                    })?;
                let (c, d) = (cancel.clone(), done.clone());
                tokio::spawn(async move {
                    let code = tokio::select! {
                        status = child.wait() => status.ok().and_then(|s| s.code()).unwrap_or(1),
                        () = c.cancelled() => {
                            let _ = child.kill().await;
                            130
                        }
                    };
                    *d.lock().unwrap_or_else(PoisonError::into_inner) = Some(code);
                });
            }
        }
        self.with(|jobs| jobs.insert(spec.job_ref.clone(), Job { cancel, done }));
        // Ready at once: the agent is already running here.
        Ok(JobHandle::new(
            spec.job_ref.clone(),
            "local",
            JobState::Running,
            None,
        ))
    }

    async fn status(&self, id: &str) -> Result<JobHandle, OneError> {
        let code = self
            .with(|jobs| {
                jobs.get(id)
                    .map(|j| *j.done.lock().unwrap_or_else(PoisonError::into_inner))
            })
            .ok_or_else(|| OneError::not_found("job"))?;
        Ok(JobHandle::new(
            id,
            "local",
            if code.is_some() {
                JobState::Ended
            } else {
                JobState::Running
            },
            code.map(|c| {
                if c == 0 {
                    EndedReason::Completed
                } else {
                    EndedReason::Crashed
                }
            }),
        ))
    }

    async fn end(&self, id: &str, _reason: EndedReason) -> Result<(), OneError> {
        self.with(|jobs| {
            if let Some(job) = jobs.remove(id) {
                job.cancel.cancel();
            }
        });
        Ok(())
    }
}

/// The plugin.
#[derive(Default)]
pub struct LocalRunnerPlugin {
    runner: OnceLock<Local>,
}

impl LocalRunnerPlugin {
    /// A fresh plugin.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }
}

#[async_trait]
impl Plugin for LocalRunnerPlugin {
    fn manifest(&self) -> &'static PluginManifest {
        &MANIFEST
    }

    fn configure(&self, config: &Value) -> PluginResult<()> {
        if config.is_null() {
            return Ok(());
        }
        let s: Settings = serde_json::from_value(config.clone())
            .map_err(|e| PluginError::config(MANIFEST.id, e))?;
        match s.mode.as_deref() {
            None | Some("in-process" | "process") => Ok(()),
            Some(other) => Err(PluginError::config(
                MANIFEST.id,
                format!("unknown mode `{other}`"),
            )),
        }
    }

    async fn init(&self, cx: &PluginContext) -> PluginResult<()> {
        let s: Settings = if cx.config().is_null() {
            Settings::default()
        } else {
            serde_json::from_value(cx.config().clone())
                .map_err(|e| PluginError::config(MANIFEST.id, e))?
        };
        // The installation's own rule of "this machine": a user name in front
        // of the host is not loopback, so `http://localhost:80@evil.example.com` leaves
        // runner-local off by default.
        let loopback = cx
            .resources()
            .get::<ever_one_http_api::PublicUrl>()
            .as_ref()
            .is_some_and(ever_one_http_api::PublicUrl::is_loopback);
        if !s.enabled.unwrap_or(loopback) {
            tracing::info!(
                "runner-local: off (jobs would run as the server's own user); set \
                 `runner-local.enabled` to offer it"
            );
            return Ok(());
        }
        let runner = Local {
            mode: match s.mode.as_deref() {
                Some("process") => Mode::Process,
                Some(_) => Mode::InProcess,
                None if loopback => Mode::InProcess,
                None => Mode::Process,
            },
            binary: s.binary.unwrap_or_else(|| {
                std::env::current_exe()
                    .map_or_else(|_| "ever-one".into(), |p| p.to_string_lossy().into_owned())
            }),
            jobs: Arc::new(Mutex::new(HashMap::new())),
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
    use ever_one_http_api::PublicUrl;
    use ever_one_plugin_api::{Plugin as _, PluginContext, Resources};
    use ever_one_runner_api::Runners;
    use serde_json::Value;

    #[test]
    fn what_a_child_inherits_is_declared() {
        assert!(
            super::PASS_ENV
                .iter()
                .all(|n| super::MANIFEST.env.contains(n))
        );
    }

    /// With no setting, runner-local is on (jobs run as the server's own
    /// user) on a loopback installation only, by `PublicUrl::is_loopback`. A user name in front
    /// of the host is not loopback: `http://localhost:80@evil.example.com` is
    /// `evil.example.com`, and `http://admin@localhost` names a user, so runner-local stays off.
    /// Control: `localhost`, `127.0.0.1` with a path, another loopback address and a
    /// `.localhost` name turn it on.
    #[tokio::test]
    async fn runner_local_is_on_by_default_on_loopback_installations_only() {
        for (public_url, on) in [
            ("http://localhost:80@evil.example.com", false),
            ("http://admin@localhost", false),
            ("https://one.example.com", false),
            ("http://localhost.evil.example.com", false),
            ("http://localhost:8970", true),
            ("http://127.0.0.1:8970/", true),
            ("http://127.0.0.2:8970", true),
            ("http://one.localhost:8970", true),
        ] {
            let runners = Runners::new();
            let resources = Resources::new()
                .with(PublicUrl(public_url.into()))
                .with(runners.clone());
            let cx = PluginContext::with_resources(super::MANIFEST.id, Value::Null, resources);
            let started = super::LocalRunnerPlugin::new().init(&cx).await;
            assert!(started.is_ok(), "{public_url}: {started:?}");
            assert_eq!(runners.get("local").is_some(), on, "{public_url}");
        }
    }
}
