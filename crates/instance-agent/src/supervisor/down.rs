//! Down frames (IA §7.1): handled idempotently by frame `id` (kept 7 days) and acked once what they
//! caused is committed.

use std::time::Duration;

use ever_one_instance_proto::link::{
    ActionResult, Body, ConfigUpdate, Frame, InstanceCommand, TaskAssign, TaskCancel, TaskMessage,
};
use ever_one_instance_proto::routes::{InstanceState, MeterReason};
use serde_json::{Value, json};
use time::OffsetDateTime;
use tokio::time::Instant;

use super::{Next, Paused, Supervisor, priority};
use crate::adapters::{MessageDelivery, RunMessage, StopMode, Untrusted};
use crate::link::LinkEvent;
use crate::policy::{GateContext, sanitize_gate};
use crate::store::{Store, TaskRow};

impl Supervisor {
    pub(super) async fn on_link(&mut self, event: LinkEvent) -> anyhow::Result<()> {
        match event {
            LinkEvent::Connected(welcome) => {
                let offline_for = self.offline_since.take().map(|t| t.elapsed());
                if !crate::link::at_least_1_1(&welcome.instance_proto_version) {
                    self.alert(
                        "runtime.protocol_old",
                        None,
                        json!({ "controller": welcome.instance_proto_version, "required": crate::link::MIN_CONTROLLER }),
                    )
                    .await;
                }
                if let Some(d) = offline_for
                    && d >= self.dur(Duration::from_secs(300))
                {
                    self.alert("link.offline", None, json!({ "offline_s": d.as_secs() }))
                        .await;
                }
                self.offline_handled = false;
                if let Some(durations) = self.ready_pending.take() {
                    self.send_ready(durations).await?;
                }
                self.check_clock().await;
                self.send_health();
                self.schedule().await?;
            }
            LinkEvent::Disconnected => {
                self.offline_since.get_or_insert_with(Instant::now);
            }
            LinkEvent::Down(frame, raw) => self.on_down(*frame, *raw).await?,
        }
        Ok(())
    }

    async fn on_down(&mut self, frame: Frame, raw: Value) -> anyhow::Result<()> {
        if self.d.store.handled(&frame.id).await? {
            self.ack(&frame.id);
            return Ok(());
        }
        let id = frame.id.clone();
        match frame.body {
            Body::TaskAssign(a) => self.on_assign(&id, *a).await?,
            Body::TaskMessage(m) => self.on_message(&id, m).await?,
            Body::TaskCancel(c) => self.on_cancel(&id, c).await?,
            Body::ActionResult(r) => self.on_action_result(&id, r).await?,
            Body::InstanceCommand(c) => return self.on_command(&id, c).await,
            Body::ConfigUpdate(u) => self.on_config_update(&id, *u, &raw["payload"]).await?,
            other => {
                tracing::warn!(kind = other.kind(), "link: an unexpected down frame");
                self.mark_handled(&id).await?;
            }
        }
        self.ack(&id);
        Ok(())
    }

    async fn on_assign(&mut self, id: &str, assign: TaskAssign) -> anyhow::Result<()> {
        if self.tasks.contains_key(&assign.task_id)
            || self.d.store.task(&assign.task_id).await?.is_some()
        {
            self.mark_handled(id).await?;
            return Ok(());
        }
        let row = TaskRow {
            task_id: assign.task_id.clone(),
            state: "new".into(),
            priority: priority(&assign.priority),
            created_at: OffsetDateTime::now_utc(),
            assign: serde_json::to_string(&assign)?,
            run_id: None,
            session_ref: None,
            attempts: 0,
            working_ms: 0,
            reason: String::new(),
            fingerprint: String::new(),
            fingerprint_count: 0,
            resumed: false,
        };
        let task_id = assign.task_id.clone();
        let channel = assign.source.kind.clone();
        let live = self.new_live(assign);
        self.live.insert(task_id.clone(), live);
        self.tasks.insert(task_id.clone(), row);
        self.diary.on_message(&channel, true);
        self.transition(&task_id, "queued", "assigned", None, Some(id), false)
            .await?;
        self.schedule().await
    }

