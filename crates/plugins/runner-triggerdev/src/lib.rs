//! `runner-triggerdev` — jobs as Trigger.dev runs (spec 001 D4, optional).
//!
//! Triggers the task `ever-one-runner` (config `task`) with `{ env }` as the payload and the job
//! ref as the idempotency key; the Trigger task executes `ever-one runner` with exactly that
//! environment (a reference task ships in `deploy/triggerdev/`). Status maps Trigger run states (an
//! API error is an error, never an ended run); ending cancels the run (an API error is an error
//! here too, never a stopped run). Config
//! `{ "secret_key", "api", "task" }` or `ONE_TRIGGER_SECRET_KEY`, `ONE_TRIGGER_API` (default
//! `https://api.trigger.dev`). Without a key it is dormant.
//!
//! Note: the job environment carries the session's runner token and clone URL to Trigger.dev, so
//! use this runner only with a Trigger instance you trust with them (self-hosted, or cloud under
//! your own agreement).

use std::sync::{Arc, OnceLock};

use async_trait::async_trait;
use ever_one_core::OneError;
use ever_one_plugin_api::{
    Capability, Plugin, PluginContext, PluginError, PluginId, PluginManifest, PluginResult,
    Registrar, Registration,
};
use ever_one_runner_api::{EndedReason, JobHandle, JobSpec, JobState, Runner, Runners};
use serde::Deserialize;
use serde_json::{Value, json};

/// The manifest.
pub static MANIFEST: PluginManifest = PluginManifest {
    id: PluginId::new("runner-triggerdev"),
    name: "Trigger.dev runner",
    version: "0.1.0",
    description: "Runs console sessions and jobs as Trigger.dev runs.",
    capabilities: &[Capability::HttpOutbound],
    permissions: &[],
    outbound_hosts: &["api.trigger.dev"],
    env: &["ONE_TRIGGER_SECRET_KEY", "ONE_TRIGGER_API"],
    storage: &[],
};

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct Settings {
    secret_key: Option<String>,
    api: Option<String>,
    task: Option<String>,
}

/// The runner.
#[derive(Clone)]
pub struct Trigger {
    http: reqwest::Client,
    api: String,
    key: String,
    task: String,
}

fn upstream(e: impl std::fmt::Display) -> OneError {
    OneError::Upstream {
        service: "trigger.dev".into(),
        message: e.to_string(),
    }
}

/// Trigger run status → lifecycle. Readiness follows it:
/// executing, re-attempting, frozen and (v4) waiting runs are ready. Only the terminal statuses
/// end a run; anything else (queued, v4's `DEQUEUED`, a status this list does not know yet) is
/// still starting. `EXPIRED` ends a run, since an expired run never executes.
fn map_status(status: &str) -> (JobState, Option<EndedReason>) {
    match status {
        "EXECUTING" | "REATTEMPTING" | "FROZEN" | "WAITING" => (JobState::Running, None),
        "COMPLETED" => (JobState::Ended, Some(EndedReason::Completed)),
        "CANCELED" | "EXPIRED" => (JobState::Ended, Some(EndedReason::Closed)),
        "FAILED" | "CRASHED" | "SYSTEM_FAILURE" | "TIMED_OUT" | "INTERRUPTED" => {
            (JobState::Ended, Some(EndedReason::Crashed))
        }
        // QUEUED, DEQUEUED, PENDING_VERSION, DELAYED, WAITING_FOR_DEPLOY, unknown.
        _ => (JobState::Starting, None),
    }
}

/// A runs-API answer → lifecycle. An error response, or one without a run status, is an error
/// (the caller asks again later), never a run that ended.
fn read_run(
    http: reqwest::StatusCode,
    body: &Value,
) -> Result<(JobState, Option<EndedReason>), OneError> {
    if !http.is_success() {
        return Err(upstream(format!("{http}: {body}")));
    }
    body.get("status")
        .and_then(Value::as_str)
        .map(map_status)
        .ok_or_else(|| upstream("no run status in the response"))
}

