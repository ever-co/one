//! The program `deployments.release_command` (spec 031 / H10 decisions 12–14): one release
//! command of a deployment, run as a one-shot process of the **new** release on the resource's
//! target.
//!
//! resolve → apply → wait → cleanup
//!
//! - **resolve** finds the release, the resource's target and the command's process.
//! - **apply** applies a workload of that one process, with the command, `restart: never`, no
//!   ports, probes, mounts or routes, under the subject instance `release-<deployment>-<name>`:
//!   beside the resource's own workload, which it never touches (no change to the H03 trait;
//!   Kubernetes maps it to a Job, H07).
//! - **wait** polls `observe` until the process has exited, or its time limit passes.
//! - **cleanup** keeps the log's last lines and destroys the one-shot workload; it also runs when
//!   the program is canceled or fails, so nothing of a command outlives its deployment.
//!
//! The outcome is `{ "exit_code": n | null, "timed_out": bool, "log_tail": [..] }`; the
//! pipeline decides what a failure means.

use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use ever_one_core::WorkspaceId;
use ever_one_deploy_api::workload::{EnvVar, Probes, RestartPolicy, Workload};
use ever_one_deploy_api::workload_target::{
    IdempotencyKey, LogQuery, Subject, TargetCx, TargetRow, WorkloadTarget,
};
use ever_one_programs::{CANCEL, Flow, Program, SignalSpec, Spec, StepCx, StepError, StepResult};
use ever_one_resources_api::deploy::ReleaseCommand;
use serde::{Deserialize, Serialize};
use serde_json::json;

use crate::rollout::{POLL, Refusal, RolloutPorts, UNREACHABLE_POLL, refusal};

/// The process name of the one-shot workload.
pub const PROCESS: &str = "command";
/// How many of its last log lines a command keeps.
pub const LOG_TAIL: u32 = 20;
/// The grace between the stop signal and the kill when a command outlives its time limit.
pub const KILL_GRACE_SECONDS: u32 = 10;

/// What a release command remembers between steps.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CommandState {
    /// The workspace.
    pub workspace: WorkspaceId,
    /// The resource.
    pub resource: String,
    /// The deployment it runs for.
    pub deployment: String,
    /// The new release, whose image and configuration it uses.
    pub release: String,
    /// The command.
    pub command: ReleaseCommand,
    /// The target, once resolved.
    #[serde(default)]
    pub target: Option<String>,
    /// The one-shot workload's subject, once resolved.
    #[serde(default)]
    pub subject: Option<Subject>,
    /// When it was applied (Unix seconds).
    #[serde(default)]
    pub started_at: Option<i64>,
    /// Its exit code, once it exited.
    #[serde(default)]
    pub exit_code: Option<i32>,
    /// Whether it outlived its time limit.
    #[serde(default)]
    pub timed_out: bool,
    /// The last lines of its log.
    #[serde(default)]
    pub log_tail: Vec<String>,
    /// Why it could not run, in words for a person.
    #[serde(default)]
    pub failure: Option<String>,
}

impl CommandState {
    /// A command of `deployment` to run with `release`.
    #[must_use]
    pub fn new(
        workspace: WorkspaceId,
        resource: &str,
        deployment: &str,
        release: &str,
        command: ReleaseCommand,
    ) -> Self {
        Self {
            workspace,
            resource: resource.to_owned(),
            deployment: deployment.to_owned(),
            release: release.to_owned(),
            command,
            target: None,
            subject: None,
            started_at: None,
            exit_code: None,
            timed_out: false,
            log_tail: Vec::new(),
            failure: None,
        }
    }

    /// The subject instance the one-shot workload runs under.
    #[must_use]
    pub fn instance(&self) -> String {
        format!(
            "release-{}-{}",
            self.deployment.to_ascii_lowercase(),
            self.command.name
        )
    }
}

