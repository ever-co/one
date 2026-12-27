//! Commands across replicas (spec 025 decision 12a, plan §4a).
//!
//! A node's link lives in one replica of Ever One; a command for it may be issued in any other.
//! - Every replica beats in `p_compute.replicas` every [`HEARTBEAT`]; one silent for
//!   30 seconds is gone.
//! - The replica that admits a link writes `p_compute.links` (server → replica, with the link's
//!   facts for `NodeCommands::link`) and removes it when the link closes.
//! - A command for a node linked elsewhere is written to `p_compute.node_commands` (one row per
//!   server and idempotency key, so a resent key finds its row) and announced on [`CHANNEL`].
//!   The holder takes it, sends it on its link, and writes the answer to the row, which the
//!   issuer reads. A holder that missed the notification finds the row in its sweep.
//! - A link whose replica is gone answers `Unreachable`: the caller resends the same key, and it
//!   reaches the replica the agent reconnected to.

use std::sync::Arc;
use std::time::Duration;

use ever_one_node_proto::NodeDispatcher as _;
use ever_one_node_proto::dispatch::{Answer, CommandError, CommandRequest, LinkInfo};
use ever_one_node_proto::task::TaskStatus;
use serde_json::{Value, json};
use sqlx::Row as _;
use sqlx::postgres::PgPool;

use crate::link::{Dispatcher, Hub};

/// The `NOTIFY` channel commands are announced on (payload: `<holder replica>:<command id>`).
pub(crate) const CHANNEL: &str = "one_node_cmd";
/// How often a replica says it is alive.
pub(crate) const HEARTBEAT: Duration = Duration::from_secs(10);
/// How often a holder looks for commands it was not told about.
const SWEEP: Duration = Duration::from_secs(2);
/// How often an issuer looks at its command's row.
const POLL: Duration = Duration::from_millis(100);

/// One replica's side of the relay.
pub(crate) struct Relay {
    pool: PgPool,
    /// This replica (the hub's `welcome.replica`).
    pub(crate) me: String,
}

fn internal(e: impl std::fmt::Display) -> CommandError {
    CommandError::Internal(e.to_string())
}

/// An answer or an error as the row keeps it.
fn encode(answer: &Result<Answer, CommandError>) -> Value {
    match answer {
        Ok(Answer::Done { value, replayed }) => json!({ "done": value, "replayed": replayed }),
        Ok(Answer::Running(task)) => json!({ "running": task }),
        Err(CommandError::Unreachable(s)) => json!({ "error": "unreachable", "detail": s }),
        Err(CommandError::Unsupported(s)) => json!({ "error": "unsupported", "detail": s }),
        Err(CommandError::TimedOut(s)) => json!({ "error": "timed_out", "detail": s }),
        Err(CommandError::Invalid(s)) => json!({ "error": "invalid", "detail": s }),
        Err(CommandError::Refused {
            command,
            code,
            message,
        }) => json!({ "error": "refused", "command": command, "code": code, "message": message }),
        Err(CommandError::Internal(s)) => json!({ "error": "internal", "detail": s }),
        Err(CommandError::NotConfigured) => json!({ "error": "not_configured" }),
    }
}

fn decode(value: &Value) -> Result<Answer, CommandError> {
    let text = |k: &str| value[k].as_str().unwrap_or_default().to_owned();
    if let Some(done) = value.get("done") {
        return Ok(Answer::Done {
            value: done.clone(),
            replayed: value["replayed"].as_bool().unwrap_or(false),
        });
    }
    if let Some(running) = value.get("running") {
        let task: TaskStatus = serde_json::from_value(running.clone()).unwrap_or_default();
        return Ok(Answer::Running(Box::new(task)));
    }
    Err(match value["error"].as_str().unwrap_or_default() {
        "unreachable" => CommandError::Unreachable(text("detail")),
        "unsupported" => CommandError::Unsupported(text("detail")),
        "timed_out" => CommandError::TimedOut(text("detail")),
        "invalid" => CommandError::Invalid(text("detail")),
        "refused" => CommandError::Refused {
            command: text("command"),
            code: text("code"),
            message: text("message"),
        },
        "not_configured" => CommandError::NotConfigured,
        _ => CommandError::Internal(text("detail")),
    })
}

