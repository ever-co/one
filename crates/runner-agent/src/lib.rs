//! `ever-one-runner-agent` — what runs inside every runner job (`ever-one runner`).
//!
//! 1. Checks out the project's repository (when given a clone URL) into a fresh directory.
//! 2. Starts the program (spec 001 D20: the bare `0` TUI) in a real PTY, `TERM=xterm-256color`,
//!    with **only** the job's environment — never the platform's.
//! 3. Dials the relay with its bearer token and pumps bytes: PTY output → `stdout` frames, `stdin`
//!    and `resize` frames → the PTY. A dropped connection is retried; the program keeps running.
//! 4. When the program exits it reports `exit`, then pushes changes under `.ever/` and `content/`
//!    back to the branch **as the person** (their token, their name and email) — never forced.
//!
//! The person's Git token never touches the disk or the program: the remote is stored without
//! credentials and git gets the token as an `http.extraHeader` in its own environment, only for
//! the fetch before the program starts and the push after it has exited. On Linux the agent marks
//! itself non-dumpable, so the program cannot read the agent's environment from `/proc`.

#![cfg_attr(
    test,
    allow(
        clippy::unwrap_used,
        clippy::expect_used,
        clippy::panic,
        reason = "assertions in tests are the point; a failed expect IS the test failing"
    )
)]

pub mod adopted;
pub mod artefacts;
pub mod audit;
pub mod bind;
pub mod build;
pub mod changes;
pub mod commands;
pub mod connect;
pub mod desired;
mod doctor;
pub mod edge;
pub mod engine;
pub mod facts;
pub mod follow;
pub mod identity;
pub mod inventory;
pub mod jobs;
pub mod link;
pub mod metadata;
pub mod metrics;
mod ops;
pub mod permissions;
pub mod policy;
pub mod probes;
pub mod runs;
mod scratch;
pub mod server_tasks;
pub mod site;
mod task;
pub mod uninstall;
pub mod update;
pub mod uptime_probe;
pub mod volume_archive;
pub mod volume_helper;
pub mod volumes;
pub mod workloads;

use std::collections::BTreeMap;
use std::io::{Read as _, Write as _};
use std::path::{Path, PathBuf};
use std::time::Duration;

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use ever_one_runner_api::{agent_env, relay_events};
use futures_util::{SinkExt as _, StreamExt as _};
use portable_pty::{CommandBuilder, PtySize, native_pty_system};
use serde_json::json;
use tokio::sync::mpsc;
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::tungstenite::client::IntoClientRequest as _;
use tokio_util::sync::CancellationToken;

/// How the agent runs its program.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Mode {
    /// A PTY on the relay (the console).
    Console,
    /// A command to completion, reporting to a callback (builds, `0 plugins …`).
    Task,
}

/// What the agent needs, read from its (explicit) environment.
#[derive(Debug, Clone)]
pub struct AgentConfig {
    /// Console or task.
    pub mode: Mode,
    /// Relay WebSocket URL (console mode).
    pub url: String,
    /// Callback base (task mode).
    pub callback: Option<String>,
    /// Directory uploaded as the task's artifact (task mode).
    pub artifact: Option<String>,
    /// Paths pushed back as the person (`a|b` is a group of alternatives).
    pub push_paths: Vec<String>,
    /// Install the project's dependencies before the command (task mode).
    pub install_deps: bool,
    /// Bearer token.
    pub token: String,
    /// The program and its arguments (whitespace-split; no shell).
    pub command: Vec<String>,
    /// Clone URL (with a token) — none for repositories the agent cannot reach.
    pub clone_url: Option<String>,
    /// Branch (or, when `detached`, the ref fetched).
    pub branch: String,
    /// The ref is a tag, a pull or merge request or a commit: checked out detached, never pushed.
    pub detached: bool,
    /// Push `.ever/` and `content/` back afterwards.
    pub push_back: bool,
    /// Commit author.
    pub author: Option<(String, String)>,
    /// The environment the program gets (agent variables removed).
    pub program_env: BTreeMap<String, String>,
    /// Where to work (default: a fresh temporary directory).
    pub workdir: Option<PathBuf>,
}

/// A configuration problem.
#[derive(Debug, thiserror::Error)]
pub enum AgentError {
    /// Missing or bad configuration.
    #[error("runner agent: {0}")]
    Config(String),
    /// I/O.
    #[error("runner agent: {0}")]
    Io(String),
}

