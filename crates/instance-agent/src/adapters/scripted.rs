//! The `scripted` adapter (IA §13.2; spec 016 decision 27): replays a script in place of a harness
//! — the agent kit's recorded runs (`ever-ops-agent.recording/1`: `tool`, `run`, `edit`, `write`,
//! `message`, `usage`; `meta` and `judge` are skipped) plus synthetic `event`, `sleep_ms`,
//! `wait_file` (until the file `path` exists), `wait_message` and `exit` steps. `tool` steps go
//! through the supervisor's `ever` tools exactly as a harness's MCP calls do, so the task loop, the
//! gate, the meter and the diary are exercised for real.

use std::collections::{HashMap, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock, PoisonError};

use async_trait::async_trait;
use ever_one_instance_proto::routes::RuntimeKind;
use serde_json::Value;
use tokio::sync::mpsc;

use super::{
    AdapterCapabilities, AdapterError, AdapterEvent, AdapterHealth, AttachMode, CompatStatus,
    EventStream, FileOp, InstallReport, MessageDelivery, MidRunMessages, ReleaseCtx, RunHandle,
    RunId, RunMessage, RuntimeAdapter, SandboxKind, SessionAttach, StopMode, StopOutcome, TaskSpec,
    ToolBus, UsageSample,
};

static CAPABILITIES: AdapterCapabilities = AdapterCapabilities {
    streaming_events: true,
    mid_run_messages: MidRunMessages::AtTurnBoundary,
    resume: true,
    pre_tool_policy: true,
    mcp: true,
    native_skills: false,
    sandbox: SandboxKind::VmUser,
    interactive_takeover: false,
    providers: &["anthropic", "openai"],
};

struct Run {
    events: Option<mpsc::Receiver<AdapterEvent>>,
    inbox: mpsc::Sender<RunMessage>,
    task: tokio::task::JoinHandle<()>,
    done: Arc<std::sync::atomic::AtomicBool>,
}

/// Scripts per task (each start takes the next), a default, and an optional directory of
/// `<task_id>.jsonl` / `default.jsonl`.
#[derive(Default)]
struct Scripts {
    queued: HashMap<String, VecDeque<Vec<Value>>>,
    default: Option<Vec<Value>>,
    dir: Option<PathBuf>,
}

/// The adapter.
pub struct ScriptedAdapter {
    kind: RuntimeKind,
    scripts: Mutex<Scripts>,
    runs: Mutex<HashMap<RunId, Run>>,
    bus: OnceLock<Arc<dyn ToolBus>>,
    /// Every start: `(task_id, resume)`.
    starts: Mutex<Vec<(String, Option<String>)>>,
}

impl std::fmt::Debug for ScriptedAdapter {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ScriptedAdapter")
            .field("kind", &self.kind)
            .finish_non_exhaustive()
    }
}

fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Parses a JSON-lines script.
///
/// # Errors
/// A line that is not JSON.
pub fn parse_script(text: &str) -> Result<Vec<Value>, serde_json::Error> {
    text.lines()
        .filter(|l| !l.trim().is_empty())
        .map(serde_json::from_str)
        .collect()
}

impl ScriptedAdapter {
    /// A scripted stand-in for `kind`.
    #[must_use]
    pub fn new(kind: RuntimeKind) -> Self {
        Self {
            kind,
            scripts: Mutex::new(Scripts::default()),
            runs: Mutex::new(HashMap::new()),
            bus: OnceLock::new(),
            starts: Mutex::new(Vec::new()),
        }
    }

    /// The session each start of `task_id` resumed (`None`: a fresh start), in order.
    #[must_use]
    pub fn resumes(&self, task_id: &str) -> Vec<Option<String>> {
        lock(&self.starts)
            .iter()
            .filter(|(task, _)| task == task_id)
            .map(|(_, resume)| resume.clone())
            .collect()
    }

    /// Reads scripts from `dir` (`<task_id>.jsonl`, `default.jsonl`).
    #[must_use]
    pub fn with_dir(self, dir: PathBuf) -> Self {
        lock(&self.scripts).dir = Some(dir);
        self
    }

    /// Queues a script for the next start of `task_id`.
    pub fn push(&self, task_id: &str, script: Vec<Value>) {
        lock(&self.scripts)
            .queued
            .entry(task_id.to_owned())
            .or_default()
            .push_back(script);
    }

    /// The script any task without its own runs.
    pub fn set_default(&self, script: Vec<Value>) {
        lock(&self.scripts).default = Some(script);
    }

    /// Connects the supervisor's tools.
    pub fn connect(&self, bus: Arc<dyn ToolBus>) {
        let _ = self.bus.set(bus);
    }

    fn script_for(&self, task_id: &str) -> Option<Vec<Value>> {
        let mut scripts = lock(&self.scripts);
        if let Some(script) = scripts
            .queued
            .get_mut(task_id)
            .and_then(VecDeque::pop_front)
        {
            return Some(script);
        }
        if let Some(dir) = &scripts.dir {
            for name in [format!("{task_id}.jsonl"), "default.jsonl".to_owned()] {
                if let Ok(text) = std::fs::read_to_string(dir.join(name))
                    && let Ok(script) = parse_script(&text)
                {
                    return Some(script);
                }
            }
        }
        scripts.default.clone()
    }
}