/// The one-shot workload of `command` from the release's `workload`: its process (the one it
/// names, or the first) with the command, the command's variables over the process's, one
/// replica, `restart: never`, and nothing that serves or persists.
///
/// # Errors
/// The process is not in the release, or a variable is an H09 expression.
pub fn one_shot(workload: &Workload, command: &ReleaseCommand) -> Result<Workload, String> {
    let process = match &command.process {
        Some(name) => workload.processes.iter().find(|p| &p.name == name),
        None => workload.processes.first(),
    }
    .ok_or_else(|| {
        format!(
            "the release has no process `{}` for the command `{}`",
            command.process.as_deref().unwrap_or("(first)"),
            command.name
        )
    })?;
    let mut one = process.clone();
    PROCESS.clone_into(&mut one.name);
    one.command.clone_from(&command.command);
    one.args = Vec::new();
    one.ports = Vec::new();
    one.probes = Probes::default();
    one.replicas = 1;
    one.restart = RestartPolicy::Never;
    one.mounts = Vec::new();
    one.autoscale = None;
    one.termination_grace_seconds = KILL_GRACE_SECONDS;
    for (name, value) in &command.env {
        if value.contains("${{") {
            return Err(format!(
                "the command `{}` sets `{name}` from an expression; a release command's own \
                 variables are plain values (it inherits its process's, references included)",
                command.name
            ));
        }
        one.env.retain(|e| &e.name != name);
        one.env.push(EnvVar {
            name: name.clone(),
            value: Some(value.clone()),
            secret_ref: None,
            resource_ref: None,
        });
    }
    let mut out = Workload::empty();
    out.processes.push(one);
    Ok(out)
}

/// Ends the command as failed, keeping the reason.
#[allow(
    clippy::unnecessary_wraps,
    reason = "returned where a step's result is expected"
)]
fn fail(state: &mut CommandState, why: impl Into<String>) -> StepResult {
    let why = why.into();
    state.failure = Some(why.clone());
    Ok(Flow::fail(why))
}

/// The program, over the rollout's ports (a release, a resource, a target).
pub struct ReleaseCommandProgram {
    ports: Arc<dyn RolloutPorts>,
}

impl ReleaseCommandProgram {
    /// The program over `ports`.
    #[must_use]
    pub fn new(ports: Arc<dyn RolloutPorts>) -> Self {
        Self { ports }
    }

    async fn adapter(
        &self,
        state: &CommandState,
    ) -> Result<Option<(TargetRow, Arc<dyn WorkloadTarget>, Subject)>, StepError> {
        let (Some(target), Some(subject)) = (&state.target, &state.subject) else {
            return Err(StepError::permanent(
                "the command has not resolved its target",
            ));
        };
        Ok(self
            .ports
            .target(target)
            .await?
            .map(|(row, adapter)| (row, adapter, subject.clone())))
    }

    async fn resolve(&self, state: &mut CommandState) -> StepResult {
        let Some(release) = self.ports.release(state.workspace, &state.release).await? else {
            return fail(state, format!("the release `{}` is gone", state.release));
        };
        let resource = self
            .ports
            .resource(&state.resource)
            .await?
            .filter(|r| !r.deleted && r.workspace == state.workspace);
        let Some(resource) = resource else {
            return fail(state, "the resource is gone");
        };
        let Some(target) = resource.target.clone() else {
            return fail(state, "the resource is not placed");
        };
        if let Err(why) = one_shot(&release.workload, &state.command) {
            return fail(state, why);
        }
        state.subject = Some(
            Subject::new(
                resource.workspace,
                resource.project.clone(),
                resource.environment.clone(),
                resource.id.clone(),
            )
            .with_instance(state.instance()),
        );
        state.target = Some(target);
        Ok(Flow::next("apply"))
    }

    async fn apply(&self, cx: &StepCx<'_>, state: &mut CommandState) -> StepResult {
        let Some(release) = self.ports.release(state.workspace, &state.release).await? else {
            return fail(state, format!("the release `{}` is gone", state.release));
        };
        let workload = match one_shot(&release.workload, &state.command) {
            Ok(w) => w,
            Err(why) => return fail(state, why),
        };
        let Some((target, adapter, subject)) = self.adapter(state).await? else {
            return fail(state, "the target is gone");
        };
        let key = IdempotencyKey::derived(&cx.idempotency_key());
        let applied = async {
            let observed = adapter
                .observe(&TargetCx::new(), &target, &subject)
                .await
                .map_err(refusal)?;
            let plan = adapter
                .plan(&TargetCx::new(), &target, &workload, &observed)
                .await
                .map_err(refusal)?;
            // The release is named so a node fetches the command's secrets (spec 025 / H04).
            adapter
                .apply(
                    &TargetCx::new().with_release(state.release.clone()),
                    &target,
                    &plan,
                    key,
                )
                .await
                .map_err(refusal)
        }
        .await;
        match applied {
            Ok(_) => {
                state.started_at = Some(cx.now().unix_timestamp());
                Ok(Flow::next("wait"))
            }
            Err(Refusal::Wait) => Ok(Flow::sleep(cx.now(), UNREACHABLE_POLL)),
            Err(Refusal::Retry(why)) => Err(StepError::transient(why)),
            Err(Refusal::Never(why)) => fail(state, why),
        }
    }

