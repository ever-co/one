//! The `claude-code` adapter (IA §6.4; spec 016 decisions 21–22): the Claude Code CLI in
//! `stream-json` mode (driver `cli`, the default) or the `ever-cc-bridge` sidecar over the Claude
//! Agent SDK (driver `sdk`), which prints the same event lines — so one parser serves both.
//!
//! `install()` renders `system.md`, `mcp.json` (the `ever` server through `mcp-serve`, every other
//! server through `mcp-exec`, so no secret is ever in the file) and `settings.json` (the hooks that
//! ask the supervisor over `hook.sock`) under `/srv/agent/runtime/claude-code/`.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use async_trait::async_trait;
use ever_one_instance_proto::routes::RuntimeKind;
use serde_json::{Value, json};
use tokio::sync::mpsc;

use super::process::{Harness, semver, spawn, version_of};
use super::{
    AdapterCapabilities, AdapterError, AdapterEvent, AdapterHealth, AttachMode, CompatStatus,
    EventStream, FileOp, HealthCheck, InstallReport, MessageDelivery, MidRunMessages, ReleaseCtx,
    RunHandle, RunId, RunMessage, RuntimeAdapter, SandboxKind, SessionAttach, StopMode,
    StopOutcome, TaskSpec, UsageSample, fingerprint,
};
use crate::launcher::{LaunchSpec, Launcher};

/// The driver.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Driver {
    /// `claude -p --input-format stream-json --output-format stream-json`.
    Cli,
    /// `node ever-cc-bridge.mjs` over `@anthropic-ai/claude-agent-sdk`.
    Sdk {
        /// `node`.
        node: PathBuf,
        /// The bridge script.
        bridge: PathBuf,
    },
}

/// One row of the compat table (IA B6): versions in `[min, max)` speak this protocol.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Compat {
    /// Inclusive.
    pub min: (u64, u64, u64),
    /// Exclusive.
    pub max: (u64, u64, u64),
    /// The protocol name (golden fixtures are kept per protocol).
    pub protocol: &'static str,
}

/// The CLI versions this adapter has mapped (the image pins 2.1.302, `versions.lock.toml`).
pub const COMPAT: &[Compat] = &[Compat {
    min: (2, 1, 0),
    max: (2, 2, 0),
    protocol: "stream-json/2.1",
}];

/// The SDK bridge's protocol (the bridge pins `@anthropic-ai/claude-agent-sdk` 0.3.x).
pub const SDK_COMPAT: &[Compat] = &[Compat {
    min: (0, 3, 0),
    max: (0, 4, 0),
    protocol: "stream-json/2.1",
}];

/// The row for `version`, if mapped.
#[must_use]
pub fn compat(table: &[Compat], version: &str) -> Option<Compat> {
    let v = semver(version)?;
    table.iter().copied().find(|c| v >= c.min && v < c.max)
}

static CAPABILITIES: AdapterCapabilities = AdapterCapabilities {
    streaming_events: true,
    mid_run_messages: MidRunMessages::AtTurnBoundary,
    resume: true,
    pre_tool_policy: true,
    mcp: true,
    native_skills: true,
    sandbox: SandboxKind::VmUser,
    interactive_takeover: true,
    providers: &["anthropic"],
};

/// The adapter's configuration.
#[derive(Debug, Clone)]
pub struct ClaudeCodeOptions {
    /// The driver.
    pub driver: Driver,
    /// `claude`.
    pub binary: PathBuf,
    /// `ever-instance-agent` (for `mcp-serve`, `mcp-exec`, `hook`).
    pub agent_bin: PathBuf,
    /// `/srv/agent/runtime/claude-code`.
    pub rendered: PathBuf,
    /// `/run/ever-instance-agent/hook.sock`.
    pub hook_socket: PathBuf,
    /// `/run/ever-instance-agent/mcp.sock`.
    pub mcp_socket: PathBuf,
    /// `acceptEdits` (agent.toml `[runtime.claude-code].permission_mode`).
    pub permission_mode: String,
    /// The SDK version (driver `sdk`; read from the bridge's `package.json`).
    pub sdk_version: Option<String>,
    /// Install the hooks (Linux: `hook.sock` exists).
    pub hooks: bool,
}

