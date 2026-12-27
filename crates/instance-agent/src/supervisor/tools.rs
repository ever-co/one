//! The `ever` tools (IA §6.6; spec 016 decision 28) and the pre-tool verdict, as the supervisor
//! answers them. The harness reaches them through `mcp-serve` over `mcp.sock`; the `scripted`
//! adapter through [`crate::adapters::ToolBus`].

use std::time::Duration;

use ever_one_instance_proto::link::{ActionRequest, Body, Question, TaskProgress};
use serde_json::{Value, json};
use tokio::time::Instant;

use super::Supervisor;
use crate::policy::{ToolVerdict, Verdict, classify, tool_verdict};
use crate::store::Store;

/// `report_progress` is rate-limited to one per 10 minutes per task.
const PROGRESS_EVERY: Duration = Duration::from_secs(600);

impl Supervisor {
    pub(super) async fn on_tool(
        &mut self,
        run_id: &str,
        tool: &str,
        args: Value,
    ) -> Result<Value, String> {
        let Some(task_id) = self.task_of_run_or_taken(run_id) else {
            return Err("run_unknown: this run is not live".into());
        };
        if !self.taken_over.contains_key(run_id)
            && let Err(error) = self.begin_working(&task_id, run_id).await
        {
            return Err(format!("{error:#}"));
        }
        if let Some(live) = self.live.get_mut(&task_id) {
            live.last_activity = Instant::now();
            live.last_activity_mono = self.meter.mono_ms();
        }
        let result = match tool {
            "get_task" => Ok(self.brief_context(&task_id)),
            "request_action" => self.request_action(&task_id, &args).await,
            "ask_client" => self.ask_client(&task_id, &args).await,
            "ask_operator" => self.ask_operator(&task_id, &args).await,
            "report_progress" => self.report_progress(&task_id, &args).await,
            "diary_note" => {
                let text = crate::redact::redact(args["text"].as_str().unwrap_or_default());
                self.d.link.send(Body::TaskProgress(TaskProgress {
                    task_id: task_id.clone(),
                    text: Some(format!("[diary note] {text}")),
                    files_changed: 0,
                    commits: 0,
                    turn: 0,
                }));
                Ok(json!({ "ok": true }))
            }
            "task_done" => self.task_done(&task_id, &args).await,
            "memory_write" => Err(
                "memory_write is not available yet: the client memory repository arrives with the runtime's v1. Put the note in your summary instead."
                    .into(),
            ),
            other => Err(format!("unknown tool {other}")),
        };
        result.map_err(|e| crate::redact::redact(&e))
    }

    fn task_channel(&self, task_id: &str) -> String {
        self.live
            .get(task_id)
            .map_or_else(|| "unknown".to_owned(), |l| l.assign.source.kind.clone())
    }