impl Relay {
    pub(crate) fn new(pool: PgPool, me: &str) -> Self {
        Self {
            pool,
            me: me.to_owned(),
        }
    }

    /// The live replica, other than this one, that holds `server`'s link.
    pub(crate) async fn holder(&self, server: &str) -> Result<Option<String>, CommandError> {
        sqlx::query_scalar(
            "SELECT l.replica_id FROM p_compute.links l
               JOIN p_compute.replicas r ON r.id = l.replica_id
              WHERE l.server_id = $1 AND l.replica_id <> $2
                AND r.seen_at > now() - interval '30 seconds'",
        )
        .bind(server)
        .bind(&self.me)
        .fetch_optional(&self.pool)
        .await
        .map_err(internal)
    }

    /// The link of `server` held by another live replica, as that replica recorded it.
    pub(crate) async fn info(&self, server: &str) -> Result<Option<LinkInfo>, CommandError> {
        let info: Option<Value> = sqlx::query_scalar(
            "SELECT l.info FROM p_compute.links l
               JOIN p_compute.replicas r ON r.id = l.replica_id
              WHERE l.server_id = $1 AND l.replica_id <> $2
                AND r.seen_at > now() - interval '30 seconds'",
        )
        .bind(server)
        .bind(&self.me)
        .fetch_optional(&self.pool)
        .await
        .map_err(internal)?;
        Ok(info.and_then(|v| serde_json::from_value(v).ok()))
    }

    /// Records that this replica holds `server`'s link.
    pub(crate) async fn linked(&self, server: &str, info: &LinkInfo) {
        let done = sqlx::query(
            "INSERT INTO p_compute.links (server_id, replica_id, connected_at, info)
             VALUES ($1, $2, now(), $3)
             ON CONFLICT (server_id) DO UPDATE
                SET replica_id = EXCLUDED.replica_id, connected_at = EXCLUDED.connected_at,
                    info = EXCLUDED.info",
        )
        .bind(server)
        .bind(&self.me)
        .bind(serde_json::to_value(info).unwrap_or_default())
        .execute(&self.pool)
        .await;
        if let Err(e) = done {
            tracing::warn!(%server, error = %e, "compute: the link's holder was not recorded");
        }
    }

    /// Records that this replica no longer holds `server`'s link (a newer holder's row stays).
    pub(crate) async fn unlinked(&self, server: &str) {
        let done =
            sqlx::query("DELETE FROM p_compute.links WHERE server_id = $1 AND replica_id = $2")
                .bind(server)
                .bind(&self.me)
                .execute(&self.pool)
                .await;
        if let Err(e) = done {
            tracing::warn!(%server, error = %e, "compute: the link's holder was not cleared");
        }
    }