/// Messages for a live run: written at its next turn boundary, or refused once stdin is closing
/// (both under one lock, so a message is never acked into a closed run).
#[derive(Debug, Default)]
struct Inbox {
    closed: bool,
    queue: Vec<String>,
}

struct Live {
    harness: Harness,
    events: Option<mpsc::Receiver<AdapterEvent>>,
    session: Arc<Mutex<Option<String>>>,
    inbox: Arc<Mutex<Inbox>>,
    /// The interactive harness of a take-over (the session is appended).
    interactive: Vec<String>,
    /// The run's environment (the take-over window gets it too).
    env: Vec<(String, String)>,
}

/// The adapter.
pub struct ClaudeCodeAdapter {
    opts: ClaudeCodeOptions,
    launcher: Arc<dyn Launcher>,
    runs: Mutex<HashMap<RunId, Live>>,
    version: Mutex<Option<String>>,
    servers: Mutex<std::collections::BTreeMap<String, Vec<String>>>,
}

impl std::fmt::Debug for ClaudeCodeAdapter {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ClaudeCodeAdapter")
            .field("driver", &self.opts.driver)
            .finish_non_exhaustive()
    }
}

fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(PoisonError::into_inner)
}

/// `anthropic/claude-sonnet-5-5` → `claude-sonnet-5-5`.
#[must_use]
pub fn bare_model(model: &str) -> String {
    model.split_once('/').map_or(model, |(_, m)| m).to_owned()
}

/// A `stream-json` user line.
#[must_use]
pub fn user_line(text: &str) -> String {
    json!({ "type": "user", "message": { "role": "user", "content": [{ "type": "text", "text": text }] } })
        .to_string()
}

/// Maps `stream-json` lines to adapter events (IA §6.4); one parser per run.
#[derive(Debug, Default)]
pub struct StreamParser {
    tools: HashMap<String, (String, Value)>,
    turn: u32,
    /// The run's session (from `system/init` or `result`).
    pub session: Option<String>,
}

/// Something the adapter must act on after a line.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum After {
    /// Nothing.
    Nothing,
    /// The turn ended: send the next queued message or close stdin.
    TurnEnded,
    /// A `git commit` ran: compare `HEAD`.
    MaybeCommit,
}

fn summary(name: &str, input: &Value) -> String {
    let text = match name {
        "Bash" => input["command"].as_str().unwrap_or_default().to_owned(),
        "Edit" | "Write" | "MultiEdit" | "NotebookEdit" | "Read" => {
            input["file_path"].as_str().unwrap_or_default().to_owned()
        }
        _ => String::new(),
    };
    crate::redact::redact(&text).chars().take(120).collect()
}