    /// Classifies and emits one action; returns `(status, action_id)`.
    async fn emit_action(
        &mut self,
        task_id: &str,
        kind: &str,
        target: Value,
        payload: Value,
        reason: &str,
    ) -> Result<(String, String, Verdict), String> {
        let Some(live) = self.live.get(task_id) else {
            return Err("task_unknown".into());
        };
        let gate = live.gate.clone();
        let env = target["env"].as_str().map(str::to_owned);
        let policy = self
            .d
            .release
            .as_ref()
            .map(|r| r.policy.clone())
            .unwrap_or_default();
        let verdict = classify(kind, env.as_deref(), &policy, &gate);
        let action_id = format!("act_{}", ulid::Ulid::new());
        let mode = gate.effective_mode().to_owned();
        let (status, request) = match &verdict {
            Verdict::Refused { reason: why } => {
                self.alert(
                    "policy.forbidden_attempt",
                    Some(task_id),
                    json!({ "kind": kind, "reason": why }),
                )
                .await;
                ("refused".to_owned(), None)
            }
            Verdict::Execute {
                auto_decision,
                consent_ref,
            } => (
                "executed".to_owned(),
                Some(ActionRequest {
                    action_id: action_id.clone(),
                    task_id: task_id.to_owned(),
                    kind: kind.to_owned(),
                    mode: "execute".into(),
                    approver: None,
                    managed: gate.managed,
                    gate_mode: mode.clone(),
                    auto_decision: auto_decision.map(str::to_owned),
                    waiver_ref: auto_decision
                        .filter(|d| matches!(*d, "trusted_action_kind" | "no_gate"))
                        .map(|_| gate.gate.waiver_ref.clone()),
                    consent_ref: consent_ref.clone(),
                    target,
                    payload,
                    reason: crate::redact::redact(reason),
                    policy_class: verdict.policy_class().to_owned(),
                }),
            ),
            Verdict::Approve { approver } => (
                "queued".to_owned(),
                Some(ActionRequest {
                    action_id: action_id.clone(),
                    task_id: task_id.to_owned(),
                    kind: kind.to_owned(),
                    mode: "approve".into(),
                    approver: Some((*approver).to_owned()),
                    managed: gate.managed,
                    gate_mode: mode.clone(),
                    auto_decision: None,
                    waiver_ref: None,
                    consent_ref: None,
                    target,
                    payload,
                    reason: crate::redact::redact(reason),
                    policy_class: verdict.policy_class().to_owned(),
                }),
            ),
        };
        self.diary.on_action(kind, &status);
        self.d.metrics.inc(
            "co_runtime_actions_total",
            &vec![
                ("kind", kind.to_owned()),
                ("decision", status.clone()),
                ("gate_mode", mode),
                (
                    "auto_decision",
                    request
                        .as_ref()
                        .and_then(|r| r.auto_decision.clone())
                        .unwrap_or_default(),
                ),
            ],
        );
        if let Some(request) = request {
            let mut tx = self.d.store.begin().await.map_err(|e| e.to_string())?;
            Store::action_put(&mut tx, &action_id, task_id, kind, &status)
                .await
                .map_err(|e| e.to_string())?;
            Store::outbox_push(&mut tx, &Body::ActionRequest(Box::new(request)))
                .await
                .map_err(|e| e.to_string())?;
            tx.commit().await.map_err(|e| e.to_string())?;
            self.d.link.outbox_written();
        }
        Ok((status, action_id, verdict))
    }

    async fn request_action(&mut self, task_id: &str, args: &Value) -> Result<Value, String> {
        let kind = args["kind"].as_str().ok_or("kind is required")?.to_owned();
        let reason = args["reason"].as_str().unwrap_or_default().to_owned();
        let (status, action_id, verdict) = self
            .emit_action(
                task_id,
                &kind,
                args["target"].clone(),
                args["payload"].clone(),
                &reason,
            )
            .await?;
        let mut out = json!({ "status": status, "action_id": action_id });
        if let Verdict::Refused { reason } = verdict {
            out["reason"] = Value::String(reason);
        }
        if status == "queued" {
            out["note"] = Value::String(
                "Queued for approval; the result arrives as a message. Continue with other work or finish with task_done."
                    .into(),
            );
        }
        Ok(out)
    }

    async fn ask_client(&mut self, task_id: &str, args: &Value) -> Result<Value, String> {
        let question = args["question"]
            .as_str()
            .ok_or("question is required")?
            .to_owned();
        let target = json!({ "thread_ref": args["thread_ref"].clone() });
        let (status, _, verdict) = self
            .emit_action(
                task_id,
                "message.reply",
                target,
                json!({ "text": question, "options": args["options"].clone() }),
                "ask_client",
            )
            .await?;
        if let Verdict::Refused { reason } = verdict {
            return Ok(json!({ "status": "refused", "reason": reason }));
        }
        self.durable(Body::Question(Question {
            task_id: task_id.to_owned(),
            to: "client".into(),
            text: question,
            severity: "blocking".into(),
        }))
        .await
        .map_err(|e| e.to_string())?;
        let channel = self.task_channel(task_id);
        self.diary.on_message(&channel, false);
        self.defer(task_id, "waiting_client", "ask_client");
        Ok(
            json!({ "status": "asked", "action": status, "instruction": "End your turn now; the client's answer arrives as a new message." }),
        )
    }