/// The cancel API's answer → whether the run is stopped. Cancelling a run that has finished is a
/// success there, so any other answer (a rotated key, a run it cannot find, a rate limit) says
/// nothing stopped, and is an error.
fn read_cancel(http: reqwest::StatusCode, body: &Value) -> Result<(), OneError> {
    if http.is_success() {
        Ok(())
    } else {
        Err(upstream(format!("cancel run: {http} {body}")))
    }
}

#[async_trait]
impl Runner for Trigger {
    fn id(&self) -> &'static str {
        "triggerdev"
    }

    async fn start(&self, spec: &JobSpec) -> Result<JobHandle, OneError> {
        let response = self
            .http
            .post(format!("{}/api/v1/tasks/{}/trigger", self.api, self.task))
            .bearer_auth(&self.key)
            .header("idempotency-key", format!("{}:{}", spec.kind, spec.job_ref))
            .json(
                &json!({ "payload": { "kind": spec.kind, "ref": spec.job_ref, "env": spec.env } }),
            )
            .send()
            .await
            .map_err(upstream)?;
        let status = response.status();
        let body: Value = response.json().await.unwrap_or(Value::Null);
        if !status.is_success() {
            return Err(upstream(format!("{status}: {body}")));
        }
        let id = body
            .get("id")
            .and_then(Value::as_str)
            .ok_or_else(|| upstream("no run id in the response"))?
            .to_owned();
        // `ready: false` at start; the run is queued until Trigger executes it.
        Ok(JobHandle::new(id, "triggerdev", JobState::Starting, None))
    }

    async fn status(&self, id: &str) -> Result<JobHandle, OneError> {
        let response = self
            .http
            .get(format!("{}/api/v3/runs/{id}", self.api))
            .bearer_auth(&self.key)
            .send()
            .await
            .map_err(upstream)?;
        let http = response.status();
        let body: Value = response.json().await.unwrap_or(Value::Null);
        let (state, ended_reason) = read_run(http, &body)?;
        Ok(JobHandle::new(id, "triggerdev", state, ended_reason))
    }

    async fn end(&self, id: &str, _reason: EndedReason) -> Result<(), OneError> {
        let response = self
            .http
            .post(format!("{}/api/v2/runs/{id}/cancel", self.api))
            .bearer_auth(&self.key)
            .send()
            .await
            .map_err(upstream)?;
        let http = response.status();
        let body: Value = response.json().await.unwrap_or(Value::Null);
        read_cancel(http, &body)
    }
}

/// The plugin.
#[derive(Default)]
pub struct TriggerRunnerPlugin {
    runner: OnceLock<Trigger>,
}

impl TriggerRunnerPlugin {
    /// A fresh plugin.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }
}