impl StreamParser {
    /// One stdout line.
    #[allow(
        clippy::too_many_lines,
        reason = "one arm per stream-json message type"
    )]
    pub fn feed(&mut self, line: &str) -> (Vec<AdapterEvent>, After) {
        let Ok(v) = serde_json::from_str::<Value>(line) else {
            return (Vec::new(), After::Nothing);
        };
        let mut out = Vec::new();
        let mut after = After::Nothing;
        match (v["type"].as_str(), v["subtype"].as_str()) {
            (Some("system"), Some("init")) => {
                self.session = v["session_id"].as_str().map(str::to_owned);
                out.push(AdapterEvent::Started {
                    session: self.session.clone(),
                });
                self.turn += 1;
                out.push(AdapterEvent::TurnStarted { turn: self.turn });
            }
            (Some("assistant"), _) => {
                for block in v["message"]["content"].as_array().into_iter().flatten() {
                    match block["type"].as_str() {
                        Some("text") => {
                            let chars = block["text"].as_str().map_or(0, |t| t.chars().count());
                            out.push(AdapterEvent::AssistantText {
                                chars: u32::try_from(chars).unwrap_or(u32::MAX),
                            });
                        }
                        Some("tool_use") => {
                            let name = block["name"].as_str().unwrap_or_default().to_owned();
                            let input = block["input"].clone();
                            if let Some(id) = block["id"].as_str() {
                                self.tools
                                    .insert(id.to_owned(), (name.clone(), input.clone()));
                            }
                            out.push(AdapterEvent::ToolCall {
                                summary: summary(&name, &input),
                                name,
                            });
                        }
                        _ => {}
                    }
                }
            }
            (Some("user"), _) => {
                for block in v["message"]["content"].as_array().into_iter().flatten() {
                    if block["type"] != "tool_result" {
                        continue;
                    }
                    let id = block["tool_use_id"].as_str().unwrap_or_default();
                    let ok = block["is_error"].as_bool() != Some(true);
                    let (name, input) = self.tools.remove(id).unwrap_or_default();
                    if ok
                        && matches!(
                            name.as_str(),
                            "Edit" | "Write" | "MultiEdit" | "NotebookEdit"
                        )
                        && let Some(path) = input["file_path"]
                            .as_str()
                            .or_else(|| input["notebook_path"].as_str())
                    {
                        {
                            out.push(AdapterEvent::FileChanged {
                                path: PathBuf::from(path),
                                op: if name == "Write" {
                                    FileOp::Created
                                } else {
                                    FileOp::Modified
                                },
                            });
                        }
                    }
                    if ok
                        && name == "Bash"
                        && input["command"]
                            .as_str()
                            .is_some_and(|c| c.contains("git commit"))
                    {
                        after = After::MaybeCommit;
                    }
                    out.push(AdapterEvent::ToolResult { name, ok });
                }
            }
            (Some("result"), subtype) => {
                if let Some(s) = v["session_id"].as_str() {
                    self.session = Some(s.to_owned());
                }
                let u = &v["usage"];
                let n = |x: &Value| x.as_u64().unwrap_or(0);
                out.push(AdapterEvent::Usage(UsageSample {
                    model: String::new(),
                    input: n(&u["input_tokens"]),
                    output: n(&u["output_tokens"]),
                    cache_read: n(&u["cache_read_input_tokens"]),
                    cache_write: n(&u["cache_creation_input_tokens"]),
                }));
                let failed = v["is_error"].as_bool() == Some(true)
                    || subtype.is_some_and(|s| s != "success");
                if failed {
                    let kind = subtype.unwrap_or("error").to_owned();
                    let message = v["result"].as_str().unwrap_or(&kind).to_owned();
                    out.push(AdapterEvent::Error {
                        retryable: kind != "error_max_turns",
                        fingerprint: fingerprint(&kind, None, &message),
                        message: crate::redact::redact(&message),
                        kind,
                    });
                }
                out.push(AdapterEvent::TurnEnded { turn: self.turn });
                out.push(AdapterEvent::Idle);
                after = After::TurnEnded;
            }
            _ => {}
        }
        (out, after)
    }

    /// A message the adapter writes starts the next turn.
    pub fn next_turn(&mut self) -> AdapterEvent {
        self.turn += 1;
        AdapterEvent::TurnStarted { turn: self.turn }
    }
}

/// `HEAD` of a worktree, read as the harness user (`/srv/work` is mode 0750, owned by `agent`).
pub async fn head_of(launcher: &dyn Launcher, workdir: &Path) -> Option<String> {
    let (code, out) = launcher
        .capture(
            LaunchSpec {
                name: format!("git_head_{}", ulid::Ulid::new().to_string().to_lowercase()),
                argv: vec![
                    "git".into(),
                    "-C".into(),
                    workdir.display().to_string(),
                    "rev-parse".into(),
                    "--verify".into(),
                    "-q".into(),
                    "HEAD".into(),
                ],
                cwd: workdir.to_path_buf(),
                env: vec![("PATH".into(), "/usr/local/bin:/usr/bin:/bin".into())],
            },
            Duration::from_secs(10),
        )
        .await
        .ok()?;
    let sha = out.trim();
    (code == 0 && !sha.is_empty()).then(|| sha.to_owned())
}

