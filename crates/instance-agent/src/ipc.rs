//! The supervisor's local sockets (IA §2.1; spec 016 decisions 17, 21, 28): `mcp.sock` (the `ever`
//! tools and `mcp-exec`) and `hook.sock` (pre-tool verdicts and hook events). One JSON request per
//! line, one JSON answer per line. Every connection is checked: the peer's uid must be the harness
//! user's, and a request naming a run must come from that run's process tree when its harness pid is
//! known.

use serde::{Deserialize, Serialize};
use serde_json::Value;

/// A request.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
pub enum Request {
    /// An `ever` tool call.
    Tool {
        /// The run.
        run_id: String,
        /// The tool.
        tool: String,
        /// Its input.
        args: Value,
    },
    /// A pre-tool verdict.
    PreTool {
        /// The run.
        run_id: String,
        /// The tool.
        tool: String,
        /// Its input.
        input: Value,
    },
    /// A hook event (activity).
    Hook {
        /// The run.
        run_id: String,
        /// `PostToolUse`, `Stop`, …
        event: String,
    },
    /// An MCP server's secret environment (`mcp-exec`).
    McpEnv {
        /// The run.
        run_id: String,
        /// The server.
        server: String,
    },
}

impl Request {
    /// The run it names.
    #[must_use]
    pub fn run_id(&self) -> &str {
        match self {
            Self::Tool { run_id, .. }
            | Self::PreTool { run_id, .. }
            | Self::Hook { run_id, .. }
            | Self::McpEnv { run_id, .. } => run_id,
        }
    }
}

/// Whether `pid` descends from (or is) `ancestor` (Linux `/proc`; elsewhere unknown → false).
#[must_use]
pub fn descends_from(pid: u32, ancestor: u32) -> bool {
    let mut current = pid;
    for _ in 0..64 {
        if current == ancestor {
            return true;
        }
        if current <= 1 {
            return false;
        }
        let Ok(stat) = std::fs::read_to_string(format!("/proc/{current}/stat")) else {
            return false;
        };
        // `pid (comm) state ppid …`: comm may contain spaces and parentheses.
        let Some(after) = stat.rfind(')').map(|i| &stat[i + 1..]) else {
            return false;
        };
        let Some(parent) = after.split_whitespace().nth(1).and_then(|p| p.parse().ok()) else {
            return false;
        };
        current = parent;
    }
    false
}

/// Who may use `attach.sock` (spec 016 decision 29): `ever-agent` (operators through the sudo
/// rule, the session broker), `ever-ops` (break-glass), harness uids (`watch` only).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct AttachRoles {
    /// `ever-agent`.
    pub operator: Vec<u32>,
    /// `ever-ops`.
    pub breakglass: Vec<u32>,
    /// `agent`, `eval`.
    pub harness: Vec<u32>,
}

#[cfg(unix)]
pub use unix::{call, serve, serve_attach};

#[cfg(unix)]
mod unix {
    use std::path::Path;
    use std::sync::Arc;

    use anyhow::Context as _;
    use serde_json::{Value, json};
    use tokio::io::{AsyncBufReadExt as _, AsyncWriteExt as _, BufReader};
    use tokio::net::{UnixListener, UnixStream};

    use super::{Request, descends_from};
    use crate::policy::ToolVerdict;
    use crate::supervisor::{Input, RunRegistry, SupervisorHandle};

    /// Sends one request and reads the answer.
    ///
    /// # Errors
    /// The socket is unreachable or the answer unreadable.
    pub async fn call(path: &Path, request: &Request) -> anyhow::Result<Value> {
        let stream = UnixStream::connect(path)
            .await
            .with_context(|| format!("connect {}", path.display()))?;
        let (rd, mut wr) = stream.into_split();
        let mut line = serde_json::to_string(request)?;
        line.push('\n');
        wr.write_all(line.as_bytes()).await?;
        wr.shutdown().await.ok();
        let mut reader = BufReader::new(rd);
        let mut answer = String::new();
        reader.read_line(&mut answer).await?;
        serde_json::from_str(&answer).context("the supervisor's answer")
    }