#[async_trait]
impl Plugin for TriggerRunnerPlugin {
    fn manifest(&self) -> &'static PluginManifest {
        &MANIFEST
    }

    async fn init(&self, cx: &PluginContext) -> PluginResult<()> {
        let s: Settings = if cx.config().is_null() {
            Settings::default()
        } else {
            serde_json::from_value(cx.config().clone())
                .map_err(|e| PluginError::config(MANIFEST.id, e))?
        };
        let Some(key) = s
            .secret_key
            .or_else(|| {
                ever_one_plugin_api::env::var(&crate::MANIFEST, "ONE_TRIGGER_SECRET_KEY").ok()
            })
            .filter(|k| !k.is_empty())
        else {
            tracing::info!("runner-triggerdev: no secret key; dormant");
            return Ok(());
        };
        let api = s
            .api
            .or_else(|| ever_one_plugin_api::env::var(&crate::MANIFEST, "ONE_TRIGGER_API").ok())
            .unwrap_or_else(|| "https://api.trigger.dev".into());
        let runner = Trigger {
            // R14: only the hosts the manifest declares, and the configured endpoint.
            http: ever_one_outbound::builder(&MANIFEST, [&api])
                .timeout(std::time::Duration::from_secs(20))
                .build()
                .map_err(|e| PluginError::init(MANIFEST.id, e))?,
            api: api.trim_end_matches('/').to_owned(),
            key,
            task: s.task.unwrap_or_else(|| "ever-one-runner".into()),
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

    use ever_one_runner_api::{EndedReason, JobHandle, JobState};
    use reqwest::StatusCode;
    use serde_json::json;

    use super::{map_status, read_cancel, read_run};

    #[test]
    fn trigger_states_map_like_labs() {
        let ready = |status: &str| {
            let (state, reason) = map_status(status);
            JobHandle::new("run", "triggerdev", state, reason).ready
        };
        for status in ["EXECUTING", "REATTEMPTING", "FROZEN", "WAITING"] {
            assert!(ready(status), "{status}");
        }
        for status in [
            "QUEUED",
            "DELAYED",
            "WAITING_FOR_DEPLOY",
            "COMPLETED",
            "CRASHED",
        ] {
            assert!(!ready(status), "{status}");
        }
        // In flight (v4's DEQUEUED: out of the queue, waiting for a machine) or unknown: still
        // starting, so the never-ready probe leaves the session alone.
        for status in ["QUEUED", "DEQUEUED", "PENDING_VERSION", "SOMETHING_NEW", ""] {
            assert_eq!(map_status(status), (JobState::Starting, None), "{status}");
        }
        for status in ["FAILED", "SYSTEM_FAILURE", "TIMED_OUT"] {
            assert_eq!(
                map_status(status),
                (JobState::Ended, Some(EndedReason::Crashed)),
                "{status}"
            );
        }
        assert_eq!(map_status("EXECUTING"), (JobState::Running, None));
        assert_eq!(
            map_status("COMPLETED"),
            (JobState::Ended, Some(EndedReason::Completed))
        );
        assert_eq!(
            map_status("CANCELED"),
            (JobState::Ended, Some(EndedReason::Closed))
        );
        assert_eq!(
            map_status("CRASHED"),
            (JobState::Ended, Some(EndedReason::Crashed))
        );
    }

    #[test]
    fn run_errors_are_not_ended_runs() {
        assert_eq!(
            read_run(
                StatusCode::OK,
                &json!({ "id": "run_1", "status": "DEQUEUED" })
            )
            .unwrap(),
            (JobState::Starting, None)
        );
        assert_eq!(
            read_run(StatusCode::OK, &json!({ "status": "COMPLETED" })).unwrap(),
            (JobState::Ended, Some(EndedReason::Completed))
        );
        // A rotated key, a run the API cannot find, a rate limit: errors, asked again later.
        for (http, body) in [
            (
                StatusCode::UNAUTHORIZED,
                json!({ "error": "Invalid API key" }),
            ),
            (StatusCode::NOT_FOUND, json!({ "error": "Run not found" })),
            (StatusCode::TOO_MANY_REQUESTS, json!({ "status": 429 })),
            (StatusCode::BAD_GATEWAY, serde_json::Value::Null),
            (StatusCode::OK, json!({ "id": "run_1" })),
            (StatusCode::OK, json!({ "status": 7 })),
        ] {
            assert!(read_run(http, &body).is_err(), "{http} {body}");
        }
    }

    #[test]
    fn a_run_the_api_did_not_cancel_is_not_stopped() {
        assert!(read_cancel(StatusCode::OK, &json!({ "id": "run_1" })).is_ok());
        for http in [
            StatusCode::UNAUTHORIZED,
            StatusCode::NOT_FOUND,
            StatusCode::TOO_MANY_REQUESTS,
            StatusCode::BAD_GATEWAY,
        ] {
            assert!(
                read_cancel(http, &json!({ "error": "no" })).is_err(),
                "{http}"
            );
        }
    }
}