impl ClaudeCodeAdapter {
    /// An adapter launching through `launcher`.
    #[must_use]
    pub fn new(opts: ClaudeCodeOptions, launcher: Arc<dyn Launcher>) -> Self {
        Self {
            opts,
            launcher,
            runs: Mutex::new(HashMap::new()),
            version: Mutex::new(None),
            servers: Mutex::new(std::collections::BTreeMap::new()),
        }
    }

    async fn detected(&self) -> Option<String> {
        if let Some(v) = lock(&self.version).clone() {
            return Some(v);
        }
        let v = match &self.opts.driver {
            Driver::Cli => version_of(&self.opts.binary).await,
            Driver::Sdk { .. } => self.opts.sdk_version.clone(),
        }?;
        *lock(&self.version) = Some(v.clone());
        Some(v)
    }

    fn table(&self) -> &'static [Compat] {
        match self.opts.driver {
            Driver::Cli => COMPAT,
            Driver::Sdk { .. } => SDK_COMPAT,
        }
    }

    /// The interactive harness of a take-over (IA §12): the CLI with the run's settings, hooks and
    /// MCP servers, without the stream protocol; `--resume <session>` is added at attach.
    #[must_use]
    pub fn interactive(&self, spec: &TaskSpec) -> Vec<String> {
        let r = &self.opts.rendered;
        let mut a: Vec<String> = vec![
            self.opts.binary.display().to_string(),
            "--setting-sources".into(),
            String::new(),
            "--settings".into(),
            r.join("settings.json").display().to_string(),
            "--mcp-config".into(),
            r.join("runs")
                .join(format!("{}.mcp.json", spec.run_id))
                .display()
                .to_string(),
            "--strict-mcp-config".into(),
            "--append-system-prompt-file".into(),
            r.join("system.md").display().to_string(),
            "--permission-mode".into(),
            self.opts.permission_mode.clone(),
            "--model".into(),
            bare_model(&spec.model),
        ];
        for dir in &spec.extra_dirs {
            a.push("--add-dir".into());
            a.push(dir.display().to_string());
        }
        a
    }

    /// The command line of a run (IA §6.4).
    #[must_use]
    pub fn argv(&self, spec: &TaskSpec) -> Vec<String> {
        let r = &self.opts.rendered;
        let mut args: Vec<String> = Vec::new();
        let mut push = |a: &str| args.push(a.to_owned());
        match &self.opts.driver {
            Driver::Cli => {
                push(&self.opts.binary.display().to_string());
                for a in [
                    "-p",
                    "--input-format",
                    "stream-json",
                    "--output-format",
                    "stream-json",
                    "--verbose",
                    // No user, project or local settings file: a repo's (or the agent's own)
                    // `disableAllHooks` would switch the policy hooks off (IA §6.4). The rendered
                    // `--settings` and managed settings still apply.
                    "--setting-sources",
                    "",
                ] {
                    push(a);
                }
            }
            Driver::Sdk { node, bridge } => {
                push(&node.display().to_string());
                push(&bridge.display().to_string());
            }
        }
        push("--model");
        push(&bare_model(&spec.model));
        if let Some(fallback) = spec
            .fallbacks
            .iter()
            .find(|m| m.starts_with("anthropic/") || !m.contains('/'))
        {
            push("--fallback-model");
            push(&bare_model(fallback));
        }
        push("--permission-mode");
        push(&self.opts.permission_mode);
        push("--max-turns");
        push(&spec.limits.max_turns.to_string());
        push("--mcp-config");
        push(
            &r.join("runs")
                .join(format!("{}.mcp.json", spec.run_id))
                .display()
                .to_string(),
        );
        push("--strict-mcp-config");
        push("--append-system-prompt-file");
        push(&r.join("system.md").display().to_string());
        push("--settings");
        // The SDK driver's hooks are the bridge's callbacks: its settings carry none, or every
        // tool would be asked twice.
        push(
            &r.join(match self.opts.driver {
                Driver::Cli => "settings.json",
                Driver::Sdk { .. } => "settings-sdk.json",
            })
            .display()
            .to_string(),
        );
        for dir in &spec.extra_dirs {
            push("--add-dir");
            push(&dir.display().to_string());
        }
        if let Some(session) = &spec.resume {
            push("--resume");
            push(session);
        }
        args
    }
}