    async fn on_message(&mut self, id: &str, m: TaskMessage) -> anyhow::Result<()> {
        let state = self.tasks.get(&m.task_id).map(|t| t.state.clone());
        let channel = self.task_channel_of(&m.task_id);
        self.diary.on_message(&channel, true);
        let message = if m.actor.kind == "operator" {
            RunMessage::Operator {
                author: m.actor.display.clone(),
                text: m.text.clone(),
                kind: "answer".into(),
            }
        } else {
            RunMessage::Client {
                thread_id: m.thread_id.clone(),
                author: m.actor.display.clone(),
                text: Untrusted::new(m.text.clone()),
            }
        };
        match state.as_deref() {
            // The answer the task waits for: resume it (once its previous run is gone).
            Some("waiting_client") => {
                self.queue_message(&m.task_id, message.render(), Some(id))
                    .await?;
                if self.can_work()
                    && self
                        .live
                        .get(&m.task_id)
                        .is_some_and(|l| l.run_id.is_none())
                {
                    self.start_run(&m.task_id, true).await?;
                }
            }
            // A live run takes it at its next turn boundary; otherwise it waits, persisted, for
            // the next start. A message never resumes a task parked for the operator (IA §7.2).
            Some(s) if !super::terminal(s) => {
                let live_run = self
                    .live
                    .get(&m.task_id)
                    .filter(|l| l.began && !l.stopping)
                    .and_then(|l| l.run_id.clone());
                let delivery = match (s, live_run, self.adapter()) {
                    ("working", Some(run_id), Some(adapter)) => {
                        adapter.send_message(&run_id, message.clone()).await.ok()
                    }
                    _ => None,
                };
                match delivery {
                    Some(MessageDelivery::Injected) => self.mark_handled(id).await?,
                    Some(MessageDelivery::QueuedForTurnBoundary) => {
                        // Written at the run's next turn: kept until a later turn starts, and
                        // queued for the resume if the run ends first (`on_exit`).
                        if let Some(l) = self.live.get_mut(&m.task_id) {
                            let turn = l.turn;
                            l.unconfirmed.push((turn, message.render()));
                        }
                        self.mark_handled(id).await?;
                    }
                    _ => {
                        self.queue_message(&m.task_id, message.render(), Some(id))
                            .await?;
                    }
                }
            }
            _ => self.mark_handled(id).await?,
        }
        Ok(())
    }

    fn task_channel_of(&self, task_id: &str) -> String {
        self.live
            .get(task_id)
            .map_or_else(|| "unknown".to_owned(), |l| l.assign.source.kind.clone())
    }

    async fn on_cancel(&mut self, id: &str, c: TaskCancel) -> anyhow::Result<()> {
        if !self
            .transition(&c.task_id, "cancelled", &c.reason, None, Some(id), true)
            .await?
        {
            self.mark_handled(id).await?;
        }
        self.schedule().await
    }