async fn run_command(cmd: &str, cwd: &Path, env: &[(String, String)]) -> bool {
    #[cfg(unix)]
    let mut command = {
        let mut c = tokio::process::Command::new("sh");
        c.arg("-c").arg(cmd);
        c
    };
    #[cfg(not(unix))]
    let mut command = {
        let mut c = tokio::process::Command::new("cmd");
        c.arg("/C").arg(cmd);
        c
    };
    command
        .current_dir(cwd)
        .env_clear()
        .envs(env.iter().cloned())
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null());
    command.status().await.is_ok_and(|s| s.success())
}

#[allow(clippy::too_many_lines, reason = "one arm per script op")]
async fn play(
    script: Vec<Value>,
    spec: TaskSpec,
    bus: Option<Arc<dyn ToolBus>>,
    events: mpsc::Sender<AdapterEvent>,
    mut inbox: mpsc::Receiver<RunMessage>,
) {
    let send = |e: AdapterEvent| {
        let events = events.clone();
        async move {
            let _ = events.send(e).await;
        }
    };
    send(AdapterEvent::Started {
        session: Some(format!("scripted-{}", spec.task_id)),
    })
    .await;
    send(AdapterEvent::TurnStarted { turn: 1 }).await;
    let mut code = 0;
    for step in script {
        match step["op"].as_str().unwrap_or_default() {
            "tool" => {
                let name = step["name"].as_str().unwrap_or_default().to_owned();
                send(AdapterEvent::ToolCall {
                    name: format!("mcp__ever__{name}"),
                    summary: name.clone(),
                })
                .await;
                let ok = match &bus {
                    Some(bus) => bus
                        .call(&spec.run_id, &name, step["input"].clone())
                        .await
                        .is_ok(),
                    None => false,
                };
                send(AdapterEvent::ToolResult {
                    name: format!("mcp__ever__{name}"),
                    ok,
                })
                .await;
            }
            "run" => {
                let cmd = step["cmd"].as_str().unwrap_or_default();
                send(AdapterEvent::ToolCall {
                    name: "Bash".into(),
                    summary: crate::redact::redact(cmd).chars().take(120).collect(),
                })
                .await;
                let ok = run_command(cmd, &spec.workdir, &spec.env).await;
                send(AdapterEvent::ToolResult {
                    name: "Bash".into(),
                    ok,
                })
                .await;
            }
            "write" => {
                let rel = step["path"].as_str().unwrap_or_default();
                let path = spec.workdir.join(rel);
                let existed = path.exists();
                if let Some(parent) = path.parent() {
                    let _ = tokio::fs::create_dir_all(parent).await;
                }
                let ok = tokio::fs::write(&path, step["content"].as_str().unwrap_or_default())
                    .await
                    .is_ok();
                if ok {
                    send(AdapterEvent::FileChanged {
                        path: PathBuf::from(rel),
                        op: if existed {
                            FileOp::Modified
                        } else {
                            FileOp::Created
                        },
                    })
                    .await;
                }
            }
            "edit" => {
                let rel = step["path"].as_str().unwrap_or_default();
                let path = spec.workdir.join(rel);
                let old = step["old"].as_str().unwrap_or_default();
                let new = step["new"].as_str().unwrap_or_default();
                let ok = match tokio::fs::read_to_string(&path).await {
                    Ok(text) if text.contains(old) => {
                        tokio::fs::write(&path, text.replacen(old, new, 1))
                            .await
                            .is_ok()
                    }
                    _ => false,
                };
                send(AdapterEvent::ToolCall {
                    name: "Edit".into(),
                    summary: rel.to_owned(),
                })
                .await;
                if ok {
                    send(AdapterEvent::FileChanged {
                        path: PathBuf::from(rel),
                        op: FileOp::Modified,
                    })
                    .await;
                }
                send(AdapterEvent::ToolResult {
                    name: "Edit".into(),
                    ok,
                })
                .await;
            }
            "message" => {
                let chars = step["text"].as_str().map_or(0, |t| t.chars().count());
                send(AdapterEvent::AssistantText {
                    chars: u32::try_from(chars).unwrap_or(u32::MAX),
                })
                .await;
            }
            "usage" => {
                send(AdapterEvent::Usage(UsageSample {
                    model: step["model"].as_str().unwrap_or_default().to_owned(),
                    input: step["input_tokens"].as_u64().unwrap_or(0),
                    output: step["output_tokens"].as_u64().unwrap_or(0),
                    cache_read: step["cache_read_tokens"].as_u64().unwrap_or(0),
                    cache_write: step["cache_write_tokens"].as_u64().unwrap_or(0),
                }))
                .await;
            }
            "event" => {
                if let Ok(event) = serde_json::from_value::<AdapterEvent>(step["event"].clone()) {
                    send(event).await;
                }
            }
            "sleep_ms" => {
                let ms = step["ms"].as_u64().unwrap_or(0);
                tokio::time::sleep(std::time::Duration::from_millis(ms)).await;
            }
            "wait_file" => {
                let path = spec.workdir.join(step["path"].as_str().unwrap_or_default());
                while !path.exists() {
                    tokio::time::sleep(std::time::Duration::from_millis(20)).await;
                }
            }
            "wait_message" => {
                send(AdapterEvent::TurnEnded { turn: 1 }).await;
                send(AdapterEvent::Idle).await;
                if inbox.recv().await.is_none() {
                    break;
                }
                send(AdapterEvent::TurnStarted { turn: 2 }).await;
            }
            "exit" => {
                code = i32::try_from(step["code"].as_i64().unwrap_or(0)).unwrap_or(1);
                break;
            }
            _ => {}
        }
    }
    send(AdapterEvent::TurnEnded { turn: 1 }).await;
    send(AdapterEvent::Exited {
        code: Some(code),
        signal: None,
    })
    .await;
}