/// `settings.json`: the hooks (IA §6.4 table) and the deny rules of §5.3.
#[must_use]
pub fn settings(agent_bin: &Path, hooks: bool) -> Value {
    // A `PreToolUse` hook that cannot start, times out or answers badly blocks the tool
    // (`onFailure: "block"`; the default lets it run). `hook` itself denies after 20 s.
    let guard = |event: &str| json!([{ "matcher": "*", "hooks": [{ "type": "command", "command": format!("{} hook {event}", agent_bin.display()), "timeout": 30, "onFailure": "block" }] }]);
    let hook = |event: &str| json!([{ "matcher": "*", "hooks": [{ "type": "command", "command": format!("{} hook {event}", agent_bin.display()), "timeout": 30 }] }]);
    let mut s = json!({
        "permissions": {
            "deny": [
                "Bash(git push --force:*)", "Bash(git push -f:*)", "Bash(git push --no-verify:*)",
                "Read(/var/lib/ever-instance-agent/**)", "Read(/etc/ever-instance-agent/**)",
                "Read(/run/ever-instance-agent/tls/**)", "Bash(curl * | sh)"
            ]
        },
        "env": { "DISABLE_AUTOUPDATER": "1", "CLAUDE_CODE_DISABLE_NONESSENTIAL_TRAFFIC": "1", "DISABLE_TELEMETRY": "1" }
    });
    if hooks {
        s["hooks"] = json!({
            "PreToolUse": guard("PreToolUse"),
            "PostToolUse": hook("PostToolUse"),
            "Stop": [{ "hooks": [{ "type": "command", "command": format!("{} hook Stop", agent_bin.display()) }] }],
            "SessionStart": [{ "hooks": [{ "type": "command", "command": format!("{} hook SessionStart", agent_bin.display()) }] }],
            "PreCompact": [{ "hooks": [{ "type": "command", "command": format!("{} hook PreCompact", agent_bin.display()) }] }],
        });
    }
    s
}

/// A run's `mcp.json`: `ever` through `mcp-serve`, every other server through `mcp-exec`
/// (decision 17), each bound to the run.
#[must_use]
pub fn mcp_config(
    agent_bin: &Path,
    servers: &std::collections::BTreeMap<String, Vec<String>>,
    run_id: &str,
    mcp_socket: &Path,
) -> Value {
    let bin = agent_bin.display().to_string();
    // The socket travels explicitly: a runtime may not pass its environment on.
    let env = json!({ "EVER_MCP_SOCKET": mcp_socket.display().to_string() });
    let mut map = serde_json::Map::new();
    map.insert(
        "ever".into(),
        json!({ "type": "stdio", "command": bin, "args": ["mcp-serve", "--run", run_id], "env": env }),
    );
    for (name, command) in servers {
        if name == "ever" {
            continue;
        }
        let mut args = vec![
            "mcp-exec".to_owned(),
            name.clone(),
            "--run".to_owned(),
            run_id.to_owned(),
            "--".to_owned(),
        ];
        args.extend(command.iter().cloned());
        map.insert(
            name.clone(),
            json!({ "type": "stdio", "command": bin, "args": args, "env": env }),
        );
    }
    json!({ "mcpServers": map })
}

fn write(path: &Path, bytes: &[u8]) -> Result<(), AdapterError> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)
            .map_err(|e| AdapterError::Spawn(format!("{}: {e}", parent.display())))?;
    }
    std::fs::write(path, bytes).map_err(|e| AdapterError::Spawn(format!("{}: {e}", path.display())))
}

#[async_trait]
#[allow(clippy::too_many_lines, reason = "the trait, method by method")]
impl RuntimeAdapter for ClaudeCodeAdapter {
    fn kind(&self) -> RuntimeKind {
        RuntimeKind::ClaudeCode
    }

    fn capabilities(&self) -> &AdapterCapabilities {
        &CAPABILITIES
    }