impl AgentConfig {
    /// Builds the configuration from an environment map.
    ///
    /// # Errors
    /// [`AgentError::Config`] when the URL or token is missing.
    pub fn from_env(env: &BTreeMap<String, String>) -> Result<Self, AgentError> {
        let get = |k: &str| env.get(k).filter(|v| !v.is_empty()).cloned();
        let mode = match get(agent_env::MODE).as_deref() {
            None | Some("console") => Mode::Console,
            Some("task") => Mode::Task,
            Some(other) => return Err(AgentError::Config(format!("unknown mode `{other}`"))),
        };
        let callback = get(agent_env::CALLBACK);
        let url = match mode {
            Mode::Console => get(agent_env::URL)
                .ok_or_else(|| AgentError::Config(format!("{} is required", agent_env::URL)))?,
            Mode::Task => {
                if callback.is_none() {
                    return Err(AgentError::Config(format!(
                        "{} is required in task mode",
                        agent_env::CALLBACK
                    )));
                }
                get(agent_env::URL).unwrap_or_default()
            }
        };
        let token = get(agent_env::TOKEN)
            .ok_or_else(|| AgentError::Config(format!("{} is required", agent_env::TOKEN)))?;
        let command: Vec<String> = match get(agent_env::ARGV) {
            Some(json) => serde_json::from_str::<Vec<String>>(&json)
                .ok()
                .filter(|a| !a.is_empty())
                .ok_or_else(|| {
                    AgentError::Config(format!(
                        "{} is not a JSON array of strings",
                        agent_env::ARGV
                    ))
                })?,
            None => get(agent_env::COMMAND)
                .unwrap_or_else(|| "0".into())
                .split_whitespace()
                .map(str::to_owned)
                .collect(),
        };
        let branch = get(agent_env::BRANCH).unwrap_or_else(|| "main".into());
        // Nothing that reaches `git fetch` may read as an option.
        if branch.starts_with('-') {
            return Err(AgentError::Config(format!(
                "{} must not start with `-`",
                agent_env::BRANCH
            )));
        }
        let program_env = env
            .iter()
            .filter(|(k, _)| !k.starts_with("ONE_RUNNER_"))
            .map(|(k, v)| (k.clone(), v.clone()))
            .collect();
        let push_paths = get(agent_env::PUSH_PATHS)
            .map_or_else(
                || vec![".ever".to_owned(), "content".to_owned()],
                |p| p.split_whitespace().map(str::to_owned).collect(),
            )
            .into_iter()
            .filter(|p| p.split('|').all(safe_relative))
            .collect();
        Ok(Self {
            mode,
            url,
            callback,
            artifact: get(agent_env::ARTIFACT).filter(|a| safe_relative(a)),
            push_paths,
            install_deps: get(agent_env::INSTALL).is_some_and(|v| v == "1"),
            token,
            command,
            clone_url: get(agent_env::CLONE_URL),
            branch,
            detached: get(agent_env::DETACHED).is_some_and(|v| v == "1"),
            push_back: get(agent_env::PUSH_BACK).is_some_and(|v| v == "1"),
            author: get(agent_env::AUTHOR_NAME).zip(get(agent_env::AUTHOR_EMAIL)),
            program_env,
            workdir: None,
        })
    }
}

/// A path inside the checkout: relative, no `..`, no absolute or drive prefix.
fn safe_relative(p: &str) -> bool {
    !p.is_empty()
        && !p.starts_with('/')
        && !p.starts_with('\\')
        && !p.contains(':')
        && !p.split(['/', '\\']).any(|seg| seg == "..")
}

fn io(e: impl std::fmt::Display) -> AgentError {
    AgentError::Io(e.to_string())
}

/// A clone URL split into the URL git stores (no credentials) and the header that carries them.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Remote {
    url: String,
    auth: Option<String>,
}

fn split_credentials(clone_url: &str) -> Result<Remote, AgentError> {
    let mut url = url::Url::parse(clone_url)
        .map_err(|_| AgentError::Config("the clone URL is not valid".into()))?;
    let user = url.username().to_owned();
    let password = url.password().map(str::to_owned);
    let auth = match (user.as_str(), password) {
        ("", None) => None,
        (user, password) => {
            let pair = format!(
                "{}:{}",
                percent_decode(user),
                percent_decode(password.as_deref().unwrap_or_default())
            );
            Some(format!("AUTHORIZATION: basic {}", STANDARD.encode(pair)))
        }
    };
    let _ = url.set_username("");
    let _ = url.set_password(None);
    Ok(Remote {
        url: url.to_string(),
        auth,
    })
}

fn percent_decode(s: &str) -> String {
    url::form_urlencoded::parse(format!("x={s}").as_bytes())
        .next()
        .map(|(_, v)| v.into_owned())
        .unwrap_or_default()
}

/// Runs git with only the job's environment. `auth` is passed through git's environment-config
/// (never on the command line, which every user can read, and never into `.git/config`).
async fn git(
    dir: &Path,
    args: &[&str],
    env: &BTreeMap<String, String>,
    auth: Option<&str>,
) -> Result<String, AgentError> {
    let mut command = tokio::process::Command::new("git");
    command
        .args(args)
        .current_dir(dir)
        .env_clear()
        .envs(minimal_env(env))
        .env("GIT_TERMINAL_PROMPT", "0");
    if let Some(header) = auth {
        command
            .env("GIT_CONFIG_COUNT", "1")
            .env("GIT_CONFIG_KEY_0", "http.extraHeader")
            .env("GIT_CONFIG_VALUE_0", header);
    }
    let out = command.output().await.map_err(io)?;
    if out.status.success() {
        Ok(String::from_utf8_lossy(&out.stdout).into_owned())
    } else {
        // Never echo git's output: a remote error can quote the request.
        Err(AgentError::Io(format!(
            "git {} failed",
            args.first().unwrap_or(&"")
        )))
    }
}

/// PATH/HOME/locale so programs can start, plus the job's own variables.
fn minimal_env(job: &BTreeMap<String, String>) -> BTreeMap<String, String> {
    let mut env: BTreeMap<String, String> = [
        "PATH",
        "HOME",
        "USERPROFILE",
        "SYSTEMROOT",
        "TEMP",
        "TMP",
        "LANG",
    ]
    .iter()
    .filter_map(|k| std::env::var(k).ok().map(|v| ((*k).to_owned(), v)))
    .collect();
    env.extend(job.clone());
    env
}

