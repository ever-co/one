//! Operator sessions in the supervisor (IA §12; spec 016 decision 29): `attach.sock` requests
//! (attach, detach, release, watch), the `session.event` frames, the take-over state change, the
//! automated-instance refusal (unless the signed `attach_override`), recordings uploaded on detach
//! (off the loop) or when their run ends.

use std::time::Duration;

use ever_one_instance_proto::link::{Body, SessionEvent};
use serde_json::{Value, json};
use time::OffsetDateTime;
use tokio::sync::mpsc;
use tokio::time::Instant;

use super::{Input, Supervisor, terminal};
use crate::adapters::{AttachMode, RunMessage, StopMode};
use crate::sessions::{AttachGrant, SessionRequest, session_name};

/// Who is asking on `attach.sock`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PeerKind {
    /// `ever-agent` (an operator through the sudo rule, or the session broker).
    Operator,
    /// `ever-ops` (break-glass, always allowed and recorded).
    BreakGlass,
    /// A harness uid (`agent`, `eval`): may only `watch` (window 0, and window 2 of a take-over).
    Harness,
}

/// An attached session.
#[derive(Debug, Clone)]
pub(super) struct OpenSession {
    run_id: String,
    task_id: String,
    started: Instant,
    /// The helper's recording (`<base>.out`, `<base>.timing`).
    recording: Option<std::path::PathBuf>,
}

/// The user who owns `path` (the tmux server's socket), when there is one.
fn owner_name(path: &std::path::Path) -> Option<String> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt as _;
        let uid = std::fs::metadata(path).ok()?.uid();
        nix::unistd::User::from_uid(nix::unistd::Uid::from_raw(uid))
            .ok()
            .flatten()
            .map(|u| u.name)
    }
    #[cfg(not(unix))]
    {
        let _ = path;
        None
    }
}

/// This process's user (the recordings' owner).
fn own_name() -> Option<String> {
    #[cfg(unix)]
    {
        nix::unistd::User::from_uid(nix::unistd::getuid())
            .ok()
            .flatten()
            .map(|u| u.name)
    }
    #[cfg(not(unix))]
    {
        None
    }
}

fn mode_name(mode: AttachMode) -> &'static str {
    match mode {
        AttachMode::View => "view",
        AttachMode::Drive => "drive",
        AttachMode::Takeover => "takeover",
    }
}

impl Supervisor {
    pub(super) async fn session_event(&mut self, event: SessionEvent) {
        if let Err(error) = self.durable(Body::SessionEvent(event)).await {
            tracing::error!(error = %format!("{error:#}"), "session.event");
        }
    }

    pub(super) async fn on_session(
        &mut self,
        request: SessionRequest,
        peer: PeerKind,
    ) -> Result<Value, String> {
        if peer == PeerKind::Harness && !matches!(request, SessionRequest::Watch { .. }) {
            return Err("peer_refused: a harness cannot attach".into());
        }
        match request {
            SessionRequest::Attach {
                run_id,
                mode,
                operator,
                via,
            } => self.attach(run_id, mode, operator, via, peer).await,
            SessionRequest::Detached { session_id } => {
                self.detached(&session_id);
                Ok(json!({ "ok": true }))
            }
            SessionRequest::Release {
                run_id,
                note,
                operator,
            } => self.release(&run_id, note, operator, peer).await,
            SessionRequest::Watch { .. } => Err("watch streams over its own connection".into()),
        }
    }

    /// An automated instance has no operator: refused unless the controller's signed incident
    /// override is on; break-glass is always allowed (and recorded).
    async fn refuse_unmanaged(&mut self, run_id: &str, peer: PeerKind) -> Result<(), String> {
        if !self.gate.managed && !self.flags.attach_override && peer != PeerKind::BreakGlass {
            self.session_event(SessionEvent::Refused {
                run_id: run_id.to_owned(),
                reason: "unmanaged".into(),
                ts: OffsetDateTime::now_utc(),
            })
            .await;
            return Err("refused: this instance is automated (no operator attach without the incident override)".into());
        }
        Ok(())
    }