    async fn install(&self, release: &ReleaseCtx) -> Result<InstallReport, AdapterError> {
        let r = &self.opts.rendered;
        *lock(&self.servers) = release.mcp_servers.clone();
        let files = [
            (
                r.join("system.md"),
                release.system_prompt.clone().into_bytes(),
            ),
            (
                r.join("settings.json"),
                serde_json::to_vec_pretty(&settings(&self.opts.agent_bin, self.opts.hooks))
                    .unwrap_or_default(),
            ),
            (
                r.join("settings-sdk.json"),
                serde_json::to_vec_pretty(&settings(&self.opts.agent_bin, false))
                    .unwrap_or_default(),
            ),
        ];
        let mut report = InstallReport::default();
        for (path, bytes) in files {
            write(&path, &bytes)?;
            report.rendered.push(path);
        }
        Ok(report)
    }

    async fn start_task(&self, spec: TaskSpec) -> Result<RunHandle, AdapterError> {
        let version = self
            .detected()
            .await
            .ok_or_else(|| AdapterError::Spawn("claude is not installed".into()))?;
        if compat(self.table(), &version).is_none() {
            return Err(AdapterError::Incompatible(version));
        }
        let mut env = spec.env.clone();
        for (k, v) in [
            ("DISABLE_AUTOUPDATER", "1"),
            ("CLAUDE_CODE_DISABLE_NONESSENTIAL_TRAFFIC", "1"),
            ("DISABLE_TELEMETRY", "1"),
            ("DISABLE_ERROR_REPORTING", "1"),
        ] {
            env.push((k.to_owned(), v.to_owned()));
        }
        env.push((
            "EVER_HOOK_SOCKET".to_owned(),
            self.opts.hook_socket.display().to_string(),
        ));
        let servers = lock(&self.servers).clone();
        write(
            &self
                .opts
                .rendered
                .join("runs")
                .join(format!("{}.mcp.json", spec.run_id)),
            &serde_json::to_vec_pretty(&mcp_config(
                &self.opts.agent_bin,
                &servers,
                &spec.run_id,
                &self.opts.mcp_socket,
            ))
            .unwrap_or_default(),
        )?;
        let (harness, mut lines) = spawn(
            &*self.launcher,
            LaunchSpec {
                name: spec.run_id.clone(),
                argv: self.argv(&spec),
                cwd: spec.workdir.clone(),
                env: env.clone(),
            },
        )
        .await
        .map_err(|e| AdapterError::Spawn(format!("{e:#}")))?;
        if !harness
            .write_line(&user_line(&spec.brief.first_message))
            .await
        {
            return Err(AdapterError::Spawn(
                "the harness closed stdin at once".into(),
            ));
        }
        let (tx, rx) = mpsc::channel(512);
        let session = Arc::new(Mutex::new(spec.resume.clone()));
        let inbox: Arc<Mutex<Inbox>> = Arc::new(Mutex::new(Inbox::default()));
        let h = harness.clone();
        let sess = session.clone();
        let queue = inbox.clone();
        let launcher = self.launcher.clone();
        let workdir = spec.workdir.clone();
        let repo = workdir
            .file_name()
            .map(|n| n.to_string_lossy().replace("__", "/"))
            .unwrap_or_default();
        tokio::spawn(async move {
            let mut parser = StreamParser::default();
            let mut head = head_of(&*launcher, &workdir).await;
            while let Some(line) = lines.recv().await {
                let (events, after) = parser.feed(&line);
                if let Some(s) = &parser.session {
                    *lock(&sess) = Some(s.clone());
                }
                for e in events {
                    let _ = tx.send(e).await;
                }
                match after {
                    After::TurnEnded => {
                        let next = {
                            let mut inbox = lock(&queue);
                            if inbox.queue.is_empty() {
                                inbox.closed = true;
                            }
                            std::mem::take(&mut inbox.queue)
                        };
                        if next.is_empty() {
                            h.close_stdin().await;
                        } else {
                            for m in next {
                                if h.write_line(&user_line(&m)).await {
                                    let _ = tx.send(parser.next_turn()).await;
                                }
                            }
                        }
                    }
                    After::MaybeCommit => {
                        let now = head_of(&*launcher, &workdir).await;
                        if now.is_some() && now != head {
                            let _ = tx
                                .send(AdapterEvent::Commit {
                                    repo: repo.clone(),
                                    sha: now.clone().unwrap_or_default(),
                                    subject: String::new(),
                                })
                                .await;
                            head = now;
                        }
                    }
                    After::Nothing => {}
                }
            }
            lock(&queue).closed = true;
            let code = h.wait_exit(Duration::from_secs(30)).await.flatten();
            if code.is_some_and(|c| c != 0) {
                let tail = h.stderr_tail();
                let _ = tx
                    .send(AdapterEvent::Error {
                        kind: "exit".into(),
                        retryable: true,
                        fingerprint: fingerprint("exit", code, &tail),
                        message: tail,
                    })
                    .await;
            }
            let _ = tx.send(AdapterEvent::Exited { code, signal: None }).await;
        });
        let pid = harness.pid;
        lock(&self.runs).insert(
            spec.run_id.clone(),
            Live {
                harness,
                events: Some(rx),
                session: session.clone(),
                inbox,
                interactive: self.interactive(&spec),
                env,
            },
        );
        Ok(RunHandle {
            run_id: spec.run_id.clone(),
            pid,
            session: lock(&session).clone(),
            tmux_target: format!("run-{}:1", spec.run_id),
        })
    }