/// Clones the repository into `dir` (shallow, the given branch): `cloned`, or `no-repository`
/// when the job has no clone URL.
async fn checkout(cfg: &AgentConfig, dir: &Path) -> Result<&'static str, AgentError> {
    let Some(clone_url) = &cfg.clone_url else {
        return Ok("no-repository");
    };
    let remote = split_credentials(clone_url)?;
    tokio::fs::create_dir_all(dir).await.map_err(io)?;
    git(dir, &["init", "-q"], &cfg.program_env, None).await?;
    git(
        dir,
        &["remote", "add", "origin", &remote.url],
        &cfg.program_env,
        None,
    )
    .await?;
    // A branch by its full name: a bare `x` would also match `refs/x` or a tag `x` first.
    let fetch = if cfg.detached {
        cfg.branch.clone()
    } else {
        format!("refs/heads/{}", cfg.branch)
    };
    git(
        dir,
        &["fetch", "-q", "--depth", "1", "origin", &fetch],
        &cfg.program_env,
        remote.auth.as_deref(),
    )
    .await?;
    let checkout: &[&str] = if cfg.detached {
        &["checkout", "-q", "--detach", "FETCH_HEAD"]
    } else {
        &["checkout", "-q", "-B", &cfg.branch, "FETCH_HEAD"]
    };
    git(dir, checkout, &cfg.program_env, None).await?;
    Ok("cloned")
}

/// Pushes HEAD to the tracked branch as the person (never forced: a rejected push is reported).
async fn push_head(cfg: &AgentConfig, dir: &Path, remote: &Remote) -> Result<(), AgentError> {
    git(
        dir,
        &[
            "push",
            "-q",
            "origin",
            &format!("HEAD:refs/heads/{}", cfg.branch),
        ],
        &cfg.program_env,
        remote.auth.as_deref(),
    )
    .await
    .map(|_| ())
}

/// Whether `path` is tracked in the checkout.
async fn tracked(cfg: &AgentConfig, dir: &Path, path: &str) -> bool {
    git(
        dir,
        &["ls-files", "--error-unmatch", "--", path],
        &cfg.program_env,
        None,
    )
    .await
    .is_ok()
}

/// Whether `path` exists and the project does not ignore it.
async fn addable(cfg: &AgentConfig, dir: &Path, path: &str) -> bool {
    dir.join(path).exists()
        && git(
            dir,
            &["check-ignore", "-q", "--", path],
            &cfg.program_env,
            None,
        )
        .await
        .is_err()
}

/// The push paths to commit in this checkout. A path counts when it is tracked, or present and
/// not ignored; a path the checkout does not have is left out, since naming it would make
/// `git add` fail. In a group of alternatives (`pnpm-lock.yaml|package-lock.json|…`), only the
/// tracked members count when there are any, so a project that tracks one lockfile never gains a
/// second; with none tracked, the ones present count.
///
/// A group where the project tracks one member and another one appeared (an npm lockfile next
/// to a tracked `bun.lock`) is refused: the tracked lockfile no longer matches `package.json`,
/// and pushing either half would leave the repository unable to install.
async fn present_paths(cfg: &AgentConfig, dir: &Path) -> Result<Vec<String>, AgentError> {
    let mut out = Vec::new();
    for entry in &cfg.push_paths {
        let members: Vec<&str> = entry.split('|').collect();
        let mut kept = Vec::new();
        for m in &members {
            if tracked(cfg, dir, m).await {
                kept.push((*m).to_owned());
            }
        }
        if kept.is_empty() || members.len() == 1 {
            for m in &members {
                if !kept.iter().any(|k| k == m) && addable(cfg, dir, m).await {
                    kept.push((*m).to_owned());
                }
            }
        } else {
            for m in &members {
                if !kept.iter().any(|k| k == m) && addable(cfg, dir, m).await {
                    return Err(AgentError::Io(format!(
                        "`{m}` appeared next to the tracked `{}`: the change used another \
                         package manager than the project's, so nothing was pushed",
                        kept.join("`, `")
                    )));
                }
            }
        }
        out.extend(kept);
    }
    Ok(out)
}

/// Every path a push may concern, group members included (for `status` and `diff`, where a path
/// that matches nothing is harmless).
fn all_paths(cfg: &AgentConfig) -> Vec<&str> {
    cfg.push_paths.iter().flat_map(|p| p.split('|')).collect()
}

/// Pushes what the session taught (`.ever/`, `content/`) back as the person. Only those paths
/// are committed, whatever else the program staged.
async fn push_back(cfg: &AgentConfig, dir: &Path) -> Result<&'static str, AgentError> {
    // A detached ref (a tag, a pull request, a commit) has no branch of ours to push to.
    let Some(clone_url) = cfg
        .clone_url
        .as_deref()
        .filter(|_| cfg.push_back && !cfg.detached)
    else {
        return Ok("disabled");
    };
    let remote = split_credentials(clone_url)?;
    if cfg.push_paths.is_empty() {
        return Ok("disabled");
    }
    let present = present_paths(cfg, dir).await?;
    let paths: Vec<&str> = present.iter().map(String::as_str).collect();
    let changed = if paths.is_empty() {
        String::new()
    } else {
        let mut status_args = vec!["status", "--porcelain", "--"];
        status_args.extend(&paths);
        git(dir, &status_args, &cfg.program_env, None).await?
    };
    if changed.trim().is_empty() {
        // A commit an earlier save made but could not push is still owed (R64): push it, but only
        // when the push paths really differ from the remote (the program's own commits elsewhere
        // are not a reason to push). Every path counts here, including one the commit deleted.
        let base = format!("origin/{}", cfg.branch);
        let mut diff_args = vec!["diff", "--quiet", base.as_str(), "HEAD", "--"];
        diff_args.extend(all_paths(cfg));
        if git(dir, &diff_args, &cfg.program_env, None).await.is_ok() {
            return Ok("nothing-to-commit");
        }
        push_head(cfg, dir, &remote).await?;
        return Ok("pushed");
    }
    let (name, email) = cfg
        .author
        .clone()
        .unwrap_or_else(|| ("Ever One console".into(), "console@ever-zero.com".into()));
    let mut add_args = vec!["add", "-A", "--"];
    add_args.extend(&paths);
    git(dir, &add_args, &cfg.program_env, None).await?;
    let user_name = format!("user.name={name}");
    let user_email = format!("user.email={email}");
    let message = if cfg.mode == Mode::Task {
        "chore(ever): apply an Ever One change"
    } else {
        "chore(ever): sync console-taught .ever/ data"
    };
    let mut commit_args = vec![
        "-c",
        &user_name,
        "-c",
        &user_email,
        "commit",
        "-q",
        "-m",
        message,
        "--",
    ];
    commit_args.extend(&paths);
    git(dir, &commit_args, &cfg.program_env, None).await?;
    push_head(cfg, dir, &remote).await?;
    Ok("pushed")
}