    /// Sends `request` through `holder`, waiting up to the request's timeout for the answer.
    pub(crate) async fn send(
        &self,
        holder: &str,
        server: &str,
        request: CommandRequest,
    ) -> Result<Answer, CommandError> {
        let command = json!({
            "name": request.name,
            "payload": request.payload,
            "principal": request.principal,
            "timeout_ms": u64::try_from(request.timeout.as_millis()).unwrap_or(u64::MAX),
        });
        let mut tx = self.pool.begin().await.map_err(internal)?;
        // A key sent before keeps its row: a finished answer is answered again, anything else is
        // sent again (to the holder of now).
        let row = sqlx::query(
            "INSERT INTO p_compute.node_commands
                 (id, server_id, idempotency_key, replica_id, command, status)
             VALUES ($1, $2, $3, $4, $5, 'pending')
             ON CONFLICT (server_id, idempotency_key) DO UPDATE
                SET replica_id = CASE WHEN p_compute.node_commands.status = 'done'
                                      THEN p_compute.node_commands.replica_id
                                      ELSE EXCLUDED.replica_id END,
                    command = CASE WHEN p_compute.node_commands.status = 'done'
                                   THEN p_compute.node_commands.command ELSE EXCLUDED.command END,
                    status = CASE WHEN p_compute.node_commands.status = 'done'
                                  THEN 'done' ELSE 'pending' END,
                    updated_at = now()
             RETURNING id, status, result",
        )
        .bind(format!(
            "ncm_{}",
            ulid::Ulid::new().to_string().to_lowercase()
        ))
        .bind(server)
        .bind(&request.key)
        .bind(holder)
        .bind(&command)
        .fetch_one(&mut *tx)
        .await
        .map_err(internal)?;
        let id: String = row.try_get("id").map_err(internal)?;
        if row.try_get::<String, _>("status").map_err(internal)? == "done" {
            tx.commit().await.map_err(internal)?;
            let result: Value = row.try_get("result").map_err(internal)?;
            return decode(&result).map(|answer| match answer {
                Answer::Done { value, .. } => Answer::Done {
                    value,
                    replayed: true,
                },
                running @ Answer::Running(_) => running,
            });
        }
        sqlx::query("SELECT pg_notify($1, $2)")
            .bind(CHANNEL)
            .bind(format!("{holder}:{id}"))
            .execute(&mut *tx)
            .await
            .map_err(internal)?;
        tx.commit().await.map_err(internal)?;
        // The holder waits on the node for at most the timeout; this side allows a little more
        // for the hop.
        let deadline = tokio::time::Instant::now() + request.timeout + Duration::from_secs(2);
        loop {
            let row =
                sqlx::query("SELECT status, result FROM p_compute.node_commands WHERE id = $1")
                    .bind(&id)
                    .fetch_optional(&self.pool)
                    .await
                    .map_err(internal)?;
            if let Some(row) = row
                && matches!(
                    row.try_get::<String, _>("status")
                        .unwrap_or_default()
                        .as_str(),
                    "done" | "failed"
                )
            {
                return decode(&row.try_get::<Value, _>("result").unwrap_or_default());
            }
            if tokio::time::Instant::now() >= deadline {
                return Err(CommandError::TimedOut(server.to_owned()));
            }
            tokio::time::sleep(POLL).await;
        }
    }

    /// Takes command `id` if it is this replica's and still waiting, sends it on the local link,
    /// and writes the answer.
    async fn serve(&self, hub: &Arc<Hub>, id: &str) {
        let claimed = sqlx::query(
            "UPDATE p_compute.node_commands SET status = 'sent', updated_at = now()
              WHERE id = $1 AND replica_id = $2 AND status = 'pending'
              RETURNING server_id, idempotency_key, command",
        )
        .bind(id)
        .bind(&self.me)
        .fetch_optional(&self.pool)
        .await;
        let Ok(Some(row)) = claimed else {
            return;
        };
        let server: String = row.try_get("server_id").unwrap_or_default();
        let key: String = row.try_get("idempotency_key").unwrap_or_default();
        let command: Value = row.try_get("command").unwrap_or_default();
        let mut request = CommandRequest::new(
            command["name"].as_str().unwrap_or_default(),
            command["payload"].clone(),
            key,
        );
        request.principal = command["principal"].as_str().map(str::to_owned);
        if let Some(ms) = command["timeout_ms"].as_u64() {
            request.timeout = Duration::from_millis(ms);
        }
        let answer = Dispatcher(hub.clone()).send(&server, request).await;
        // A refusal or a failure is still an answer; only a broken hop is `failed`.
        let status = if matches!(answer, Err(CommandError::Internal(_))) {
            "failed"
        } else {
            "done"
        };
        let written = sqlx::query(
            "UPDATE p_compute.node_commands SET status = $2, result = $3, updated_at = now()
              WHERE id = $1",
        )
        .bind(id)
        .bind(status)
        .bind(encode(&answer))
        .execute(&self.pool)
        .await;
        if let Err(e) = written {
            tracing::warn!(%id, error = %e, "compute: a relayed command's answer was not written");
        }
    }

    /// Commands waiting for this replica (missed notifications).
    async fn waiting(&self) -> Vec<String> {
        sqlx::query_scalar(
            "SELECT id FROM p_compute.node_commands
              WHERE replica_id = $1 AND status = 'pending' AND updated_at < now() - interval '1 second'
              ORDER BY created_at LIMIT 64",
        )
        .bind(&self.me)
        .fetch_all(&self.pool)
        .await
        .unwrap_or_default()
    }