    async fn send_message(
        &self,
        run: &RunId,
        msg: RunMessage,
    ) -> Result<MessageDelivery, AdapterError> {
        let (harness, inbox) = {
            let runs = lock(&self.runs);
            let live = runs
                .get(run)
                .ok_or_else(|| AdapterError::UnknownRun(run.clone()))?;
            (live.harness.clone(), live.inbox.clone())
        };
        let mut inbox = lock(&inbox);
        if inbox.closed || harness.exited().is_some() {
            return Ok(MessageDelivery::QueuedForResume);
        }
        inbox.queue.push(msg.render());
        Ok(MessageDelivery::QueuedForTurnBoundary)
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
        let (session, interactive, env) = lock(&self.runs)
            .get(run)
            .map(|l| {
                (
                    lock(&l.session).clone(),
                    l.interactive.clone(),
                    l.env.clone(),
                )
            })
            .ok_or_else(|| AdapterError::UnknownRun(run.clone()))?;
        Ok(SessionAttach {
            tmux_socket: PathBuf::from("/run/ever-instance-agent/tmux/agent.sock"),
            target: format!("run-{run}:1"),
            takeover_cmd: (mode == AttachMode::Takeover).then(|| {
                let mut cmd = interactive;
                if let Some(s) = session {
                    cmd.push("--resume".into());
                    cmd.push(s);
                }
                cmd
            }),
            takeover_env: env,
        })
    }

    async fn stop(&self, run: &RunId, mode: StopMode) -> Result<StopOutcome, AdapterError> {
        let Some((harness, session)) = lock(&self.runs)
            .get(run)
            .map(|l| (l.harness.clone(), lock(&l.session).clone()))
        else {
            return Err(AdapterError::UnknownRun(run.clone()));
        };
        if harness.exited().is_some() {
            lock(&self.runs).remove(run);
            return Ok(StopOutcome::AlreadyExited);
        }
        harness.stop(mode).await;
        lock(&self.runs).remove(run);
        Ok(StopOutcome::Stopped { session })
    }