/// On Linux, makes this process non-dumpable: `/proc/<pid>/environ` (which holds the agent's
/// token and the clone URL) becomes unreadable to the program it starts, though both run as the
/// same user.
pub fn harden_process() {
    #[cfg(target_os = "linux")]
    if let Err(e) = nix::sys::prctl::set_dumpable(false) {
        tracing::warn!(error = %e, "runner agent: could not mark the process non-dumpable");
    }
}

/// A job event for the relay (R60; names in [`relay_events`]). Its facts never carry file
/// contents, credentials or git's own messages.
///
/// Sent as `{"kind":"log","entry":<name>,"data":{…}}`, the note every relay reads: a relay from
/// before R60 drops the new carrier, and this agent can be newer than the platform it dials (a
/// rolling deploy, a BYO server). The relay hands browsers the R60 shape, a JSON-string `data`
/// `{"name","data"}`. Send that shape directly once every relay reads it.
fn event(name: &str, data: &serde_json::Value) -> String {
    json!({ "kind": "log", "entry": name, "data": data }).to_string()
}

enum ToPty {
    Input(Vec<u8>),
    Resize(u16, u16),
}

/// Runs a job to completion. Returns the program's exit code.
///
/// # Errors
/// [`AgentError`] when the PTY cannot start; relay outages are retried, not errors.
pub async fn run(cfg: AgentConfig) -> Result<i32, AgentError> {
    Box::pin(run_until(cfg, CancellationToken::new())).await
}