#[async_trait]
impl RuntimeAdapter for ScriptedAdapter {
    fn kind(&self) -> RuntimeKind {
        self.kind
    }

    fn capabilities(&self) -> &AdapterCapabilities {
        &CAPABILITIES
    }

    async fn install(&self, _release: &ReleaseCtx) -> Result<InstallReport, AdapterError> {
        Ok(InstallReport::default())
    }

    async fn start_task(&self, spec: TaskSpec) -> Result<RunHandle, AdapterError> {
        let script = self
            .script_for(&spec.task_id)
            .ok_or(AdapterError::Spawn("no script for this task".into()))?;
        lock(&self.starts).push((spec.task_id.clone(), spec.resume.clone()));
        let (tx, rx) = mpsc::channel(256);
        let (inbox_tx, inbox_rx) = mpsc::channel(16);
        let run_id = spec.run_id.clone();
        let done = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let flag = done.clone();
        let bus = self.bus.get().cloned();
        let task = tokio::spawn(async move {
            play(script, spec, bus, tx, inbox_rx).await;
            flag.store(true, std::sync::atomic::Ordering::SeqCst);
        });
        lock(&self.runs).insert(
            run_id.clone(),
            Run {
                events: Some(rx),
                inbox: inbox_tx,
                task,
                done,
            },
        );
        Ok(RunHandle {
            run_id: run_id.clone(),
            pid: None,
            session: Some(format!("scripted-{run_id}")),
            tmux_target: format!("run-{run_id}:0"),
        })
    }

    async fn send_message(
        &self,
        run: &RunId,
        msg: RunMessage,
    ) -> Result<MessageDelivery, AdapterError> {
        let inbox = lock(&self.runs)
            .get(run)
            .map(|r| r.inbox.clone())
            .ok_or_else(|| AdapterError::UnknownRun(run.clone()))?;
        inbox
            .send(msg)
            .await
            .map(|()| MessageDelivery::QueuedForTurnBoundary)
            .map_err(|_| AdapterError::UnknownRun(run.clone()))
    }

    fn stream_events(&self, run: &RunId) -> Result<EventStream, AdapterError> {
        let rx = lock(&self.runs)
            .get_mut(run)
            .and_then(|r| r.events.take())
            .ok_or_else(|| AdapterError::UnknownRun(run.clone()))?;
        Ok(Box::pin(futures_util::stream::unfold(
            rx,
            |mut rx| async move { rx.recv().await.map(|e| (e, rx)) },
        )))
    }

    async fn attach_session(
        &self,
        run: &RunId,
        mode: AttachMode,
    ) -> Result<SessionAttach, AdapterError> {
        if !lock(&self.runs).contains_key(run) {
            return Err(AdapterError::UnknownRun(run.clone()));
        }
        Ok(SessionAttach {
            tmux_socket: PathBuf::from("/run/ever-instance-agent/tmux/agent.sock"),
            target: format!("run-{run}:1"),
            // A shell stands in for an interactive harness (the take-over flow in tests).
            takeover_cmd: (mode == AttachMode::Takeover).then(|| vec!["sh".to_owned()]),
            takeover_env: Vec::new(),
        })
    }

    async fn stop(&self, run: &RunId, _mode: StopMode) -> Result<StopOutcome, AdapterError> {
        let Some(r) = lock(&self.runs).remove(run) else {
            return Err(AdapterError::UnknownRun(run.clone()));
        };
        if r.done.load(std::sync::atomic::Ordering::SeqCst) {
            return Ok(StopOutcome::AlreadyExited);
        }
        r.task.abort();
        Ok(StopOutcome::Stopped {
            session: Some(format!("scripted-{run}")),
        })
    }

    async fn health(&self) -> AdapterHealth {
        AdapterHealth {
            ok: true,
            version: "scripted".into(),
            compat: CompatStatus::Supported,
            detail: Vec::new(),
        }
    }
}
