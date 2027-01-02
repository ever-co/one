//! `export_workspace` and `restore_workspace` (spec 019 decisions 16, 19–20, 39–48): an export or a
//! restore `fetch` runs off the supervisor's loop, one at a time, and is answered by a durable
//! `command.result`. The command is marked handled in the same write that records it as in flight,
//! and the in-flight record is cleared in the same write as its answer, so a restart answers it
//! `interrupted` exactly once instead of leaving the controller waiting or answering twice. A restore
//! that was cut off also leaves a note to clean its staging directories, kept until that is done.

use ever_one_instance_proto::link::{
    Body, CommandError, CommandResult, ExportWorkspaceArgs, InstanceCommand, RestorePhase,
    RestoreWorkspaceArgs,
};
use serde_json::{Value, json};

use super::{Input, Supervisor};
use crate::store::Store;

/// The state key of the workspace command in flight.
const IN_FLIGHT: &str = "workspace_command";
/// The state key that says a restore may have left plaintext in its staging directories.
const CLEANUP: &str = "workspace_cleanup";
const RESTORE: &str = "restore_workspace";

fn error(code: &str, detail: impl Into<String>) -> CommandError {
    CommandError {
        code: code.to_owned(),
        detail: detail.into(),
    }
}

fn result_of(nonce: &str, command: &str, outcome: Result<Value, CommandError>) -> Body {
    let (result, error) = match outcome {
        Ok(result) => (Some(result), None),
        Err(e) => (None, Some(e)),
    };
    Body::CommandResult(CommandResult {
        nonce: nonce.to_owned(),
        command: command.to_owned(),
        ok: error.is_none(),
        result,
        error,
    })
}

fn to_value(answer: impl serde::Serialize) -> Result<Value, CommandError> {
    serde_json::to_value(answer).map_err(|_| error("internal", "the answer does not serialise"))
}

/// The arguments, or `bad_args` — without echoing a value (a presigned URL is a bearer credential).
fn parse<T: serde::de::DeserializeOwned>(args: &Value) -> Result<T, CommandError> {
    T::deserialize(args).map_err(|e| {
        let text = e.to_string();
        let detail = if text.starts_with("missing field") {
            text
        } else {
            "an argument has the wrong type or value".to_owned()
        };
        error("bad_args", detail)
    })
}

impl Supervisor {
    /// Starts (or refuses) a workspace command; `id` is its down frame. A paused instance still
    /// exports (the drain stopped the work, not the disk); a restore `fetch` needs an instance with
    /// no active task and holds intake until it ends. `prepare` never waits for the slot.
    pub(super) async fn on_workspace_command(
        &mut self,
        id: &str,
        c: &InstanceCommand,
    ) -> anyhow::Result<()> {
        let Some(archive) = self.d.archive.clone() else {
            let refused = error("unsupported", "this runtime has no export roots configured");
            return self.answer(id, c, Err(refused)).await;
        };
        let restore = if c.command == RESTORE {
            match parse::<RestoreWorkspaceArgs>(&c.args) {
                Ok(a) => Some(a),
                Err(e) => return self.answer(id, c, Err(e)).await,
            }
        } else {
            None
        };
        if let Some(args) = restore
            .as_ref()
            .filter(|a| a.phase == RestorePhase::Prepare)
        {
            let prepared = archive.prepare(&args.restore_id);
            if prepared.is_ok() {
                tracing::info!(restore = %args.restore_id, "restore_workspace: key prepared");
            }
            return self.answer(id, c, prepared.and_then(to_value)).await;
        }
        if let Some(busy) = &self.workspace_busy {
            let busy = format!("{busy} is running");
            return self.answer(id, c, Err(error("busy", busy))).await;
        }
        let tx = self.tx.clone();
        let (nonce, command) = (c.nonce.clone(), c.command.clone());
        // Refusals that need no I/O answer at once, so they never hold the slot.
        let work: futures_util::future::BoxFuture<'static, Result<Value, CommandError>> =
            if let Some(args) = restore {
                if !self.live.is_empty() {
                    let refused = error("busy", "tasks are active: restore into a quiet instance");
                    return self.answer(id, c, Err(refused)).await;
                }
                if let Err(e) = archive.check_fetch(&args) {
                    return self.answer(id, c, Err(e)).await;
                }
                tracing::info!(restore = %args.restore_id, "restore_workspace: fetching");
                Box::pin(async move { archive.fetch(&args).await.and_then(to_value) })
            } else {
                let args: ExportWorkspaceArgs = match parse(&c.args) {
                    Ok(a) => a,
                    Err(e) => return self.answer(id, c, Err(e)).await,
                };
                let known = self.archive_recipient.clone();
                if let Err(e) = crate::export::Archive::check_export(&args, known.as_deref()) {
                    return self.answer(id, c, Err(e)).await;
                }
                tracing::info!(export = %args.export_id, "export_workspace: packing");
                Box::pin(async move {
                    archive
                        .export(&args, known.as_deref())
                        .await
                        .and_then(to_value)
                })
            };
        self.begin(id, c).await?;
        // The answer always comes back, even from a task that panicked.
        let running = tokio::spawn(work);
        tokio::spawn(async move {
            let outcome = running.await.unwrap_or_else(|_| {
                Err(error("internal", "the command's task stopped unexpectedly"))
            });
            let _ = tx
                .send(Input::WorkspaceDone {
                    nonce,
                    command,
                    outcome,
                })
                .await;
        });
        Ok(())
    }