/// [`run`], killing the program when `cancel` fires (the runner was told to end the job).
///
/// # Errors
/// As [`run`].
#[allow(
    clippy::too_many_lines,
    reason = "one linear lifecycle: checkout, spawn, pump, push back"
)]
pub async fn run_until(cfg: AgentConfig, cancel: CancellationToken) -> Result<i32, AgentError> {
    harden_process();
    // A fresh directory per job, removed afterwards: two sessions (in-process runners share the
    // server's process) must never share a checkout.
    let (workdir, owned) = match &cfg.workdir {
        Some(d) => (d.clone(), false),
        None => (
            std::env::temp_dir().join(format!("ever-one-console-{}", ulid::Ulid::new())),
            true,
        ),
    };
    if cfg.mode == Mode::Task {
        let code = task::run(&cfg, &workdir, cancel).await;
        if owned {
            let _ = tokio::fs::remove_dir_all(&workdir).await;
        }
        return code;
    }
    let checkout_result = checkout(&cfg, &workdir).await;
    tokio::fs::create_dir_all(&workdir).await.map_err(io)?;

    let (to_relay_tx, mut to_relay_rx) = mpsc::channel::<String>(1024);
    // R60: the checkout's outcome, before the program starts, so the page can show an actionable
    // state. The error frame stays for terminals that show only that.
    let _ = to_relay_tx
        .send(event(
            relay_events::CHECKOUT,
            &match &checkout_result {
                Ok(result) => json!({ "ok": true, "result": result }),
                Err(_) => json!({ "ok": false, "result": "failed" }),
            },
        ))
        .await;
    let checkout_error = checkout_result.err();
    if let Some(e) = &checkout_error {
        let _ = to_relay_tx
            .send(json!({ "kind": "error", "message": format!("could not check out the repository: {e}") }).to_string())
            .await;
    }

    // ── the PTY ────────────────────────────────────────────────────────────
    let pty = native_pty_system();
    let pair = pty
        .openpty(PtySize {
            rows: 24,
            cols: 80,
            pixel_width: 0,
            pixel_height: 0,
        })
        .map_err(io)?;
    let program = cfg.command.first().cloned().unwrap_or_else(|| "0".into());
    let mut cmd = CommandBuilder::new(&program);
    cmd.args(cfg.command.iter().skip(1));
    cmd.cwd(&workdir);
    cmd.env_clear();
    for (k, v) in minimal_env(&cfg.program_env) {
        cmd.env(k, v);
    }
    cmd.env("TERM", "xterm-256color");
    cmd.env("EVER_FORCE_CONSOLE", "1");
    let mut child = match pair.slave.spawn_command(cmd) {
        Ok(child) => child,
        Err(e) => {
            let _ = to_relay_tx
                .send(json!({ "kind": "error", "message": format!("could not start `{program}`: {e}") }).to_string())
                .await;
            let _ = to_relay_tx
                .send(json!({ "kind": "exit", "code": 127, "reason": "crashed" }).to_string())
                .await;
            drop(to_relay_tx);
            relay_loop(&cfg, &mut to_relay_rx, None, None, None, None).await;
            return Ok(127);
        }
    };
    drop(pair.slave);
    let mut killer = child.clone_killer();
    let kill_on_cancel = cancel.clone();
    let mut cancel_killer = child.clone_killer();
    tokio::spawn(async move {
        kill_on_cancel.cancelled().await;
        let _ = cancel_killer.kill();
    });
    let mut reader = pair.master.try_clone_reader().map_err(io)?;
    let mut writer = pair.master.take_writer().map_err(io)?;
    let master = pair.master;

    // PTY output → frames (a blocking thread; PTYs are blocking file handles).
    let out_tx = to_relay_tx.clone();
    let reader_thread = std::thread::spawn(move || {
        let mut buf = [0_u8; 16 * 1024];
        loop {
            match reader.read(&mut buf) {
                Ok(0) | Err(_) => break,
                Ok(n) => {
                    let frame =
                        json!({ "kind": "stdout", "data": STANDARD.encode(&buf[..n]) }).to_string();
                    if out_tx.blocking_send(frame).is_err() {
                        break;
                    }
                }
            }
        }
    });

    // Frames → PTY.
    let (to_pty_tx, mut to_pty_rx) = mpsc::channel::<ToPty>(1024);
    let writer_thread = std::thread::spawn(move || {
        while let Some(msg) = to_pty_rx.blocking_recv() {
            match msg {
                ToPty::Input(bytes) => {
                    if writer.write_all(&bytes).is_err() {
                        break;
                    }
                    let _ = writer.flush();
                }
                ToPty::Resize(cols, rows) => {
                    let _ = master.resize(PtySize {
                        rows,
                        cols,
                        pixel_width: 0,
                        pixel_height: 0,
                    });
                }
            }
        }
    });

    // Exit watcher: the code only. The exit frame follows the push-back, so the browser hears how
    // the push went before the session ends (R64).
    let (exit_code_tx, exit_code_rx) = tokio::sync::oneshot::channel::<i32>();
    std::thread::spawn(move || {
        let code = child
            .wait()
            .map_or(1, |s| i32::try_from(s.exit_code()).unwrap_or(1));
        // Let the reader drain the last output before the exit frame.
        std::thread::sleep(Duration::from_millis(150));
        let _ = exit_code_tx.send(code);
    });
    let finish_tx = to_relay_tx.clone();
    // Console v2 (spec 008): ops the relay let through take effect here, one at a time. A teaching
    // verb edits the checkout; each op answers with control messages.
    let (ops_tx, mut ops_rx) = mpsc::channel::<serde_json::Value>(64);
    let ops_out = to_relay_tx.clone();
    let ops_pty = to_pty_tx.clone();
    let session = session_id(&cfg.url);
    // R64: a writable viewer's "save" pushes back mid-session. One push-back at a time: a save
    // still running when the program exits finishes before the final one starts. An op edits
    // the checkout under the same turn, so no push commits a file half written; once the
    // program has exited, ops are answered and change nothing (the final push-back is under way).
    let pushing = tokio::sync::Mutex::new(());
    let exited = std::sync::atomic::AtomicBool::new(false);
    let operator = async {
        while let Some(op) = ops_rx.recv().await {
            let effect = {
                let _turn = pushing.lock().await;
                if exited.load(std::sync::atomic::Ordering::SeqCst) {
                    ops::too_late(&op, &session)
                } else {
                    ops::apply(&op, &workdir, &session).await
                }
            };
            if let Some(keys) = effect.keys {
                let _ = ops_pty.send(ToPty::Input(keys)).await;
            }
            for message in effect.controls {
                let frame = json!({ "kind": "control", "message": message }).to_string();
                if ops_out.send(frame).await.is_err() {
                    break;
                }
            }
        }
        // Its senders go with it: the PTY writer ends only once every sender is gone.
        drop(ops_out);
        drop(ops_pty);
    };
    let (save_tx, mut save_rx) = mpsc::channel::<()>(1);
    let save_out = to_relay_tx.clone();
    drop(to_relay_tx);
    let saver = async {
        while save_rx.recv().await.is_some() {
            if checkout_error.is_some() {
                // Always answered, so the page never waits on a save that cannot run.
                let note = event(
                    relay_events::SAVE,
                    &json!({ "ok": false, "result": "no-checkout" }),
                );
                if save_out.send(note).await.is_err() {
                    break;
                }
                continue;
            }
            let _turn = pushing.lock().await;
            let note = match push_back(&cfg, &workdir).await {
                Ok(result) => {
                    tracing::info!(%result, "save");
                    event(relay_events::SAVE, &json!({ "ok": true, "result": result }))
                }
                Err(e) => {
                    tracing::warn!(error = %e, "save failed");
                    event(relay_events::SAVE, &json!({ "ok": false }))
                }
            };
            if save_out.send(note).await.is_err() {
                break;
            }
        }
        drop(save_out);
    };
    let finish = async {
        let code = exit_code_rx.await.unwrap_or(1);
        exited.store(true, std::sync::atomic::Ordering::SeqCst);
        if checkout_error.is_none() {
            let _turn = pushing.lock().await;
            let note = match push_back(&cfg, &workdir).await {
                Ok(result) => {
                    tracing::info!(%result, "push-back");
                    event(
                        relay_events::PUSH_BACK,
                        &json!({ "ok": true, "result": result }),
                    )
                }
                Err(e) => {
                    // The detail stays in this log: git's messages can carry the remote URL.
                    tracing::warn!(error = %e, "push-back failed");
                    event(relay_events::PUSH_BACK, &json!({ "ok": false }))
                }
            };
            let _ = finish_tx.send(note).await;
        }
        let reason = if code == 0 { "completed" } else { "crashed" };
        let _ = finish_tx
            .send(json!({ "kind": "exit", "code": code, "reason": reason }).to_string())
            .await;
        drop(finish_tx);
        code
    };
    let ((), code, (), ()) = tokio::join!(
        relay_loop(
            &cfg,
            &mut to_relay_rx,
            Some(to_pty_tx),
            Some(save_tx),
            Some(ops_tx),
            Some(&mut killer)
        ),
        finish,
        saver,
        operator
    );
    let _ = reader_thread.join();
    let _ = writer_thread.join();
    if owned {
        let _ = tokio::fs::remove_dir_all(&workdir).await;
    }
    Ok(code)
}