    async fn beat(&self) {
        let done = sqlx::query(
            "INSERT INTO p_compute.replicas (id, seen_at) VALUES ($1, now())
             ON CONFLICT (id) DO UPDATE SET seen_at = now()",
        )
        .bind(&self.me)
        .execute(&self.pool)
        .await;
        if let Err(e) = done {
            tracing::warn!(error = %e, "compute: the replica heartbeat was not written");
        }
        // Replicas gone for a day, and answers kept for a day, are forgotten.
        let _ =
            sqlx::query("DELETE FROM p_compute.replicas WHERE seen_at < now() - interval '1 day'")
                .execute(&self.pool)
                .await;
        let _ = sqlx::query(
            "DELETE FROM p_compute.node_commands WHERE updated_at < now() - interval '1 day'",
        )
        .execute(&self.pool)
        .await;
    }
}

/// Starts this replica's heartbeat, its listener and its sweep. None of them touches the
/// database before one sweep has passed (the boot settles first: it refuses a connection budget
/// it cannot hold before any plugin domain connects), and they stop when the pool closes (a
/// refused boot closes it).
pub(crate) fn start(hub: Arc<Hub>, relay: Arc<Relay>) {
    tokio::spawn({
        let relay = relay.clone();
        async move {
            let mut tick = tokio::time::interval_at(tokio::time::Instant::now() + SWEEP, HEARTBEAT);
            loop {
                tick.tick().await;
                if relay.pool.is_closed() {
                    return;
                }
                relay.beat().await;
            }
        }
    });
    tokio::spawn(async move {
        let mut sweep = tokio::time::interval_at(tokio::time::Instant::now() + SWEEP, SWEEP);
        sweep.tick().await;
        loop {
            if relay.pool.is_closed() {
                return;
            }
            // A connection of its own beside the domain pool, which may hold a single one
            // (`ONE_DB_PLUGIN_MAX_CONNECTIONS=1`): spec 010 counts it in the budget.
            let listener = ever_one_db::listener(&relay.pool).await;
            let mut listener = match listener {
                Ok(mut l) => match l.listen(CHANNEL).await {
                    Ok(()) => Some(l),
                    Err(e) => {
                        tracing::warn!(error = %e, "compute: the command relay could not listen");
                        None
                    }
                },
                Err(e) => {
                    tracing::warn!(error = %e, "compute: the command relay could not connect");
                    None
                }
            };
            loop {
                let notified = async {
                    match listener.as_mut() {
                        Some(l) => l.recv().await.ok(),
                        None => std::future::pending().await,
                    }
                };
                tokio::select! {
                    n = notified => {
                        let Some(n) = n else { break };
                        if let Some((holder, id)) = n.payload().split_once(':')
                            && holder == relay.me
                        {
                            let (hub, relay, id) = (hub.clone(), relay.clone(), id.to_owned());
                            tokio::spawn(async move { relay.serve(&hub, &id).await });
                        }
                    }
                    _ = sweep.tick() => {
                        if relay.pool.is_closed() {
                            return;
                        }
                        for id in relay.waiting().await {
                            let (hub, relay) = (hub.clone(), relay.clone());
                            tokio::spawn(async move { relay.serve(&hub, &id).await });
                        }
                        if listener.is_none() {
                            break;
                        }
                    }
                }
            }
            // The listener's connection dropped: listen again (the sweep covers the gap).
            tokio::time::sleep(Duration::from_secs(1)).await;
        }
    });
}

#[cfg(test)]
mod tests {
    use ever_one_node_proto::dispatch::{Answer, CommandError};
    use ever_one_node_proto::task::TaskStatus;
    use serde_json::json;

    use super::{decode, encode};

    #[test]
    fn answers_and_errors_survive_the_row() {
        let cases = [
            Ok(Answer::Done {
                value: json!({ "a": 1 }),
                replayed: true,
            }),
            Ok(Answer::Running(Box::new(TaskStatus::not_started("k1")))),
            Err(CommandError::Unreachable("srv_1".into())),
            Err(CommandError::Unsupported("apply".into())),
            Err(CommandError::TimedOut("srv_1".into())),
            Err(CommandError::Invalid("bad key".into())),
            Err(CommandError::Refused {
                command: "facts".into(),
                code: "busy".into(),
                message: "later".into(),
            }),
            Err(CommandError::Internal("storage".into())),
            Err(CommandError::NotConfigured),
        ];
        for case in cases {
            assert_eq!(decode(&encode(&case)), case);
        }
    }
}