    async fn on_action_result(&mut self, id: &str, r: ActionResult) -> anyhow::Result<()> {
        let mut tx = self.d.store.begin().await?;
        Store::action_put(&mut tx, &r.action_id, &r.task_id, "", &r.status).await?;
        tx.commit().await?;
        let state = self.tasks.get(&r.task_id).map(|t| t.state.clone());
        let message = RunMessage::ActionResult {
            action_id: r.action_id.clone(),
            status: r.status.clone(),
            note: r.note.clone(),
        };
        let grace = self.dur(Duration::from_secs(self.d.config.policy.stop_grace_secs));
        match state.as_deref() {
            // `review` first: a run still winding down after `task_done` never swallows the result.
            Some("review") => match r.status.as_str() {
                "rejected" | "edited" => {
                    let feedback = RunMessage::Operator {
                        author: "approver".into(),
                        text: format!(
                            "{}\n{}",
                            message.render(),
                            r.note
                                .clone()
                                .map(|n| Untrusted::new(n).wrap("approver"))
                                .unwrap_or_default()
                        ),
                        kind: "feedback".into(),
                    };
                    self.queue_message(&r.task_id, feedback.render(), Some(id))
                        .await?;
                    let has_run = self
                        .live
                        .get(&r.task_id)
                        .is_some_and(|l| l.run_id.is_some());
                    if has_run {
                        self.stop_run(
                            &r.task_id,
                            StopMode::AtTurnBoundary { grace },
                            Some(Next::Resume(Vec::new())),
                        );
                    } else if self.can_work() {
                        self.start_run(&r.task_id, true).await?;
                    }
                }
                _ => {
                    let pending = self.d.store.pending_actions(&r.task_id).await?;
                    if pending.is_empty()
                        && self
                            .transition(&r.task_id, "done", "approved", None, Some(id), false)
                            .await?
                    {
                        return Ok(());
                    }
                    self.mark_handled(id).await?;
                }
            },
            Some("working") => {
                let live_run = self
                    .live
                    .get(&r.task_id)
                    .filter(|l| l.began && !l.stopping)
                    .and_then(|l| l.run_id.clone());
                let delivered = match (live_run, self.adapter()) {
                    (Some(run_id), Some(adapter)) => matches!(
                        adapter.send_message(&run_id, message.clone()).await,
                        Ok(MessageDelivery::Injected | MessageDelivery::QueuedForTurnBoundary)
                    ),
                    _ => false,
                };
                if delivered {
                    self.mark_handled(id).await?;
                } else {
                    self.queue_message(&r.task_id, message.render(), Some(id))
                        .await?;
                }
            }
            Some(s) if !super::terminal(s) => {
                self.queue_message(&r.task_id, message.render(), Some(id))
                    .await?;
            }
            _ => self.mark_handled(id).await?,
        }
        Ok(())
    }