/// The console session's id: the last segment of the relay URL's path (`…/rt/console/<id>`).
fn session_id(url: &str) -> String {
    url.split('?')
        .next()
        .unwrap_or_default()
        .trim_end_matches('/')
        .rsplit('/')
        .next()
        .unwrap_or_default()
        .to_owned()
}

/// Pumps frames between the job and the relay until the job's output ends, reconnecting when the
/// relay drops (output produced meanwhile waits in the bounded channel).
#[allow(
    clippy::too_many_lines,
    reason = "connect, resend, pump, give up: one reconnect loop read top to bottom"
)]
async fn relay_loop(
    cfg: &AgentConfig,
    out: &mut mpsc::Receiver<String>,
    to_pty: Option<mpsc::Sender<ToPty>>,
    save: Option<mpsc::Sender<()>>,
    ops: Option<mpsc::Sender<serde_json::Value>>,
    mut killer: Option<&mut Box<dyn portable_pty::ChildKiller + Send + Sync>>,
) {
    let mut pending: Option<String> = None;
    let mut backoff = Duration::from_millis(250);
    let mut give_up_at = tokio::time::Instant::now() + Duration::from_secs(300);
    loop {
        let Ok(mut request) = cfg.url.as_str().into_client_request() else {
            tracing::error!("runner agent: the relay URL is not valid");
            return;
        };
        if let Ok(v) = format!("Bearer {}", cfg.token).parse() {
            request.headers_mut().insert("authorization", v);
        }
        let socket = match tokio_tungstenite::connect_async(request).await {
            Ok((socket, _)) => socket,
            // The relay refused this token: the session is over. Retrying would only wait.
            Err(tokio_tungstenite::tungstenite::Error::Http(response))
                if response.status().as_u16() == 401 =>
            {
                tracing::info!("runner agent: the relay closed this session");
                abandon(out, killer);
                return;
            }
            Err(e) => {
                if tokio::time::Instant::now() > give_up_at {
                    tracing::error!(error = %e, "runner agent: relay unreachable; giving up");
                    abandon(out, killer);
                    return;
                }
                tokio::time::sleep(backoff).await;
                backoff = (backoff * 2).min(Duration::from_secs(5));
                continue;
            }
        };
        backoff = Duration::from_millis(250);
        give_up_at = tokio::time::Instant::now() + Duration::from_secs(300);
        let (mut tx, mut rx) = socket.split();
        if let Some(frame) = pending.take() {
            let is_exit = frame.contains("\"kind\":\"exit\"");
            if tx.send(Message::Text(frame.clone().into())).await.is_err() {
                pending = Some(frame);
                continue;
            }
            // The exit frame was the one waiting: nothing more to send.
            if is_exit {
                let _ = tx.send(Message::Close(None)).await;
                return;
            }
        }
        // The relay judges liveness by what we send: ping it even while the program is quiet.
        let mut heartbeat = tokio::time::interval(Duration::from_secs(20));
        heartbeat.tick().await;
        let finished = loop {
            tokio::select! {
                _ = heartbeat.tick() => {
                    if tx.send(Message::Ping(Vec::new().into())).await.is_err() {
                        break false;
                    }
                }
                next = out.recv() => match next {
                    Some(frame) => {
                        let is_exit = frame.contains("\"kind\":\"exit\"");
                        if tx.send(Message::Text(frame.clone().into())).await.is_err() {
                            pending = Some(frame);
                            break false;
                        }
                        if is_exit {
                            break true;
                        }
                    }
                    None => break true,
                },
                incoming = rx.next() => match incoming {
                    Some(Ok(Message::Text(text))) => {
                        let Ok(v) = serde_json::from_str::<serde_json::Value>(&text) else { continue };
                        let Some(pty) = &to_pty else { continue };
                        match v.get("kind").and_then(|k| k.as_str()) {
                            Some("stdin") => {
                                if let Some(bytes) = v.get("data").and_then(|d| d.as_str()).and_then(|d| STANDARD.decode(d).ok()) {
                                    let _ = pty.send(ToPty::Input(bytes)).await;
                                }
                            }
                            Some("resize") => {
                                let dim = |k: &str| v.get(k).and_then(serde_json::Value::as_u64).and_then(|n| u16::try_from(n).ok());
                                if let (Some(c), Some(r)) = (dim("cols"), dim("rows")) {
                                    let _ = pty.send(ToPty::Resize(c, r)).await;
                                }
                            }
                            // A save already waiting is enough: a second press adds nothing.
                            Some("save") => {
                                if let Some(save) = &save {
                                    let _ = save.try_send(());
                                }
                            }
                            // A console v2 op the relay let through (spec 008). A full queue (64
                            // ops behind) drops it; the page sends a new op with a new id.
                            Some("op") => {
                                if let (Some(ops), Some(op)) = (&ops, v.get("op"))
                                    && ops.try_send(op.clone()).is_err()
                                {
                                    tracing::warn!("runner agent: console op dropped (queue full)");
                                }
                            }
                            // The platform ended the session: stop the program, then keep pumping
                            // until its exit frame has gone out.
                            Some("exit") => {
                                if let Some(k) = killer.as_mut() {
                                    let _ = k.kill();
                                }
                            }
                            _ => {}
                        }
                    }
                    Some(Ok(Message::Close(_)) | Err(_)) | None => break false,
                    Some(Ok(_)) => {}
                },
            }
        };
        if finished {
            let _ = tx.send(Message::Close(None)).await;
            return;
        }
    }
}