    async fn health(&self) -> AdapterHealth {
        let Some(version) = self.detected().await else {
            return AdapterHealth {
                ok: false,
                version: String::new(),
                compat: CompatStatus::Missing,
                detail: vec![HealthCheck {
                    name: "binary".into(),
                    ok: false,
                    detail: format!("{} not found", self.opts.binary.display()),
                }],
            };
        };
        let row = compat(self.table(), &version);
        AdapterHealth {
            ok: row.is_some(),
            compat: if row.is_some() {
                CompatStatus::Supported
            } else {
                CompatStatus::Unsupported
            },
            detail: vec![HealthCheck {
                name: "compat".into(),
                ok: row.is_some(),
                detail: row.map_or_else(
                    || format!("{version} is not in the compat table"),
                    |r| r.protocol.to_owned(),
                ),
            }],
            version,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{After, COMPAT, StreamParser, bare_model, compat, mcp_config, settings};
    use crate::adapters::AdapterEvent;

    /// The golden mapping of the recorded runs: the CLI's `stream-json` (claude 2.1.x) and the
    /// Agent SDK's messages as `ever-cc-bridge` prints them (SDK 0.3.302 over claude 2.1.302).
    #[test]
    fn a_recorded_stream_maps_to_its_golden_events() {
        for (lines, golden, session) in [
            (
                include_str!("../../tests/fixtures/claude-code/stream-json-2.1.jsonl"),
                include_str!("../../tests/fixtures/claude-code/stream-json-2.1.golden.json"),
                "5a7c0b1e-3f6d-4e2a-9b8c-1d2e3f4a5b6c",
            ),
            (
                include_str!("../../tests/fixtures/claude-code/sdk-0.3.jsonl"),
                include_str!("../../tests/fixtures/claude-code/sdk-0.3.golden.json"),
                "4a2a6454-e153-4bcb-95c9-c0ea686a1900",
            ),
        ] {
            let golden: Vec<AdapterEvent> = serde_json::from_str(golden).unwrap();
            let mut parser = StreamParser::default();
            let mut events = Vec::new();
            let mut afters = Vec::new();
            for line in lines.lines() {
                let (e, after) = parser.feed(line);
                events.extend(e);
                afters.push(after);
            }
            assert_eq!(
                events,
                golden,
                "{}",
                serde_json::to_string_pretty(&events).unwrap()
            );
            assert!(afters.contains(&After::TurnEnded));
            assert!(afters.contains(&After::MaybeCommit));
            assert_eq!(parser.session.as_deref(), Some(session));
        }
    }

    /// IA §6.4: only `PreToolUse` guards a tool, and a failing guard blocks it.
    #[test]
    fn the_guard_hook_blocks_on_failure() {
        let s = settings(
            std::path::Path::new("/usr/local/bin/ever-instance-agent"),
            true,
        );
        let guard = &s["hooks"]["PreToolUse"][0]["hooks"][0];
        assert_eq!(guard["onFailure"], "block");
        assert_eq!(
            guard["command"],
            "/usr/local/bin/ever-instance-agent hook PreToolUse"
        );
        assert!(s["hooks"]["PostToolUse"][0]["hooks"][0]["onFailure"].is_null());
        assert!(
            settings(std::path::Path::new("/x"), false)["hooks"].is_null(),
            "the SDK driver's settings carry no hooks"
        );
    }

    #[test]
    fn versions_outside_the_table_are_refused_and_configs_hold_no_secret() {
        assert!(compat(COMPAT, "2.1.302 (Claude Code)").is_some());
        assert!(compat(COMPAT, "2.2.0 (Claude Code)").is_none());
        assert!(compat(COMPAT, "1.0.99").is_none());
        assert_eq!(
            bare_model("anthropic/claude-sonnet-5-5"),
            "claude-sonnet-5-5"
        );
        let mut servers = std::collections::BTreeMap::new();
        servers.insert(
            "tracker".to_owned(),
            vec![
                "npx".to_owned(),
                "--yes".to_owned(),
                "@acme/tracker@1".to_owned(),
            ],
        );
        let cfg = mcp_config(
            std::path::Path::new("/usr/local/bin/ever-instance-agent"),
            &servers,
            "r1",
            std::path::Path::new("/run/ever-instance-agent/mcp.sock"),
        );
        assert_eq!(
            cfg["mcpServers"]["ever"]["args"],
            serde_json::json!(["mcp-serve", "--run", "r1"])
        );
        assert_eq!(cfg["mcpServers"]["tracker"]["args"][0], "mcp-exec");
        assert_eq!(
            cfg["mcpServers"]["tracker"]["env"],
            serde_json::json!({ "EVER_MCP_SOCKET": "/run/ever-instance-agent/mcp.sock" }),
            "secrets are leased at exec, never rendered"
        );
    }
}