    /// Records the command in flight and marks its frame handled, in one write; then holds the slot.
    async fn begin(&mut self, id: &str, c: &InstanceCommand) -> anyhow::Result<()> {
        let mut tx = self.d.store.begin().await?;
        let flight = json!({ "nonce": c.nonce, "command": c.command }).to_string();
        Store::set_kv(&mut tx, IN_FLIGHT, &flight).await?;
        Store::mark_handled(&mut tx, id).await?;
        tx.commit().await?;
        self.workspace_busy = Some(c.command.clone());
        Ok(())
    }

    /// An immediate answer: the `command.result` and the frame's handled mark in one write.
    async fn answer(
        &mut self,
        id: &str,
        c: &InstanceCommand,
        outcome: Result<Value, CommandError>,
    ) -> anyhow::Result<()> {
        if let Err(e) = &outcome {
            tracing::warn!(command = %c.command, code = %e.code, "workspace command refused");
        }
        let body = result_of(&c.nonce, &c.command, outcome);
        let mut tx = self.d.store.begin().await?;
        Store::outbox_push(&mut tx, &body).await?;
        Store::mark_handled(&mut tx, id).await?;
        tx.commit().await?;
        self.d.link.outbox_written();
        Ok(())
    }

    /// The answer of a finished command goes out with the in-flight mark cleared, in one write.
    pub(super) async fn on_workspace_done(
        &mut self,
        nonce: &str,
        command: &str,
        outcome: Result<Value, CommandError>,
    ) -> anyhow::Result<()> {
        match &outcome {
            Ok(_) => tracing::info!(command, "workspace command done"),
            Err(e) => tracing::warn!(command, code = %e.code, "workspace command failed"),
        }
        let body = result_of(nonce, command, outcome);
        let left_behind = command == RESTORE && self.needs_cleaning();
        let mut tx = self.d.store.begin().await?;
        Store::set_kv(&mut tx, IN_FLIGHT, "").await?;
        if command == RESTORE {
            Store::set_kv(&mut tx, CLEANUP, if left_behind { "1" } else { "" }).await?;
        }
        Store::outbox_push(&mut tx, &body).await?;
        tx.commit().await?;
        self.workspace_busy = None;
        self.d.link.outbox_written();
        if left_behind {
            self.cleanup_failed().await;
        }
        // A restore held intake.
        self.schedule().await
    }

    fn needs_cleaning(&self) -> bool {
        self.d.archive.as_ref().is_some_and(|a| a.needs_cleaning())
    }

    async fn cleanup_failed(&mut self) {
        self.alert(
            "workspace.cleanup_failed",
            None,
            json!({ "detail": "a cut-off restore's staging directory was not removed; the next start or restore tries again" }),
        )
        .await;
    }

    /// The staging directories of a cut-off restore are gone, or not.
    pub(super) async fn on_workspace_cleaned(&mut self, ok: bool) -> anyhow::Result<()> {
        if !ok {
            self.cleanup_failed().await;
            return Ok(());
        }
        // A restore that runs meanwhile writes its own verdict.
        if !self.needs_cleaning() {
            let mut tx = self.d.store.begin().await?;
            Store::set_kv(&mut tx, CLEANUP, "").await?;
            tx.commit().await?;
        }
        Ok(())
    }

    /// After a restart: the workspace command the last process left running is answered
    /// `interrupted` (its restore key, if any, died with that process), and what a restore left in
    /// its staging directories is removed in the background.
    pub(super) async fn recover_workspace(&mut self) -> anyhow::Result<()> {
        let flight = self
            .d
            .store
            .kv(IN_FLIGHT)
            .await?
            .and_then(|text| serde_json::from_str::<Value>(&text).ok());
        let mut cleanup = self.d.store.kv(CLEANUP).await?.as_deref() == Some("1");
        if let Some((nonce, command)) = flight
            .as_ref()
            .and_then(|f| Some((f["nonce"].as_str()?, f["command"].as_str()?)))
        {
            let mut detail =
                "the runtime restarted while the command ran; issue it again".to_owned();
            if command == RESTORE {
                cleanup = true;
                detail.push_str(
                    " (if it then answers target_not_empty, the copy was being moved into place: overwrite keeps what is there aside)",
                );
            }
            let body = result_of(nonce, command, Err(error("interrupted", detail)));
            let mut tx = self.d.store.begin().await?;
            Store::set_kv(&mut tx, IN_FLIGHT, "").await?;
            Store::set_kv(&mut tx, CLEANUP, if cleanup { "1" } else { "" }).await?;
            Store::outbox_push(&mut tx, &body).await?;
            tx.commit().await?;
            self.d.link.outbox_written();
        }
        if cleanup && let Some(archive) = self.d.archive.clone() {
            let tx = self.tx.clone();
            tokio::spawn(async move {
                let cleaned = archive.clean().await;
                if let Ok(n) = &cleaned {
                    tracing::info!(
                        removed = n,
                        "restore_workspace: staging directories cleaned"
                    );
                }
                let _ = tx
                    .send(Input::WorkspaceCleaned {
                        ok: cleaned.is_ok(),
                    })
                    .await;
            });
        }
        Ok(())
    }
}