    #[allow(clippy::too_many_lines, reason = "the three modes, in order")]
    async fn attach(
        &mut self,
        run_id: String,
        mode: AttachMode,
        operator: String,
        via: String,
        peer: PeerKind,
    ) -> Result<Value, String> {
        let Some(task_id) = self.task_of_run_or_taken(&run_id) else {
            return Err("run_unknown".into());
        };
        self.refuse_unmanaged(&run_id, peer).await?;
        // A run an operator took over is attached again where its interactive harness is.
        let taken = self.taken_over.contains_key(&run_id);
        let Some(sessions) = self.d.sessions.clone() else {
            return Err("sessions are not available on this machine".into());
        };
        let session_id = format!("ses_{}", ulid::Ulid::new());
        let name = session_name(&run_id);
        let workdir = self
            .live
            .get(&task_id)
            .and_then(|l| l.workdir.clone())
            .unwrap_or_else(|| self.d.config.paths.tasks.clone());
        // The run's start opens its session in the background: make sure it is there.
        sessions
            .open_run(&run_id, &workdir)
            .await
            .map_err(|e| format!("the run's tmux session: {e:#}"))?;
        let target = if taken {
            format!("{name}:2")
        } else if mode == AttachMode::Takeover {
            // The run stops at its turn boundary keeping its session; the interactive harness
            // opens on window 2 once it has exited; the task waits for the operator (not billed).
            let attach = match self.adapter() {
                Some(adapter) => adapter
                    .attach_session(&run_id, AttachMode::Takeover)
                    .await
                    .ok(),
                None => None,
            };
            let Some((cmd, env)) = attach.and_then(|a| a.takeover_cmd.map(|c| (c, a.takeover_env)))
            else {
                return Err(
                    "this runtime has no interactive take-over (view or drive instead)".into(),
                );
            };
            let state = self
                .tasks
                .get(&task_id)
                .map(|t| t.state.clone())
                .unwrap_or_default();
            let moved = self
                .transition(
                    &task_id,
                    "waiting_operator",
                    "operator_takeover",
                    None,
                    None,
                    false,
                )
                .await
                .map_err(|e| e.to_string())?;
            if !moved {
                return Err(format!(
                    "the task is {state}: a take-over needs a working task"
                ));
            }
            self.taken_over.insert(run_id.clone(), task_id.clone());
            let grace = self.dur(Duration::from_secs(self.d.config.policy.stop_grace_secs));
            self.stop_run(&task_id, StopMode::AtTurnBoundary { grace }, None);
            sessions
                .takeover_window(&run_id, &workdir, &cmd, &env)
                .await
                .map_err(|e| format!("{e:#}"))?
        } else {
            format!("{name}:1")
        };
        let recording = if self.d.config.sessions.record {
            match sessions.new_recording(&session_id) {
                Ok(base) => Some(base),
                Err(error) => {
                    tracing::warn!(%error, "sessions: the recording files");
                    None
                }
            }
        } else {
            None
        };
        self.open_sessions.insert(
            session_id.clone(),
            OpenSession {
                run_id: run_id.clone(),
                task_id,
                started: Instant::now(),
                recording: recording.clone(),
            },
        );
        let operator = if peer == PeerKind::BreakGlass {
            format!("ever-ops:{operator}")
        } else {
            operator
        };
        self.session_event(SessionEvent::Attached {
            session_id: session_id.clone(),
            operator,
            via,
            mode: mode_name(mode).to_owned(),
            run_id,
            ts: OffsetDateTime::now_utc(),
        })
        .await;
        let grant = AttachGrant {
            session_id,
            tmux_socket: sessions.socket.clone(),
            target,
            read_only: mode == AttachMode::View,
            recording,
            tmux_as: owner_name(&sessions.socket),
            record_as: own_name(),
        };
        serde_json::to_value(grant).map_err(|e| e.to_string())
    }

    /// A session ended: its recording is redacted and uploaded off the loop, and its `detached`
    /// frame follows (`Input::SessionRecorded`).
    pub(super) fn detached(&mut self, session_id: &str) {
        let Some(open) = self.open_sessions.remove(session_id) else {
            return;
        };
        let duration_s = open.started.elapsed().as_secs();
        let uploader = self.d.uploader.clone();
        let tx = self.tx.clone();
        let session_id = session_id.to_owned();
        tokio::spawn(async move {
            let mut recording_key = None;
            if let (Some(base), Some(uploader)) = (open.recording.clone(), uploader) {
                // `script` flushes as it writes; a session closed with its run gets a moment.
                tokio::time::sleep(Duration::from_millis(300)).await;
                let packed = {
                    let base = base.clone();
                    tokio::task::spawn_blocking(move || crate::sessions::redacted_cast(&base)).await
                };
                match packed {
                    Ok(Ok(bytes)) => match uploader
                        .upload(
                            "recording",
                            "application/zstd",
                            bytes,
                            Some(open.task_id.clone()),
                        )
                        .await
                    {
                        Ok(key) => {
                            recording_key = Some(key);
                            let _ = std::fs::remove_file(base.with_extension("out"));
                            let _ = std::fs::remove_file(base.with_extension("timing"));
                        }
                        Err(error) => {
                            tracing::warn!(error = %format!("{error:#}"), "the session recording did not upload");
                        }
                    },
                    Ok(Err(error)) => {
                        tracing::warn!(%error, "the session recording is unreadable");
                    }
                    Err(error) => tracing::warn!(%error, "the session recording"),
                }
            }
            let _ = tx
                .send(Input::SessionRecorded {
                    session_id,
                    duration_s,
                    recording_key,
                })
                .await;
        });
    }