    async fn wait(&self, cx: &StepCx<'_>, state: &mut CommandState) -> StepResult {
        let Some((target, adapter, subject)) = self.adapter(state).await? else {
            return fail(state, "the target is gone");
        };
        let now = cx.now().unix_timestamp();
        let started = state.started_at.unwrap_or(now);
        let limit = i64::from(state.command.timeout_seconds);
        match adapter.observe(&TargetCx::new(), &target, &subject).await {
            Ok(observed) => {
                let exited = observed
                    .processes
                    .iter()
                    .find(|p| p.name == PROCESS)
                    .and_then(|p| p.last_exit.clone());
                if let Some(exit) = exited {
                    state.exit_code = Some(exit.code);
                    return Ok(Flow::next("cleanup"));
                }
            }
            // An unreachable target is asked again; its time still counts.
            Err(e) => match refusal(e) {
                Refusal::Wait | Refusal::Retry(_) => {}
                Refusal::Never(why) => return fail(state, why),
            },
        }
        if now - started >= limit {
            state.timed_out = true;
            return Ok(Flow::next("cleanup"));
        }
        Ok(Flow::sleep(cx.now(), POLL))
    }

    async fn cleanup(&self, cx: &StepCx<'_>, state: &mut CommandState) -> StepResult {
        if let Ok(Some((target, adapter, subject))) = self.adapter(state).await {
            if state.log_tail.is_empty()
                && let Ok(stream) = adapter
                    .logs(
                        &TargetCx::new(),
                        &target,
                        &subject,
                        LogQuery {
                            process: Some(PROCESS.to_owned()),
                            tail: Some(LOG_TAIL),
                            ..LogQuery::default()
                        },
                    )
                    .await
                && let Ok(lines) = stream.collect().await
            {
                state.log_tail = lines.into_iter().map(|l| l.message).collect();
            }
            let key = IdempotencyKey::derived(&cx.idempotency_key());
            if let Err(e) = adapter
                .destroy(&TargetCx::new(), &target, &subject, key)
                .await
            {
                return match refusal(e) {
                    Refusal::Wait => Ok(Flow::sleep(cx.now(), UNREACHABLE_POLL)),
                    Refusal::Retry(why) | Refusal::Never(why) => Err(StepError::transient(why)),
                };
            }
        }
        // Also the end of a canceled or failed command: what it left on the target is gone.
        Flow::done(&json!({
            "failure": state.failure,
            "exit_code": state.exit_code,
            "timed_out": state.timed_out,
            "log_tail": state.log_tail,
        }))
    }
}

/// The pipeline stops a running command when it is canceled (decision 25).
const SIGNALS: &[SignalSpec] = &[SignalSpec::new(CANCEL, crate::pipeline::WRITE)];

#[async_trait]
impl Program for ReleaseCommandProgram {
    const KIND: &'static str = "deployments.release_command";
    type State = CommandState;

    fn spec(&self) -> Spec {
        Spec {
            start: "resolve",
            signals: SIGNALS,
            on_cancel: Some("cleanup"),
            on_fail: Some("cleanup"),
            hard_deadline: Some(Duration::from_hours(2)),
            ..Spec::DEFAULT
        }
    }

    async fn step(&self, cx: &mut StepCx<'_>, state: &mut CommandState) -> StepResult {
        match cx.label() {
            "resolve" => self.resolve(state).await,
            "apply" => self.apply(cx, state).await,
            "wait" => self.wait(cx, state).await,
            "cleanup" => self.cleanup(cx, state).await,
            other => Err(StepError::permanent(format!(
                "deployments.release_command has no step `{other}`"
            ))),
        }
    }
}