    /// Serves `path` (mode `mode`) for peers of `uids` (empty: any — tests and pods).
    ///
    /// # Errors
    /// The socket cannot be bound.
    pub async fn serve(
        path: &Path,
        mode: u32,
        uids: Vec<u32>,
        supervisor: SupervisorHandle,
        runs: Arc<RunRegistry>,
    ) -> anyhow::Result<()> {
        if let Some(parent) = path.parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        let _ = std::fs::remove_file(path);
        let listener =
            UnixListener::bind(path).with_context(|| format!("bind {}", path.display()))?;
        {
            use std::os::unix::fs::PermissionsExt as _;
            std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode))?;
        }
        // On the image: group `agentsock` (the harness is in it); the uid check below is the gate.
        // A mode open to others stays open: `mcp.sock` is reached from `OpenHands`' rootless
        // container, whose root is `agent` without its supplementary groups.
        crate::launcher::shared_with_harness(path, mode);
        let uids = Arc::new(uids);
        tokio::spawn(async move {
            loop {
                let Ok((stream, _)) = listener.accept().await else {
                    continue;
                };
                let supervisor = supervisor.clone();
                let runs = runs.clone();
                let uids = uids.clone();
                tokio::spawn(async move {
                    if let Err(error) = connection(stream, &uids, &supervisor, &runs).await {
                        tracing::debug!(error = %format!("{error:#}"), "ipc");
                    }
                });
            }
        });
        Ok(())
    }

    async fn connection(
        stream: UnixStream,
        uids: &[u32],
        supervisor: &SupervisorHandle,
        runs: &RunRegistry,
    ) -> anyhow::Result<()> {
        let cred = stream.peer_cred().context("peer credentials")?;
        let (rd, mut wr) = stream.into_split();
        let mut reader = BufReader::new(rd);
        let mut line = String::new();
        reader.read_line(&mut line).await?;
        let answer = if !uids.is_empty() && !uids.contains(&cred.uid()) {
            json!({ "error": "peer_refused" })
        } else {
            match serde_json::from_str::<Request>(&line) {
                Err(e) => json!({ "error": format!("bad request: {e}") }),
                Ok(request) => {
                    let bound = match runs.get(request.run_id()) {
                        None => false,
                        Some((_, None)) => true,
                        Some((_, Some(harness))) => cred
                            .pid()
                            .and_then(|p| u32::try_from(p).ok())
                            .is_some_and(|p| descends_from(p, harness)),
                    };
                    if bound {
                        handle(request, supervisor).await
                    } else {
                        json!({ "error": "run_unknown" })
                    }
                }
            }
        };
        let mut text = answer.to_string();
        text.push('\n');
        wr.write_all(text.as_bytes()).await?;
        Ok(())
    }

    /// Serves `attach.sock`: one [`crate::sessions::SessionRequest`] per connection; `watch` keeps
    /// the connection and streams event lines.
    ///
    /// # Errors
    /// The socket cannot be bound.
    pub async fn serve_attach(
        path: &Path,
        roles: super::AttachRoles,
        supervisor: SupervisorHandle,
    ) -> anyhow::Result<()> {
        use crate::sessions::SessionRequest;
        use crate::supervisor::PeerKind;
        if let Some(parent) = path.parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        let _ = std::fs::remove_file(path);
        let listener =
            UnixListener::bind(path).with_context(|| format!("bind {}", path.display()))?;
        {
            use std::os::unix::fs::PermissionsExt as _;
            std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o666))?;
        }
        let roles = Arc::new(roles);
        tokio::spawn(async move {
            loop {
                let Ok((stream, _)) = listener.accept().await else {
                    continue;
                };
                let roles = roles.clone();
                let supervisor = supervisor.clone();
                tokio::spawn(async move {
                    let Ok(cred) = stream.peer_cred() else { return };
                    let uid = cred.uid();
                    let peer = if roles.breakglass.contains(&uid) {
                        PeerKind::BreakGlass
                    } else if roles.operator.contains(&uid) {
                        PeerKind::Operator
                    } else if roles.harness.contains(&uid) {
                        PeerKind::Harness
                    } else {
                        let (_, mut wr) = stream.into_split();
                        let _ = wr.write_all(b"{\"error\":\"peer_refused\"}\n").await;
                        return;
                    };
                    let (rd, mut wr) = stream.into_split();
                    let mut reader = BufReader::new(rd);
                    let mut line = String::new();
                    if reader.read_line(&mut line).await.is_err() {
                        return;
                    }
                    let Ok(request) = serde_json::from_str::<SessionRequest>(&line) else {
                        let _ = wr.write_all(b"{\"error\":\"bad request\"}\n").await;
                        return;
                    };
                    if let SessionRequest::Watch { run_id } = request {
                        let (tx, mut rx) = tokio::sync::mpsc::channel::<String>(256);
                        let (reply, accepted) = tokio::sync::oneshot::channel();
                        supervisor
                            .send(Input::Watch {
                                run_id,
                                sink: tx,
                                reply,
                            })
                            .await;
                        if let Ok(Err(e)) = accepted.await {
                            let _ = wr
                                .write_all(format!("{}\n", json!({ "error": e })).as_bytes())
                                .await;
                            return;
                        }
                        while let Some(line) = rx.recv().await {
                            if wr.write_all(format!("{line}\n").as_bytes()).await.is_err() {
                                break;
                            }
                        }
                        return;
                    }
                    let (reply, answer) = tokio::sync::oneshot::channel();
                    supervisor
                        .send(Input::Session {
                            request,
                            peer,
                            reply,
                        })
                        .await;
                    let out = match answer.await {
                        Ok(Ok(v)) => json!({ "ok": v }),
                        Ok(Err(e)) => json!({ "error": e }),
                        Err(_) => json!({ "error": "the supervisor is gone" }),
                    };
                    let _ = wr.write_all(format!("{out}\n").as_bytes()).await;
                });
            }
        });
        Ok(())
    }

    async fn handle(request: Request, supervisor: &SupervisorHandle) -> Value {
        use crate::adapters::ToolBus as _;
        match request {
            Request::Tool { run_id, tool, args } => {
                match supervisor.call(&run_id, &tool, args).await {
                    Ok(v) => json!({ "ok": v }),
                    Err(e) => json!({ "error": e }),
                }
            }
            Request::PreTool {
                run_id,
                tool,
                input,
            } => match supervisor.pre_tool(&run_id, &tool, input).await {
                ToolVerdict::Allow => json!({ "ok": { "decision": "allow" } }),
                ToolVerdict::Deny(reason) => {
                    json!({ "ok": { "decision": "deny", "reason": reason } })
                }
            },
            Request::Hook { run_id, event } => {
                supervisor.send(Input::Activity { run_id, event }).await;
                json!({ "ok": {} })
            }
            Request::McpEnv { run_id, server } => {
                match supervisor.mcp_env(&run_id, &server).await {
                    Ok(exec) => json!({ "ok": exec }),
                    Err(e) => json!({ "error": e }),
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{Request, descends_from};

    #[test]
    fn requests_round_trip_and_the_process_tree_is_walked() {
        let r = Request::McpEnv {
            run_id: "r".into(),
            server: "s".into(),
        };
        let text = serde_json::to_string(&r).unwrap();
        assert_eq!(text, r#"{"op":"mcp_env","run_id":"r","server":"s"}"#);
        assert_eq!(serde_json::from_str::<Request>(&text).unwrap(), r);
        let me = std::process::id();
        assert!(descends_from(me, me));
        if cfg!(target_os = "linux") {
            assert!(descends_from(me, 1), "every process descends from init");
        }
    }
}