    async fn ask_operator(&mut self, task_id: &str, args: &Value) -> Result<Value, String> {
        let question = args["question"]
            .as_str()
            .ok_or("question is required")?
            .to_owned();
        let severity = match args["severity"].as_str() {
            Some("blocking") => "blocking",
            _ => "info",
        };
        self.durable(Body::Question(Question {
            task_id: task_id.to_owned(),
            to: "operator".into(),
            text: question,
            severity: severity.into(),
        }))
        .await
        .map_err(|e| e.to_string())?;
        if severity == "blocking" {
            self.defer(task_id, "waiting_operator", "ask_operator");
            return Ok(
                json!({ "status": "asked", "instruction": "End your turn now; the operator's answer arrives as a new message." }),
            );
        }
        Ok(json!({ "status": "asked" }))
    }

    /// A transition that waits for the end of the current turn (IA §7.2).
    fn defer(&mut self, task_id: &str, to: &str, reason: &str) {
        let grace = self.dur(Duration::from_secs(self.d.config.policy.stop_grace_secs));
        if let Some(live) = self.live.get_mut(task_id) {
            live.after_turn = Some((to.to_owned(), reason.to_owned()));
            live.after_turn_deadline = Some(Instant::now() + grace);
        }
    }

    async fn report_progress(&mut self, task_id: &str, args: &Value) -> Result<Value, String> {
        let text = args["text"].as_str().unwrap_or_default().to_owned();
        let now = Instant::now();
        let limited = self
            .live
            .get(task_id)
            .and_then(|l| l.progress_sent)
            .is_some_and(|t| now.duration_since(t) < self.dur(PROGRESS_EVERY));
        if let Some(live) = self.live.get_mut(task_id) {
            live.last_progress = now;
            live.stuck_alerted = false;
            let (files, commits, turn) = (live.files_changed, live.commits, live.turn);
            self.d.link.send(Body::TaskProgress(TaskProgress {
                task_id: task_id.to_owned(),
                text: Some(crate::redact::redact(&text)),
                files_changed: files,
                commits,
                turn,
            }));
        }
        if limited {
            return Ok(
                json!({ "status": "rate_limited", "note": "one progress message per 10 minutes reaches the client" }),
            );
        }
        if let Some(live) = self.live.get_mut(task_id) {
            live.progress_sent = Some(now);
        }
        let (status, action_id, _) = self
            .emit_action(
                task_id,
                "message.progress",
                json!({}),
                json!({ "text": text, "percent": args["percent"].clone() }),
                "report_progress",
            )
            .await?;
        if status != "refused" {
            let channel = self.task_channel(task_id);
            self.diary.on_message(&channel, false);
        }
        Ok(json!({ "status": status, "action_id": action_id }))
    }

    async fn task_done(&mut self, task_id: &str, args: &Value) -> Result<Value, String> {
        let outcome = args["outcome"].as_str().unwrap_or("completed");
        let pending = self
            .d
            .store
            .pending_actions(task_id)
            .await
            .map_err(|e| e.to_string())?;
        let (to, reason) = match outcome {
            "blocked" => ("waiting_operator", "blocked"),
            "needs_review" => ("review", "needs_review"),
            _ if !pending.is_empty() => ("review", "approval_pending"),
            _ => ("done", "completed"),
        };
        if let Some(live) = self.live.get_mut(task_id) {
            live.after_turn = None;
            live.after_turn_deadline = None;
        }
        self.transition(task_id, to, reason, None, None, false)
            .await
            .map_err(|e| e.to_string())?;
        if to != "done" {
            // The run ends its turn by itself; stop it if it lingers past the grace.
            let grace = self.dur(Duration::from_secs(self.d.config.policy.stop_grace_secs));
            if let Some(live) = self.live.get_mut(task_id) {
                live.after_turn_deadline = Some(Instant::now() + grace);
            }
        }
        Ok(json!({ "status": to, "pending_actions": pending.len() }))
    }

    pub(super) async fn on_pre_tool(
        &mut self,
        run_id: &str,
        tool: &str,
        input: &Value,
    ) -> ToolVerdict {
        let task_id = self.task_of_run_or_taken(run_id);
        if task_id.is_none() {
            return ToolVerdict::Deny("run_unknown".into());
        }
        let verdict = tool_verdict(tool, input);
        if let ToolVerdict::Deny(reason) = &verdict {
            let reason = reason.clone();
            self.alert(
                "policy.forbidden_attempt",
                task_id.as_deref(),
                json!({ "tool": tool, "reason": reason }),
            )
            .await;
        }
        verdict
    }
}