    /// `instance.command` (IA §7.1). Returns after acking, or (pause) leaves the ack to the drain.
    #[allow(clippy::too_many_lines, reason = "one arm per command")]
    async fn on_command(&mut self, id: &str, c: InstanceCommand) -> anyhow::Result<()> {
        let task = c.args["task_id"].as_str().map(str::to_owned);
        let grace = self.dur(Duration::from_secs(self.d.config.policy.stop_grace_secs));
        match c.command.as_str() {
            "pause" => {
                if let Some(paused) = self.paused.as_mut()
                    && !paused.ack_ids.is_empty()
                {
                    // A redelivered pause while the drain runs is acked with it.
                    paused.ack_ids.push(id.to_owned());
                    return Ok(());
                }
                if self.paused.is_none() {
                    let reason = match (c.args["reason"].as_str(), c.issued_by.as_str()) {
                        (Some("billing" | "suspend"), _) => MeterReason::BillingSuspend,
                        (_, by) if by.starts_with("client") => MeterReason::ClientPause,
                        _ => MeterReason::OperatorPause,
                    };
                    let target = if reason == MeterReason::BillingSuspend {
                        InstanceState::Suspended
                    } else {
                        InstanceState::Paused
                    };
                    // The pause event goes out before the drain completes (IA §9.2 rule 4).
                    let event = self
                        .meter
                        .state_change(target, reason, self.working_task(), None);
                    let mut tx = self.d.store.begin().await?;
                    Store::spool_push(&mut tx, &event).await?;
                    tx.commit().await?;
                    self.d.meter_wake.notify_one();
                    self.diary.on_state(OffsetDateTime::now_utc(), target);
                    self.paused = Some(Paused {
                        ack_ids: vec![id.to_owned()],
                    });
                    let running: Vec<String> = self
                        .live
                        .iter()
                        .filter(|(_, l)| l.run_id.is_some())
                        .map(|(t, _)| t.clone())
                        .collect();
                    for task_id in running {
                        let working = self
                            .tasks
                            .get(&task_id)
                            .is_some_and(|t| t.state == "working");
                        let next = working.then(|| Next::Resume(Vec::new()));
                        self.stop_run(&task_id, StopMode::AtTurnBoundary { grace }, next);
                    }
                    self.update_hello();
                    self.check_drained().await;
                    return Ok(());
                }
            }
            "resume" => {
                if let Some(paused) = self.paused.take() {
                    // A pause whose drain had not finished is acked now, or the controller would
                    // redeliver it.
                    for pause_id in paused.ack_ids {
                        self.mark_handled(&pause_id).await?;
                        self.ack(&pause_id);
                    }
                    let state = self.derived();
                    let event = self.meter.state_change(
                        state,
                        MeterReason::TaskResumed,
                        self.working_task(),
                        None,
                    );
                    let mut tx = self.d.store.begin().await?;
                    Store::spool_push(&mut tx, &event).await?;
                    tx.commit().await?;
                    self.d.meter_wake.notify_one();
                    self.diary.on_state(OffsetDateTime::now_utc(), state);
                    for (task_id, row) in &self.tasks {
                        if let Some(l) = self.live.get_mut(task_id)
                            && l.run_id.is_none()
                            && (row.state == "working"
                                || (row.state == "waiting_client"
                                    && !l.pending_messages.is_empty()))
                        {
                            l.retry_at = Some(Instant::now());
                        }
                    }
                    self.update_hello();
                }
                self.draining = false;
            }
            "drain" => self.draining = true,
            "restart_task" => {
                if let Some(t) = &task {
                    self.stop_run(t, StopMode::AtTurnBoundary { grace }, Some(Next::Fresh));
                }
            }
            "resume_task" => {
                if let Some(t) = &task {
                    if c.args["budget_override"].as_bool() == Some(true) {
                        self.d.relay.set_downgrade(false);
                        self.d.relay.clear_exhausted();
                    }
                    if let Some(note) = c.args["note"].as_str() {
                        let text = RunMessage::Operator {
                            author: c.issued_by.clone(),
                            text: note.to_owned(),
                            kind: "instruction".into(),
                        }
                        .render();
                        self.queue_message(t, text, None).await?;
                    }
                    let state = self
                        .tasks
                        .get(t)
                        .map(|r| r.state.clone())
                        .unwrap_or_default();
                    let idle = self.live.get(t).is_some_and(|l| l.run_id.is_none());
                    if matches!(
                        state.as_str(),
                        "waiting_operator" | "waiting_client" | "review"
                    ) && self.can_work()
                        && idle
                    {
                        self.start_run(t, true).await?;
                    }
                }
            }
            "complete_task" => {
                if let Some(t) = &task {
                    self.transition(t, "done", "complete_task", None, None, true)
                        .await?;
                }
            }
            "fail_task" => {
                if let Some(t) = &task {
                    self.transition(t, "failed", "fail_task", None, None, true)
                        .await?;
                }
            }
            "rotate" => {
                let nonce = c.args["nonce"]
                    .as_str()
                    .or_else(|| c.args["rotate_nonce"].as_str())
                    .map(str::to_owned);
                if let Some(rotate) = &self.d.hooks.rotate {
                    let _ = rotate.send(nonce).await;
                }
                if let Some(relogin) = &self.d.hooks.bao_relogin {
                    relogin.notify_one();
                }
                if let Some(leases) = &self.d.leases {
                    leases.clear();
                }
            }
            "log_level" => {
                if let (Some(level), Some(set)) =
                    (c.args["level"].as_str(), &self.d.hooks.log_level)
                {
                    set(level);
                }
            }
            "upgrade_release" => {
                let slug = c.args["agent_slug"].as_str().unwrap_or_default();
                let version = c.args["version"].as_str().unwrap_or_default();
                if !crate::release::safe_label_part(slug)
                    || !crate::release::safe_label_part(version)
                {
                    self.alert(
                        "release.install_failed",
                        None,
                        json!({ "error": "an unsafe release slug or version" }),
                    )
                    .await;
                    self.mark_handled(id).await?;
                    self.ack(id);
                    return Ok(());
                }
                let pin = crate::config::ReleaseConfig {
                    agent_slug: c.args["agent_slug"].as_str().unwrap_or_default().to_owned(),
                    version: c.args["version"].as_str().unwrap_or_default().to_owned(),
                    runtime: c.args["runtime"].as_str().unwrap_or_default().to_owned(),
                    bundle_url: c.args["bundle_url"].as_str().unwrap_or_default().to_owned(),
                    sha256: c.args["bundle_sha256"]
                        .as_str()
                        .or_else(|| c.args["sha256"].as_str())
                        .unwrap_or_default()
                        .to_owned(),
                    signature: c.args["signature"].as_str().unwrap_or_default().to_owned(),
                    registry_key: String::new(),
                };
                self.pending_upgrade = Some(pin);
            }
            "export_workspace" | "restore_workspace" => self.on_workspace_command(id, &c).await?,
            "upgrade_agent" | "collect_diagnostics" | "screenshot" => {
                self.alert(
                    "command.unsupported",
                    None,
                    json!({ "command": c.command, "reason": "not in this runtime version" }),
                )
                .await;
            }
            other => tracing::warn!(command = other, "an unknown command"),
        }
        self.mark_handled(id).await?;
        self.ack(id);
        self.schedule().await
    }