    /// The sessions on a run that ended (a dropped helper never says `detached`).
    pub(super) fn finalize_sessions(&mut self, run_id: &str) {
        let ids: Vec<String> = self
            .open_sessions
            .iter()
            .filter(|(_, s)| s.run_id == run_id)
            .map(|(id, _)| id.clone())
            .collect();
        for id in ids {
            self.detached(&id);
        }
    }

    /// `attach --release`: the operator hands the task back with an instruction (only an
    /// authenticated attach can send one).
    async fn release(
        &mut self,
        run_id: &str,
        note: Option<String>,
        operator: String,
        peer: PeerKind,
    ) -> Result<Value, String> {
        let task_id = self
            .run_index
            .get(run_id)
            .cloned()
            .or_else(|| self.task_of_run(run_id))
            .or_else(|| self.taken_over.get(run_id).cloned())
            .ok_or("run_unknown")?;
        self.refuse_unmanaged(run_id, peer).await?;
        // The taken-over run must have exited first (window 2 starts once it has): its bindings
        // go with the release, and an exit that found none would never be seen.
        let stopping = self
            .live
            .get(&task_id)
            .and_then(|l| l.run_id.as_deref())
            .is_some_and(|live| self.taken_over.contains_key(live));
        if stopping {
            return Err(
                "the run is still stopping at its turn boundary: release once window 2 shows the interactive harness"
                    .into(),
            );
        }
        let state = self
            .tasks
            .get(&task_id)
            .map(|t| t.state.clone())
            .unwrap_or_default();
        if terminal(&state) {
            return Err(format!("the task is {state}"));
        }
        if let Some(note) = note {
            let text = RunMessage::Operator {
                author: operator,
                text: note,
                kind: "instruction".into(),
            }
            .render();
            self.queue_message(&task_id, text, None)
                .await
                .map_err(|e| e.to_string())?;
        }
        // The operator is done with the taken-over run: its session (and the interactive harness
        // in it) is gone before a new run resumes the same session ref.
        let taken: Vec<String> = self
            .taken_over
            .iter()
            .filter(|(_, t)| **t == task_id)
            .map(|(r, _)| r.clone())
            .collect();
        if let Some(sessions) = self.d.sessions.clone() {
            for run in &taken {
                sessions.close_run(run).await;
            }
        }
        self.close_taken_over(|task| task == task_id);
        let idle = self.live.get(&task_id).is_some_and(|l| l.run_id.is_none());
        if idle && self.can_work() {
            self.start_run(&task_id, true)
                .await
                .map_err(|e| e.to_string())?;
        } else if let Some(l) = self.live.get_mut(&task_id) {
            l.retry_at = Some(Instant::now());
        }
        Ok(json!({ "ok": true, "task_id": task_id }))
    }

    /// Forgets the taken-over runs of the matching tasks: their relay route, their sockets'
    /// binding, their sessions (recordings uploaded) and their tmux session.
    pub(super) fn close_taken_over(&mut self, mut of: impl FnMut(&str) -> bool) {
        let runs: Vec<String> = self
            .taken_over
            .iter()
            .filter(|(_, task_id)| of(task_id))
            .map(|(run_id, _)| run_id.clone())
            .collect();
        for run_id in runs {
            self.taken_over.remove(&run_id);
            self.d.relay.close_run(&run_id);
            self.d.runs.close(&run_id);
            self.run_index.remove(&run_id);
            self.finalize_sessions(&run_id);
            self.close_session(&run_id);
        }
    }

    /// `watch <run>`: every event of the run as one JSON line, until the run ends. A run that
    /// is not running (it ended, or was taken over) has nothing to stream.
    pub(super) fn add_watcher(
        &mut self,
        run_id: &str,
        sink: mpsc::Sender<String>,
    ) -> Result<(), String> {
        let live = self
            .live
            .values()
            .any(|l| l.run_id.as_deref() == Some(run_id));
        if !live {
            return Err("run_unknown: the run is not running".into());
        }
        self.watchers
            .entry(run_id.to_owned())
            .or_default()
            .push(sink);
        Ok(())
    }

    pub(super) fn notify_watchers(&mut self, run_id: &str, event: &crate::adapters::AdapterEvent) {
        if let Some(sinks) = self.watchers.get_mut(run_id) {
            let line = serde_json::to_string(event).unwrap_or_default();
            sinks.retain(|s| s.try_send(line.clone()).is_ok() || !s.is_closed());
        }
    }
}