/// Why a command's outcome fails its deployment, or `None` when it passed.
#[must_use]
pub fn failure_of(name: &str, outcome: Option<&serde_json::Value>) -> Option<String> {
    let outcome = outcome?;
    let tail = outcome
        .get("log_tail")
        .and_then(serde_json::Value::as_array)
        .map(|lines| {
            lines
                .iter()
                .filter_map(serde_json::Value::as_str)
                .collect::<Vec<_>>()
                .join("\n")
        })
        .unwrap_or_default();
    if let Some(why) = outcome.get("failure").and_then(serde_json::Value::as_str) {
        return Some(format!(
            "release_command_failed: {name} ({why})
{tail}"
        ));
    }
    if outcome
        .get("timed_out")
        .and_then(serde_json::Value::as_bool)
        == Some(true)
    {
        return Some(format!(
            "release_command_failed: {name} (timed out)\n{tail}"
        ));
    }
    match outcome.get("exit_code").and_then(serde_json::Value::as_i64) {
        Some(0) => None,
        Some(code) => Some(format!(
            "release_command_failed: {name} (exit {code})\n{tail}"
        )),
        None => Some(format!(
            "release_command_failed: {name} (no exit code)\n{tail}"
        )),
    }
}

#[cfg(test)]
mod tests {
    use ever_one_deploy_api::workload::{RestartPolicy, Workload};
    use ever_one_resources_api::deploy::ReleaseCommand;
    use serde_json::json;

    use super::{PROCESS, failure_of, one_shot};

    fn release() -> Workload {
        serde_json::from_value(json!({ "processes": [
            { "name": "web", "image": { "registry": "r.test", "repository": "app",
              "digest": format!("sha256:{}", "a".repeat(64)) },
              "replicas": 3, "ports": [{ "name": "http", "port": 8080 }],
              "env": [{ "name": "DATABASE_URL", "value": "postgres://x" }, { "name": "MODE", "value": "web" }] },
            { "name": "worker", "image": { "registry": "r.test", "repository": "app",
              "digest": format!("sha256:{}", "b".repeat(64)) } }
        ]}))
        .unwrap()
    }

    fn command(v: serde_json::Value) -> ReleaseCommand {
        serde_json::from_value(v).unwrap()
    }

    #[test]
    fn a_command_runs_once_with_its_process_image_and_variables() {
        let w = one_shot(
            &release(),
            &command(
                json!({ "name": "migrate", "phase": "pre", "command": ["app", "migrate"],
                             "env": { "MODE": "migrate" } }),
            ),
        )
        .unwrap();
        let p = &w.processes[0];
        assert_eq!(w.processes.len(), 1);
        assert_eq!(p.name, PROCESS);
        assert_eq!(p.command, ["app", "migrate"]);
        assert_eq!((p.replicas, p.restart), (1, RestartPolicy::Never));
        assert!(p.ports.is_empty() && w.routes.is_empty());
        assert!(
            p.image.digest.starts_with("sha256:aaa"),
            "the first process's image"
        );
        let env: Vec<(&str, Option<&str>)> = p
            .env
            .iter()
            .map(|e| (e.name.as_str(), e.value.as_deref()))
            .collect();
        assert!(
            env.contains(&("DATABASE_URL", Some("postgres://x"))),
            "inherited"
        );
        assert!(env.contains(&("MODE", Some("migrate"))), "overridden");
        assert_eq!(env.iter().filter(|(n, _)| *n == "MODE").count(), 1);
    }

    #[test]
    fn a_command_names_its_process_and_refuses_expressions() {
        let w = one_shot(
            &release(),
            &command(
                json!({ "name": "seed", "phase": "post", "process": "worker",
                             "command": ["seed"] }),
            ),
        )
        .unwrap();
        assert!(w.processes[0].image.digest.starts_with("sha256:bbb"));
        assert!(
            one_shot(
                &release(),
                &command(
                    json!({ "name": "x", "phase": "pre", "process": "nope", "command": ["x"] })
                )
            )
            .is_err()
        );
        let e = one_shot(
            &release(),
            &command(json!({ "name": "x", "phase": "pre", "command": ["x"],
                             "env": { "DATABASE_URL": "${{ db.owner_url }}" } })),
        )
        .unwrap_err();
        assert!(e.contains("expression"), "{e}");
    }

    #[test]
    fn only_a_clean_exit_passes() {
        assert_eq!(failure_of("m", Some(&json!({ "exit_code": 0 }))), None);
        let e = failure_of(
            "m",
            Some(&json!({ "exit_code": 3, "log_tail": ["boom", "bye"] })),
        )
        .unwrap();
        assert!(e.starts_with("release_command_failed: m (exit 3)") && e.ends_with("boom\nbye"));
        assert!(
            failure_of("m", Some(&json!({ "exit_code": null, "timed_out": true })))
                .unwrap()
                .contains("timed out")
        );
    }
}