    /// `config.update` (decision 11a): verified over the raw payload, then applied by part.
    pub(super) async fn on_config_update(
        &mut self,
        id: &str,
        u: ConfigUpdate,
        raw: &Value,
    ) -> anyhow::Result<()> {
        let verified = match (&self.d.enroll_key, raw["signature"].as_str()) {
            (Some(key), Some(signature)) => {
                let mut unsigned = raw.clone();
                if let Some(o) = unsigned.as_object_mut() {
                    o.remove("signature");
                }
                crate::enroll::verify_signature(key, &unsigned, signature)
            }
            _ => false,
        };
        if verified && u.config_version < self.config_version {
            tracing::warn!(
                version = u.config_version,
                applied = self.config_version,
                "config.update: an older version is ignored"
            );
            self.mark_handled(id).await?;
            return Ok(());
        }
        if !verified {
            self.alert(
                "policy.config_invalid",
                None,
                json!({ "config_version": u.config_version, "reason": "unsigned or badly signed config.update" }),
            )
            .await;
            self.mark_handled(id).await?;
            return Ok(());
        }
        self.apply_config(&u).await;
        self.config_version = u.config_version;
        let mut tx = self.d.store.begin().await?;
        Store::set_kv(&mut tx, "config_update", &raw.to_string()).await?;
        Store::mark_handled(&mut tx, id).await?;
        tx.commit().await?;
        self.schedule().await
    }

    async fn apply_config(&mut self, u: &ConfigUpdate) {
        // Revocations apply at once.
        let revoked = self.flags.openclaw_allowed && !u.runtime_flags.openclaw_allowed;
        self.flags = u.runtime_flags;
        if revoked && self.d.runtime == ever_one_instance_proto::routes::RuntimeKind::Openclaw {
            let working: Vec<String> = self
                .tasks
                .values()
                .filter(|t| t.state == "working")
                .map(|t| t.task_id.clone())
                .collect();
            for task_id in working {
                let _ = self
                    .park_for_operator(&task_id, "runtime_revoked", None)
                    .await;
            }
            self.stop_briefing_runs();
        }
        self.d.relay.set_config_models(u.allowed_models.clone());
        // `managed`, `gate_mode` and `[gate]`: the next task boundary (each task keeps the gate it
        // started with).
        let (gate, dropped) = sanitize_gate(u.gate.clone());
        if !dropped.is_empty() {
            self.alert(
                "policy.config_invalid",
                None,
                json!({ "ignored_trusted_action_kinds": dropped }),
            )
            .await;
        }
        self.gate = GateContext {
            managed: u.managed,
            gate_mode: u.gate_mode.clone(),
            gate,
        };
    }

    /// Re-applies the last verified `config.update` after a restart.
    pub(super) async fn restore_config_update(&mut self) {
        let Ok(Some(text)) = self.d.store.kv("config_update").await else {
            return;
        };
        if let Ok(u) = serde_json::from_str::<ConfigUpdate>(&text) {
            self.apply_config(&u).await;
            self.config_version = u.config_version;
        }
    }
}