/// Gives up on the relay: the program is stopped, and the output channel is closed and drained
/// so nothing still writing to it (the PTY reader, the push-back report) can block.
fn abandon(
    out: &mut mpsc::Receiver<String>,
    killer: Option<&mut Box<dyn portable_pty::ChildKiller + Send + Sync>>,
) {
    if let Some(k) = killer {
        let _ = k.kill();
    }
    out.close();
    while out.try_recv().is_ok() {}
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use super::AgentConfig;

    #[tokio::test]
    async fn a_project_that_tracks_one_lockfile_never_gains_another() {
        let dir = std::env::temp_dir().join(format!("one-paths-{}", ulid::Ulid::new()));
        std::fs::create_dir_all(&dir).unwrap();
        let env: BTreeMap<String, String> = [
            ("ONE_RUNNER_TOKEN", "t"),
            ("ONE_RUNNER_MODE", "task"),
            ("ONE_RUNNER_CALLBACK", "http://127.0.0.1:9/cb"),
            (
                "ONE_RUNNER_PUSH_PATHS",
                "ever.yml package.json pnpm-lock.yaml|package-lock.json|bun.lock",
            ),
        ]
        .into_iter()
        .map(|(k, v)| (k.to_owned(), v.to_owned()))
        .collect();
        let cfg = AgentConfig::from_env(&env).unwrap();
        let git = |args: &[&str]| {
            assert!(
                std::process::Command::new("git")
                    .args(args)
                    .current_dir(&dir)
                    .output()
                    .unwrap()
                    .status
                    .success(),
                "git {args:?}"
            );
        };
        git(&["init", "-q"]);
        std::fs::write(dir.join("package.json"), "{}").unwrap();
        std::fs::write(dir.join("bun.lock"), "").unwrap();
        git(&["add", "package.json", "bun.lock"]);
        // ever.yml does not exist; the tracked lockfile is the group's member.
        assert_eq!(
            super::present_paths(&cfg, &dir).await.unwrap(),
            ["package.json", "bun.lock"]
        );
        // npm wrote a lockfile of its own next to the tracked one: refused, nothing pushed.
        std::fs::write(dir.join("package-lock.json"), "{}").unwrap();
        assert!(super::present_paths(&cfg, &dir).await.is_err());
        // With no lockfile tracked, a new one is the project's first.
        git(&["rm", "-q", "--cached", "bun.lock"]);
        std::fs::remove_file(dir.join("bun.lock")).unwrap();
        assert_eq!(
            super::present_paths(&cfg, &dir).await.unwrap(),
            ["package.json", "package-lock.json"]
        );
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn notes_keep_the_shape_every_relay_reads() {
        let frame: serde_json::Value = serde_json::from_str(&super::event(
            ever_one_runner_api::relay_events::PUSH_BACK,
            &serde_json::json!({ "ok": true, "result": "disabled" }),
        ))
        .unwrap();
        // Readers before writers: relays older than R60 take only this; newer ones turn it into
        // the R60 carrier for browsers (`agent_notes_are_normalized`, and the e2e reads it).
        assert_eq!(
            frame,
            serde_json::json!({ "kind": "log", "entry": "push-back",
                                "data": { "ok": true, "result": "disabled" } })
        );
    }

    #[tokio::test]
    async fn no_clone_url_is_no_repository() {
        let env: BTreeMap<String, String> = [
            ("ONE_RUNNER_URL", "ws://x/rt/console/1?role=runner"),
            ("ONE_RUNNER_TOKEN", "t"),
        ]
        .into_iter()
        .map(|(k, v)| (k.to_owned(), v.to_owned()))
        .collect();
        let cfg = AgentConfig::from_env(&env).unwrap();
        let dir = std::env::temp_dir().join(format!("one-nocheckout-{}", ulid::Ulid::new()));
        assert_eq!(super::checkout(&cfg, &dir).await.unwrap(), "no-repository");
        assert!(!dir.exists(), "nothing is cloned");
    }

    #[test]
    fn the_program_never_sees_agent_variables() {
        let env: BTreeMap<String, String> = [
            ("ONE_RUNNER_URL", "ws://x/rt/console/1?role=runner"),
            ("ONE_RUNNER_TOKEN", "secret"),
            ("ONE_RUNNER_COMMAND", "0 --flag"),
            ("OPENROUTER_API_KEY", "k"),
        ]
        .into_iter()
        .map(|(k, v)| (k.to_owned(), v.to_owned()))
        .collect();
        let cfg = AgentConfig::from_env(&env).unwrap();
        assert_eq!(cfg.command, ["0", "--flag"]);
        assert!(cfg.program_env.contains_key("OPENROUTER_API_KEY"));
        assert!(!cfg.program_env.keys().any(|k| k.starts_with("ONE_RUNNER_")));
        assert!(AgentConfig::from_env(&BTreeMap::new()).is_err());
    }

    #[test]
    fn the_program_keeps_its_identity_variables() {
        // Spec 009: the program (`0`, and the `0 ui` beside it) asks who it runs as with these;
        // only the agent's own ONE_RUNNER_* are kept from it.
        let env: BTreeMap<String, String> = [
            ("ONE_RUNNER_URL", "ws://x/rt/console/1?role=runner"),
            ("ONE_RUNNER_TOKEN", "secret"),
            (
                ever_one_runner_api::program_env::AUTH_URL,
                "https://one-app.ever.co",
            ),
            (ever_one_runner_api::program_env::AUTH_TOKEN, "onej_x"),
        ]
        .into_iter()
        .map(|(k, v)| (k.to_owned(), v.to_owned()))
        .collect();
        let cfg = AgentConfig::from_env(&env).unwrap();
        assert_eq!(
            cfg.program_env.get("EVER_AUTH_URL").map(String::as_str),
            Some("https://one-app.ever.co")
        );
        assert_eq!(
            cfg.program_env.get("EVER_AUTH_TOKEN").map(String::as_str),
            Some("onej_x")
        );
        assert!(!cfg.program_env.contains_key("ONE_RUNNER_TOKEN"));
    }

    #[test]
    fn task_mode_needs_a_callback_and_keeps_paths_inside() {
        let env = |pairs: &[(&str, &str)]| -> BTreeMap<String, String> {
            pairs
                .iter()
                .map(|(k, v)| ((*k).to_owned(), (*v).to_owned()))
                .collect()
        };
        assert!(
            AgentConfig::from_env(&env(&[
                ("ONE_RUNNER_MODE", "task"),
                ("ONE_RUNNER_TOKEN", "t")
            ]))
            .is_err()
        );
        let cfg = AgentConfig::from_env(&env(&[
            ("ONE_RUNNER_MODE", "task"),
            ("ONE_RUNNER_TOKEN", "t"),
            ("ONE_RUNNER_CALLBACK", "http://x/v1/tasks/1"),
            ("ONE_RUNNER_ARTIFACT", "../etc"),
            ("ONE_RUNNER_PUSH_PATHS", "ever.yml ../x /abs"),
        ]))
        .unwrap();
        assert_eq!(cfg.mode, super::Mode::Task);
        assert_eq!(cfg.artifact, None);
        assert_eq!(cfg.push_paths, ["ever.yml"]);
    }

    #[test]
    fn credentials_never_reach_the_stored_remote() {
        let remote =
            super::split_credentials("https://x-access-token:ghu_abc%2B1@github.com/acme/site.git")
                .unwrap();
        assert_eq!(remote.url, "https://github.com/acme/site.git");
        let header = remote.auth.unwrap();
        let b64 = header.strip_prefix("AUTHORIZATION: basic ").unwrap();
        let decoded = {
            use base64::Engine as _;
            base64::engine::general_purpose::STANDARD
                .decode(b64)
                .unwrap()
        };
        assert_eq!(decoded, b"x-access-token:ghu_abc+1");
        let plain = super::split_credentials("https://github.com/acme/site.git").unwrap();
        assert_eq!(plain.auth, None);
    }
    /// Per-ref previews (spec 012): a tag, a pull request or a commit is checked out detached,
    /// and nothing is ever pushed from it.
    #[tokio::test]
    async fn non_branch_refs_check_out_detached_and_never_push() {
        let root = std::env::temp_dir().join(format!("one-detached-{}", ulid::Ulid::new()));
        let (origin, work) = (root.join("origin"), root.join("work"));
        std::fs::create_dir_all(&origin).unwrap();
        let git = |dir: &std::path::Path, args: &[&str]| {
            let out = std::process::Command::new("git")
                .args(args)
                .current_dir(dir)
                .output()
                .unwrap();
            assert!(out.status.success(), "git {args:?}");
            String::from_utf8_lossy(&out.stdout).trim().to_owned()
        };
        git(&origin, &["init", "-q"]);
        std::fs::write(origin.join("README.md"), "v1").unwrap();
        git(&origin, &["add", "README.md"]);
        git(
            &origin,
            &[
                "-c",
                "user.name=t",
                "-c",
                "user.email=t@example.com",
                "commit",
                "-qm",
                "v1",
            ],
        );
        git(&origin, &["tag", "v1"]);
        let url = url::Url::from_directory_path(&origin).unwrap().to_string();
        let env: BTreeMap<String, String> = [
            ("ONE_RUNNER_TOKEN", "t"),
            ("ONE_RUNNER_MODE", "task"),
            ("ONE_RUNNER_CALLBACK", "http://127.0.0.1:9/cb"),
            ("ONE_RUNNER_CLONE_URL", url.as_str()),
            ("ONE_RUNNER_BRANCH", "refs/tags/v1"),
            ("ONE_RUNNER_DETACHED", "1"),
            ("ONE_RUNNER_PUSH_BACK", "1"),
        ]
        .into_iter()
        .map(|(k, v)| (k.to_owned(), v.to_owned()))
        .collect();
        let cfg = AgentConfig::from_env(&env).unwrap();
        assert!(cfg.detached);
        assert_eq!(super::checkout(&cfg, &work).await.unwrap(), "cloned");
        assert_eq!(
            std::fs::read_to_string(work.join("README.md")).unwrap(),
            "v1"
        );
        let symbolic = std::process::Command::new("git")
            .args(["symbolic-ref", "-q", "HEAD"])
            .current_dir(&work)
            .status()
            .unwrap();
        assert!(!symbolic.success(), "HEAD is detached, on no branch");
        std::fs::create_dir_all(work.join(".ever")).unwrap();
        std::fs::write(work.join(".ever").join("taught.yml"), "a: 1").unwrap();
        assert_eq!(super::push_back(&cfg, &work).await.unwrap(), "disabled");
        assert_eq!(
            git(&origin, &["tag", "--list"]),
            "v1",
            "the origin is untouched"
        );
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn a_ref_starting_with_a_dash_is_refused() {
        let env: BTreeMap<String, String> = [
            ("ONE_RUNNER_URL", "ws://x/rt/console/1?role=runner"),
            ("ONE_RUNNER_TOKEN", "t"),
            ("ONE_RUNNER_BRANCH", "--upload-pack=touch /tmp/x"),
        ]
        .into_iter()
        .map(|(k, v)| (k.to_owned(), v.to_owned()))
        .collect();
        let refused = AgentConfig::from_env(&env).unwrap_err();
        assert!(
            refused.to_string().contains("ONE_RUNNER_BRANCH"),
            "{refused}"
        );
    }
}
