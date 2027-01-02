//! The small subcommands (`status`, `doctor`, `selftest`) and `run`'s helpers. Nothing here prints a
//! secret: identity files are described by their mode, serial and expiry only.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use anyhow::Context as _;
use ever_one_instance_proto::routes::RuntimeKind;
use serde_json::{Value, json};

use crate::adapters::RuntimeAdapter;
use crate::adapters::scripted::ScriptedAdapter;
use crate::config::Config;
use crate::identity::{IdentityFiles, cert_info};
use crate::store::Store;

const KINDS: [RuntimeKind; 5] = [
    RuntimeKind::ClaudeCode,
    RuntimeKind::Codex,
    RuntimeKind::Openclaw,
    RuntimeKind::Openhands,
    RuntimeKind::EverZero,
];

/// The log filter for `level` (the configuration's, or the `log_level` command's).
#[must_use]
pub fn log_filter(level: &str) -> tracing_subscriber::EnvFilter {
    without_messages(tracing_subscriber::EnvFilter::new(level))
}

/// `filter` without the link's raw messages: at `trace` the WebSocket library writes each one out
/// whole, and a command can carry presigned URLs, a task its text.
#[must_use]
pub fn without_messages(filter: tracing_subscriber::EnvFilter) -> tracing_subscriber::EnvFilter {
    use tracing_subscriber::filter::LevelFilter;
    filter.add_directive(
        "tungstenite=info"
            .parse()
            .unwrap_or_else(|_| LevelFilter::INFO.into()),
    )
}

#[cfg(test)]
mod log_tests {
    use tracing::{Level, enabled, subscriber::with_default};
    use tracing_subscriber::layer::SubscriberExt as _;

    /// No level shows what comes over the link as it is.
    #[test]
    fn a_trace_level_shows_no_raw_message() {
        for level in ["trace", "debug", "info,tungstenite=trace", "warn"] {
            let subscriber = tracing_subscriber::registry().with(super::log_filter(level));
            with_default(subscriber, || {
                assert!(
                    !enabled!(target: "tungstenite::protocol", Level::TRACE),
                    "{level}"
                );
                assert_eq!(enabled!(Level::TRACE), level == "trace", "{level}");
            });
        }
    }
}

/// The adapters a process offers, and the handles that need the supervisor once it runs.
pub struct Built {
    /// By runtime.
    pub map: HashMap<RuntimeKind, Arc<dyn RuntimeAdapter>>,
    /// The `scripted` adapter (`--scripted <dir>`).
    pub scripted: Option<Arc<ScriptedAdapter>>,
    /// `OpenHands` (its confirmations ask the supervisor).
    pub openhands: Option<Arc<crate::adapters::openhands::OpenHandsAdapter>>,
}

impl Built {
    /// Connects what needs the supervisor.
    pub fn connect(&self, handle: &crate::supervisor::SupervisorHandle) {
        if let Some(s) = &self.scripted {
            s.connect(Arc::new(handle.clone()));
        }
        if let Some(o) = &self.openhands {
            o.connect(Arc::new(handle.clone()));
        }
    }
}

/// The image's runtime table (`50-runtimes.sh`): each runtime's absolute `command`.
pub const RUNTIMES_JSON: &str = "/etc/ever-instance-agent/runtimes.json";

/// A runtime's binary: the configuration's override, else the image's `runtimes.json` (the npm
/// prefix is not on the supervisor's `PATH`), else `default`.
fn binary(config: &Config, key: &str, default: &str) -> PathBuf {
    if let Some(p) = config.adapters.binaries.get(key) {
        return p.clone();
    }
    std::fs::read_to_string(RUNTIMES_JSON)
        .ok()
        .and_then(|t| serde_json::from_str::<Value>(&t).ok())
        .and_then(|v| v["runtimes"][key]["command"].as_str().map(PathBuf::from))
        .unwrap_or_else(|| PathBuf::from(default))
}

/// The environment of commands that use `agent`'s rootless Docker daemon (IA §6.7, §6.8): its
/// socket under `agent`'s runtime directory. Empty where there is no `agent` (tests).
#[must_use]
pub fn docker_env(home: &Path) -> Vec<(String, String)> {
    #[cfg_attr(not(unix), allow(unused_mut))]
    let mut env = vec![
        ("PATH".to_owned(), "/usr/local/bin:/usr/bin:/bin".to_owned()),
        ("HOME".to_owned(), home.display().to_string()),
    ];
    #[cfg(unix)]
    if let Ok(Some(agent)) = nix::unistd::User::from_name("agent") {
        let runtime = format!("/run/user/{}", agent.uid);
        env.push((
            "DOCKER_HOST".to_owned(),
            format!("unix://{runtime}/docker.sock"),
        ));
        env.push(("XDG_RUNTIME_DIR".to_owned(), runtime));
    }
    env
}

#[allow(clippy::too_many_lines, reason = "one block per runtime")]
/// The adapters `run` offers (spec 016): the enabled runtimes, `ever-zero` reserved, or the
/// `scripted` adapter for every runtime with `--scripted <dir>` (tests, smoke).
///
/// # Errors
/// An adapter could not be built (`OpenClaw`'s device key).
pub fn adapters(
    config: &Config,
    scripted: Option<PathBuf>,
    launcher: &Arc<dyn crate::launcher::Launcher>,
    session_key: &str,
) -> anyhow::Result<Built> {
    use crate::adapters::{claude_code, codex, ever_zero, openclaw, openhands};
    let mut built = Built {
        map: HashMap::new(),
        scripted: None,
        openhands: None,
    };
    if let Some(dir) = scripted {
        let adapter = Arc::new(ScriptedAdapter::new(RuntimeKind::ClaudeCode).with_dir(dir));
        for kind in KINDS {
            built.map.insert(kind, adapter.clone());
        }
        built.scripted = Some(adapter);
        return Ok(built);
    }
    // The stable path (the image links it to the current release), so the configs rendered for
    // the runtimes survive an upgrade or a rollback of the binary.
    let stable = PathBuf::from("/usr/local/bin/ever-instance-agent");
    let agent_bin = if stable.exists() {
        stable
    } else {
        std::env::current_exe().unwrap_or(stable)
    };
    let paths = &config.paths;
    let relay = config
        .relay
        .listen
        .first()
        .cloned()
        .unwrap_or_else(|| "127.0.0.1:8787".into());
    let enabled = |name: &str| config.adapters.enabled.iter().any(|e| e == name);
    if enabled("claude-code") {
        let driver = if config.adapters.claude_code_driver == "sdk" {
            claude_code::Driver::Sdk {
                node: binary(config, "node", "node"),
                bridge: binary(config, "ever-cc-bridge", "/opt/ever-cc-bridge/bridge.mjs"),
            }
        } else {
            claude_code::Driver::Cli
        };
        let sdk_version = std::fs::read_to_string(
            binary(config, "ever-cc-bridge", "/opt/ever-cc-bridge/bridge.mjs")
                .with_file_name("sdk-version"),
        )
        .ok()
        .map(|v| v.trim().to_owned());
        built.map.insert(
            RuntimeKind::ClaudeCode,
            Arc::new(claude_code::ClaudeCodeAdapter::new(
                claude_code::ClaudeCodeOptions {
                    driver,
                    binary: binary(config, "claude-code", "claude"),
                    agent_bin: agent_bin.clone(),
                    rendered: paths.rendered.join("claude-code"),
                    hook_socket: paths.run_dir.join("hook.sock"),
                    mcp_socket: paths.run_dir.join("mcp.sock"),
                    permission_mode: "acceptEdits".into(),
                    sdk_version,
                    hooks: cfg!(unix),
                },
                launcher.clone(),
            )),
        );
    }
    if enabled("codex") {
        built.map.insert(
            RuntimeKind::Codex,
            Arc::new(codex::CodexAdapter::new(
                codex::CodexOptions {
                    binary: binary(config, "codex", "codex"),
                    agent_bin: agent_bin.clone(),
                    codex_home: paths.home.join(".codex"),
                    rendered: paths.rendered.join("codex"),
                    relay: relay.clone(),
                    sandbox_mode: "workspace-write".into(),
                    mcp_socket: paths.run_dir.join("mcp.sock"),
                },
                launcher.clone(),
            )),
        );
    }
    if enabled("openhands") {
        let oh = &config.adapters.openhands;
        let port = oh
            .url
            .rsplit(':')
            .next()
            .and_then(|p| p.trim_end_matches('/').parse().ok())
            .unwrap_or(3000);
        let server = (!oh.image.is_empty()).then(|| openhands::OpenHandsServer {
            launcher: launcher.clone(),
            docker: binary(config, "docker", "docker"),
            image: oh.image.clone(),
            // The worktrees, the binary and `mcp.sock` alone: none of the runtime's other
            // sockets (attach, hook, tmux, the shims) reach the container.
            mounts: vec![
                format!("{0}:{0}", paths.tasks.display()),
                format!("{0}:{0}:ro", agent_bin.display()),
                format!("{0}:{0}", paths.run_dir.join("mcp.sock").display()),
            ],
            port,
            env: docker_env(&paths.home),
        });
        let adapter = Arc::new(openhands::OpenHandsAdapter::new(
            openhands::OpenHandsOptions {
                base_url: oh.url.clone(),
                session_key: session_key.to_owned(),
                relay_from_container: oh.relay_from_container.clone(),
                agent_bin: agent_bin.clone(),
                server,
            },
        ));
        built.openhands = Some(adapter.clone());
        built.map.insert(RuntimeKind::Openhands, adapter);
    }
    if enabled("openclaw") {
        // Rendered by the supervisor where `agent` can read but not write (IA §6.7).
        let config_path = paths.rendered.join("openclaw/openclaw.json");
        let env = docker_env(&paths.home);
        let mut probe_env = env.clone();
        probe_env.push((
            "OPENCLAW_CONFIG_PATH".into(),
            config_path.display().to_string(),
        ));
        let runner = Arc::new(openclaw::LauncherRunner {
            launcher: launcher.clone(),
            env: probe_env,
            cwd: paths.tasks.clone(),
        });
        built.map.insert(
            RuntimeKind::Openclaw,
            Arc::new(openclaw::OpenClawAdapter::new(
                openclaw::OpenClawOptions {
                    binary: binary(config, "openclaw", "openclaw"),
                    docker: binary(config, "docker", "docker"),
                    agent_bin: agent_bin.clone(),
                    config_path,
                    skills_dir: paths.rendered.join("openclaw/skills"),
                    workspace: paths.tasks.clone(),
                    env,
                    external_gateway: false,
                    relay,
                    port: config.adapters.openclaw_port,
                },
                launcher.clone(),
                runner,
            )?),
        );
    }
    built
        .map
        .insert(RuntimeKind::EverZero, Arc::new(ever_zero::EverZeroAdapter));
    Ok(built)
}

/// The per-boot secret (the `OpenHands` session key): kept in the runtime directory (a tmpfs,
/// mode 0600), so a restarted supervisor finds the container it started still answering to it.
#[must_use]
pub fn boot_secret(run_dir: &Path) -> String {
    let path = run_dir.join("openhands.key");
    if let Ok(key) = std::fs::read_to_string(&path)
        && key.trim().len() == 64
    {
        return key.trim().to_owned();
    }
    let mut buf = [0u8; 32];
    let _ = ring::rand::SecureRandom::fill(&ring::rand::SystemRandom::new(), &mut buf);
    let key = hex::encode(buf);
    let _ = std::fs::create_dir_all(run_dir);
    #[cfg(unix)]
    {
        use std::io::Write as _;
        use std::os::unix::fs::OpenOptionsExt as _;
        if let Ok(mut f) = std::fs::OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .mode(0o600)
            .open(&path)
        {
            let _ = f.write_all(key.as_bytes());
        }
    }
    key
}

/// The uids of `attach.sock`'s roles on this machine (else this process's as an operator: tests).
#[must_use]
pub fn attach_roles() -> crate::ipc::AttachRoles {
    #[cfg(unix)]
    {
        let uid = |n: &str| {
            nix::unistd::User::from_name(n)
                .ok()
                .flatten()
                .map(|u| u.uid.as_raw())
        };
        let mut roles = crate::ipc::AttachRoles {
            operator: uid("ever-agent").into_iter().collect(),
            breakglass: uid("ever-ops").into_iter().collect(),
            harness: ["agent", "eval"].iter().filter_map(|n| uid(n)).collect(),
        };
        if roles.operator.is_empty() {
            roles.operator.push(nix::unistd::getuid().as_raw());
        }
        roles
    }
    #[cfg(not(unix))]
    {
        crate::ipc::AttachRoles::default()
    }
}

/// The uids allowed on `mcp.sock` / `hook.sock`: `agent` and `eval` (else this process's, for
/// containers and tests).
#[must_use]
pub fn harness_uids() -> Vec<u32> {
    #[cfg(unix)]
    {
        let mut uids: Vec<u32> = ["agent", "eval"]
            .iter()
            .filter_map(|n| nix::unistd::User::from_name(n).ok().flatten())
            .map(|u| u.uid.as_raw())
            .collect();
        if uids.is_empty() {
            uids.push(nix::unistd::getuid().as_raw());
        }
        uids
    }
    #[cfg(not(unix))]
    {
        Vec::new()
    }
}

/// The image's `attach.sock`.
pub const ATTACH_SOCKET: &str = "/run/ever-instance-agent/attach.sock";
/// The image's tmux server socket.
pub const TMUX_SOCKET: &str = "/run/ever-instance-agent/tmux/agent.sock";
/// The image's recordings directory.
pub const RECORDINGS: &str = "/var/lib/ever-instance-agent/recordings";

/// What the helper refuses in a grant: a target, socket or recording it would not have asked for.
/// Under sudo (an operator's input) the sockets and the recordings are the image's.
///
/// # Errors
/// Why the grant is refused.
pub fn check_grant(grant: &crate::sessions::AttachGrant, under_sudo: bool) -> Result<(), String> {
    use crate::sessions::{plain_path, valid_target};
    if !valid_target(&grant.target) {
        return Err(format!(
            "the target {:?} is not a run's window",
            grant.target
        ));
    }
    if !plain_path(&grant.tmux_socket)
        || (under_sudo && grant.tmux_socket != Path::new(TMUX_SOCKET))
    {
        return Err("the tmux socket is not the runtime's".into());
    }
    if let Some(base) = &grant.recording
        && (!plain_path(base) || (under_sudo && !recording_in(base, Path::new(RECORDINGS))))
    {
        return Err("the recording is not in the runtime's directory".into());
    }
    // The users the helper may become: the image's, under sudo.
    for (name, image) in [(&grant.tmux_as, "agent"), (&grant.record_as, "ever-agent")] {
        if let Some(name) = name
            && (!crate::sessions::plain_user(name) || (under_sudo && name != image))
        {
            return Err(format!("the grant names the user {name:?}"));
        }
    }
    Ok(())
}

/// Whether a recording's base names a file directly in `dir`: its parent is `dir` and its last part
/// a plain name. The helper writes `<base>.out` and `<base>.timing`, so a base that is `dir` itself
/// would put them beside it, outside the folder (and outside the data volume it is bound from).
fn recording_in(base: &Path, dir: &Path) -> bool {
    base.parent() == Some(dir)
        && matches!(
            base.components().next_back(),
            Some(std::path::Component::Normal(_))
        )
}

/// Under sudo, that the recording's files stay where the grant names them, before `script` opens
/// them (it follows a link): the folder is a folder at its own path, with no link on the way, and
/// `<base>.out` and `<base>.timing` are each a plain file with no other name, or not there yet.
///
/// # Errors
/// What leaves the folder, or what could not be looked at.
#[cfg(unix)]
fn check_recording_files(base: &Path) -> Result<(), String> {
    use std::os::unix::fs::MetadataExt as _;
    let dir = base
        .parent()
        .ok_or_else(|| format!("{} has no folder", base.display()))?;
    let real = std::fs::canonicalize(dir).map_err(|e| format!("{}: {e}", dir.display()))?;
    if real != dir || !std::fs::symlink_metadata(dir).is_ok_and(|m| m.file_type().is_dir()) {
        return Err(format!("{} is not a folder at its own path", dir.display()));
    }
    for ext in ["out", "timing"] {
        let file = base.with_extension(ext);
        match std::fs::symlink_metadata(&file) {
            Ok(m) if m.file_type().is_file() && m.nlink() == 1 => {}
            Ok(_) => return Err(format!("{} is not a plain file of its own", file.display())),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(format!("{}: {e}", file.display())),
        }
    }
    Ok(())
}

/// The command the helper runs: the tmux client as the server's user (`agent`), so the server can
/// never make a client run something as the operator (`detach-client -E`), under `script` as the
/// recording's user (the supervisor's) when the session is recorded. `me` is the helper's user.
#[must_use]
pub fn client_command(grant: &crate::sessions::AttachGrant, me: &str) -> Vec<String> {
    let tmux = if Path::new("/usr/bin/tmux").exists() {
        "/usr/bin/tmux"
    } else {
        "tmux"
    };
    let as_user = |user: &Option<String>, cmd: Vec<String>| -> Vec<String> {
        match user {
            Some(name) if name != me => {
                let mut full = vec!["sudo".into(), "-n".into(), "-u".into(), name.clone()];
                full.extend(cmd);
                full
            }
            _ => cmd,
        }
    };
    let mut client = vec![
        tmux.to_owned(),
        "-S".to_owned(),
        grant.tmux_socket.display().to_string(),
        "attach-session".to_owned(),
    ];
    if grant.read_only {
        client.push("-r".into());
    }
    client.push("-t".into());
    client.push(grant.target.clone());
    let client = as_user(&grant.tmux_as, client);
    let Some(base) = &grant.recording else {
        return client;
    };
    // `script` runs its command with `$SHELL -c`; under sudo that is the target user's login shell
    // (`nologin` for the supervisor's user), so it is set here.
    let script = vec![
        "/usr/bin/env".to_owned(),
        "SHELL=/bin/sh".into(),
        "script".into(),
        "-q".into(),
        "-f".into(),
        "-e".into(),
        "-O".into(),
        base.with_extension("out").display().to_string(),
        "-T".into(),
        base.with_extension("timing").display().to_string(),
        "-c".into(),
        // Every word was checked (`check_grant`): no quoting is needed.
        client.join(" "),
    ];
    as_user(&grant.record_as, script)
}

/// `attach`: ask `attach.sock`, attach tmux, report the detach.
#[cfg(unix)]
pub async fn attach(
    socket: &Path,
    run: &str,
    mode: &str,
    release: bool,
    note: Option<String>,
    via: &str,
) -> u8 {
    use crate::sessions::{AttachGrant, SessionRequest};
    use std::io::Write as _;
    // Under sudo the helper runs on an operator's input: its sockets are the image's, whatever
    // the flags or the environment say.
    let under_sudo = std::env::var_os("SUDO_USER").is_some();
    let socket = if under_sudo {
        Path::new(ATTACH_SOCKET)
    } else {
        socket
    };
    let operator = std::env::var("SUDO_USER")
        .or_else(|_| std::env::var("USER"))
        .unwrap_or_else(|_| "unknown".into());
    let say = |text: &str| {
        let _ = writeln!(std::io::stderr().lock(), "{text}");
    };
    let ask = |request: SessionRequest| async move { session_call(socket, &request).await };
    if release {
        return match ask(SessionRequest::Release {
            run_id: run.to_owned(),
            note,
            operator,
        })
        .await
        {
            Ok(_) => 0,
            Err(e) => {
                say(&format!("attach --release: {e}"));
                1
            }
        };
    }
    let mode = match mode {
        "drive" => crate::adapters::AttachMode::Drive,
        "takeover" => crate::adapters::AttachMode::Takeover,
        _ => crate::adapters::AttachMode::View,
    };
    let grant: AttachGrant = match ask(SessionRequest::Attach {
        run_id: run.to_owned(),
        mode,
        operator,
        via: via.to_owned(),
    })
    .await
    .and_then(|v| serde_json::from_value(v).map_err(|e| e.to_string()))
    {
        Ok(g) => g,
        Err(e) => {
            say(&format!("attach: {e}"));
            return 1;
        }
    };
    let detached = |session_id: String| async move {
        let _ = session_call(socket, &SessionRequest::Detached { session_id }).await;
    };
    let me = nix::unistd::User::from_uid(nix::unistd::getuid())
        .ok()
        .flatten()
        .map(|u| u.name)
        .unwrap_or_default();
    let command = check_grant(&grant, under_sudo)
        .and_then(|()| match &grant.recording {
            Some(base) if under_sudo => check_recording_files(base),
            _ => Ok(()),
        })
        .map(|()| client_command(&grant, &me));
    let command = match command {
        Ok(c) => c,
        Err(e) => {
            say(&format!("attach: {e}"));
            detached(grant.session_id).await;
            return 1;
        }
    };
    // A dropped connection (SIGHUP) ends the client, not the helper: the detach is still reported
    // and the recording uploaded.
    let _hangup = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::hangup()).ok();
    let status = tokio::process::Command::new(&command[0])
        .args(&command[1..])
        .status()
        .await;
    detached(grant.session_id).await;
    match status {
        Ok(s) if s.success() => 0,
        Ok(_) => 1,
        Err(e) => {
            say(&format!("attach: {}: {e}", command[0]));
            1
        }
    }
}

/// `takeover-exec <run> -- <harness…>` (window 2): waits until the run's events end (the
/// headless harness has exited), then becomes the interactive harness.
#[cfg(unix)]
pub async fn takeover_exec(socket: &Path, run: &str, command: &[String]) -> u8 {
    use std::io::Write as _;
    use std::os::unix::process::CommandExt as _;
    use tokio::io::{AsyncBufReadExt as _, AsyncWriteExt as _, BufReader};
    let Some((program, args)) = command.split_first() else {
        return 64;
    };
    let _ = writeln!(
        std::io::stdout().lock(),
        "Waiting for the run to stop at its turn boundary…"
    );
    // A supervisor that does not answer at once is asked again: the harness must not start while
    // the run may still be stopping.
    let mut connected = None;
    for _ in 0..25 {
        if let Ok(stream) = tokio::net::UnixStream::connect(socket).await {
            connected = Some(stream);
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(200)).await;
    }
    if let Some(stream) = connected {
        let (rd, mut wr) = stream.into_split();
        let request = serde_json::to_string(&crate::sessions::SessionRequest::Watch {
            run_id: run.to_owned(),
        })
        .unwrap_or_default()
            + "\n";
        if wr.write_all(request.as_bytes()).await.is_ok() {
            let mut lines = BufReader::new(rd).lines();
            while let Ok(Some(_)) = lines.next_line().await {}
        }
    }
    let error = std::process::Command::new(program).args(args).exec();
    let _ = writeln!(
        std::io::stderr().lock(),
        "takeover-exec: {program}: {error}"
    );
    1
}

#[cfg(unix)]
async fn session_call(
    socket: &Path,
    request: &crate::sessions::SessionRequest,
) -> Result<Value, String> {
    use tokio::io::{AsyncBufReadExt as _, AsyncWriteExt as _, BufReader};
    let stream = tokio::net::UnixStream::connect(socket)
        .await
        .map_err(|e| format!("{}: {e}", socket.display()))?;
    let (rd, mut wr) = stream.into_split();
    let line = serde_json::to_string(request).map_err(|e| e.to_string())? + "\n";
    wr.write_all(line.as_bytes())
        .await
        .map_err(|e| e.to_string())?;
    let mut answer = String::new();
    BufReader::new(rd)
        .read_line(&mut answer)
        .await
        .map_err(|e| e.to_string())?;
    let v: Value = serde_json::from_str(&answer).map_err(|e| e.to_string())?;
    match v.get("ok") {
        Some(ok) => Ok(ok.clone()),
        None => Err(v["error"].as_str().unwrap_or("refused").to_owned()),
    }
}

/// `watch <run>`: the run's events as they happen.
#[cfg(unix)]
pub async fn watch(socket: &Path, run: &str) -> u8 {
    use std::io::Write as _;
    use tokio::io::{AsyncBufReadExt as _, AsyncWriteExt as _, BufReader};
    let Ok(stream) = tokio::net::UnixStream::connect(socket).await else {
        return 1;
    };
    let (rd, mut wr) = stream.into_split();
    let request = serde_json::to_string(&crate::sessions::SessionRequest::Watch {
        run_id: run.to_owned(),
    })
    .unwrap_or_default()
        + "\n";
    if wr.write_all(request.as_bytes()).await.is_err() {
        return 1;
    }
    let mut lines = BufReader::new(rd).lines();
    while let Ok(Some(line)) = lines.next_line().await {
        let _ = writeln!(std::io::stdout().lock(), "{line}");
    }
    0
}

/// Waits for SIGTERM / SIGINT.
pub async fn wait_for_signal() {
    #[cfg(unix)]
    {
        use tokio::signal::unix::{SignalKind, signal};
        let mut term = signal(SignalKind::terminate()).ok();
        tokio::select! {
            _ = tokio::signal::ctrl_c() => {}
            () = async {
                match term.as_mut() {
                    Some(t) => { t.recv().await; }
                    None => std::future::pending::<()>().await,
                }
            } => {}
        }
    }
    #[cfg(not(unix))]
    {
        let _ = tokio::signal::ctrl_c().await;
    }
}

fn mode_of(path: &Path) -> Option<u32> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        std::fs::metadata(path)
            .ok()
            .map(|m| m.permissions().mode() & 0o7777)
    }
    #[cfg(not(unix))]
    {
        let _ = path;
        None
    }
}

/// `status --json`.
///
/// # Errors
/// The configuration or the state database cannot be read.
pub async fn status(path: &Path) -> anyhow::Result<Value> {
    let config = Config::load(path)?;
    let store = Store::open(&config.paths.state_db).await?;
    let tasks = store.tasks_active().await?;
    let mut by_state: std::collections::BTreeMap<String, u32> = std::collections::BTreeMap::new();
    for t in &tasks {
        *by_state.entry(t.state.clone()).or_default() += 1;
    }
    let (outbox, head) = store.outbox_state().await?;
    let spool = store.spool_depth().await?;
    let files = IdentityFiles::in_dir(&config.identity.dir);
    let cert = std::fs::read_to_string(&files.cert)
        .ok()
        .and_then(|pem| cert_info(&pem).ok())
        .map(|c| json!({ "serial": c.serial, "not_after": c.not_after.to_string() }));
    Ok(json!({
        "instance_id": config.instance_id,
        "mode": config.mode,
        "managed": config.managed,
        "gate_mode": config.gate_mode,
        "release": config.release.label(),
        "ready_sent_for": store.kv("ready_sent_for").await?,
        "tasks": by_state,
        "outbox": { "depth": outbox, "head_seq": head },
        "meter_spool": spool,
        "certificate": cert,
        "agent_version": crate::VERSION,
    }))
}

/// `doctor --json`.
pub async fn doctor(path: &Path) -> Value {
    let mut checks = Vec::new();
    let mut check = |name: &str, ok: bool, detail: String| {
        checks.push(json!({ "name": name, "ok": ok, "detail": detail }));
    };
    let config = match Config::load(path) {
        Ok(c) => {
            check("config", true, path.display().to_string());
            Some(c)
        }
        Err(e) => {
            check("config", false, e.to_string());
            None
        }
    };
    if let Some(config) = &config {
        let files = IdentityFiles::in_dir(&config.identity.dir);
        match std::fs::read_to_string(&files.cert)
            .ok()
            .and_then(|p| cert_info(&p).ok())
        {
            Some(c) => {
                let left = c.not_after - time::OffsetDateTime::now_utc();
                check(
                    "identity.certificate",
                    left.is_positive()
                        && c.instance_id.as_deref() == Some(config.instance_id.as_str()),
                    format!(
                        "serial {}, {} h left, names {}",
                        c.serial,
                        left.whole_hours(),
                        c.instance_id.as_deref().unwrap_or("nothing")
                    ),
                );
            }
            None => check(
                "identity.certificate",
                false,
                "missing or unreadable".into(),
            ),
        }
        let key_mode = mode_of(&files.key);
        check(
            "identity.key_mode",
            key_mode.is_none_or(|m| m.trailing_zeros() >= 6) && files.key.exists(),
            key_mode.map_or_else(|| "present".into(), |m| format!("{m:o}")),
        );
        let enroll_dir = Path::new(crate::config::ENROLL_PATH)
            .parent()
            .map(Path::to_path_buf);
        if let Some(dir) = enroll_dir.filter(|d| d.exists()) {
            let m = mode_of(&dir);
            check(
                "enroll.directory",
                m.is_none_or(|m| m.trailing_zeros() >= 6),
                m.map_or_else(|| "present".into(), |m| format!("{m:o}")),
            );
        }
        check(
            "enroll.file_consumed",
            !Path::new(crate::config::ENROLL_PATH).exists(),
            crate::config::ENROLL_PATH.into(),
        );
        let current = std::fs::read_to_string(config.paths.releases.join("current.label"))
            .unwrap_or_default();
        check(
            "release.installed",
            !current.trim().is_empty() || config.release.agent_slug.is_empty(),
            if current.trim().is_empty() {
                "none".into()
            } else {
                current.trim().to_owned()
            },
        );
        match Store::open(&config.paths.state_db).await {
            Ok(_) => check(
                "state.database",
                true,
                config.paths.state_db.display().to_string(),
            ),
            Err(e) => check("state.database", false, format!("{e:#}")),
        }
    }
    let ok = checks.iter().all(|c| c["ok"] == true);
    json!({ "ok": ok, "agent_version": crate::VERSION, "checks": checks })
}

/// `selftest`: the configuration parses, the state migrations apply to a copy, a socket binds.
///
/// # Errors
/// The first failing step.
pub async fn selftest(path: &Path) -> anyhow::Result<()> {
    let config = Config::load(path)?;
    let copy = std::env::temp_dir().join(format!("ia-selftest-{}", ulid::Ulid::new()));
    std::fs::create_dir_all(&copy)?;
    let db = copy.join("state.sqlite");
    if config.paths.state_db.exists() {
        std::fs::copy(&config.paths.state_db, &db).context("copy the state database")?;
    }
    let opened = Store::open(&db).await;
    let _ = std::fs::remove_dir_all(&copy);
    opened.context("the state migrations")?;
    tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .context("a loopback socket")?;
    Ok(())
}

/// A plain-text rendering of a JSON report.
#[must_use]
pub fn human(v: &Value) -> String {
    match v {
        Value::Object(map) => map
            .iter()
            .map(|(k, v)| match v {
                Value::Array(items) => {
                    let lines: Vec<String> = items
                        .iter()
                        .map(|i| format!("  {}", human(i).replace('\n', " ")))
                        .collect();
                    format!("{k}:\n{}", lines.join("\n"))
                }
                Value::Object(_) => format!("{k}: {v}"),
                _ => format!(
                    "{k}: {}",
                    v.as_str().map_or_else(|| v.to_string(), str::to_owned)
                ),
            })
            .collect::<Vec<_>>()
            .join("\n"),
        other => other.to_string(),
    }
}

#[cfg(test)]
mod tests {
    use std::path::{Path, PathBuf};

    use super::{RECORDINGS, check_grant, client_command, recording_in};
    use crate::sessions::AttachGrant;

    fn grant() -> AttachGrant {
        AttachGrant {
            session_id: "ses_1".into(),
            tmux_socket: PathBuf::from("/run/ever-instance-agent/tmux/agent.sock"),
            target: "run-1h2j3k4m5n:1".into(),
            read_only: true,
            recording: Some(PathBuf::from(
                "/var/lib/ever-instance-agent/recordings/ses_1",
            )),
            tmux_as: Some("agent".into()),
            record_as: Some("ever-agent".into()),
        }
    }

    /// Spec 016 decision 29: under sudo only the image's sockets, recordings and users.
    #[test]
    fn a_grant_is_checked_before_it_is_used() {
        assert!(check_grant(&grant(), true).is_ok());
        let mut g = grant();
        g.tmux_socket = PathBuf::from("/tmp/mine.sock");
        assert!(check_grant(&g, true).is_err(), "another tmux server");
        assert!(
            check_grant(&g, false).is_ok(),
            "tests and pods name their own"
        );
        let mut g = grant();
        g.tmux_as = Some("root".into());
        assert!(check_grant(&g, true).is_err(), "only agent");
        let mut g = grant();
        g.record_as = Some("ever-ops".into());
        assert!(check_grant(&g, true).is_err(), "only the supervisor's user");
        let mut g = grant();
        g.target = "run-x:1; touch /tmp/p".into();
        assert!(check_grant(&g, false).is_err(), "a target is a window");
        let mut g = grant();
        g.recording = Some(PathBuf::from("/tmp/r"));
        assert!(check_grant(&g, true).is_err(), "recordings stay in theirs");
        // The folder itself: `<base>.out` would land beside it, on the root disk.
        let mut g = grant();
        g.recording = Some(PathBuf::from(RECORDINGS));
        assert!(check_grant(&g, true).is_err(), "not the folder itself");
        let mut g = grant();
        g.recording = Some(PathBuf::from(format!("{RECORDINGS}/../ses_1")));
        assert!(check_grant(&g, true).is_err(), "nothing that leaves it");
        let mut g = grant();
        g.recording = Some(PathBuf::from(format!("{RECORDINGS}/sub/ses_1")));
        assert!(check_grant(&g, true).is_err(), "directly in it");
    }

    /// Under sudo a recording's base is a name directly in the recordings folder: not the folder,
    /// not beside it, not below a folder in it, nothing that leaves it.
    #[test]
    fn a_recording_is_named_directly_in_its_folder() {
        let dir = Path::new(RECORDINGS);
        let named = |tail: &str| PathBuf::from(format!("{RECORDINGS}{tail}"));
        assert!(recording_in(&named("/ses_1"), dir));
        assert!(recording_in(&named("//ses_1"), dir), "the same path");
        assert!(!recording_in(dir, dir), "the folder itself");
        assert!(
            !recording_in(&named("/."), dir),
            "the folder itself, spelt with a dot"
        );
        assert!(!recording_in(&named("/.."), dir), "its parent");
        assert!(!recording_in(&named("/../ses_1"), dir), "beside it");
        assert!(
            !recording_in(&named("/sub/ses_1"), dir),
            "below a folder in it"
        );
        assert!(
            !recording_in(&named(".old/ses_1"), dir),
            "a folder whose name starts the same"
        );
        assert!(!recording_in(
            Path::new("/var/lib/ever-instance-agent/ses_1"),
            dir
        ));
    }

    /// A folder for one test, at its real path (a temporary folder may be behind a link).
    #[cfg(unix)]
    fn scratch() -> PathBuf {
        let root = std::fs::canonicalize(std::env::temp_dir()).unwrap();
        let dir = root.join(format!("ia-recordings-{}", ulid::Ulid::new()));
        std::fs::create_dir(&dir).unwrap();
        dir
    }

    /// `script` follows a link, so the files it writes must be plain files in the folder itself.
    #[cfg(unix)]
    #[test]
    fn a_recordings_files_stay_in_its_folder() {
        use super::check_recording_files;
        let dir = scratch();
        let recordings = dir.join("recordings");
        std::fs::create_dir(&recordings).unwrap();
        let base = recordings.join("ses_1");
        assert!(
            check_recording_files(&base).is_ok(),
            "not there yet: script makes them"
        );
        for ext in ["out", "timing"] {
            std::fs::write(base.with_extension(ext), b"").unwrap();
        }
        assert!(
            check_recording_files(&base).is_ok(),
            "the supervisor's empty files"
        );

        // A link out, from either file.
        let outside = dir.join("elsewhere");
        std::fs::write(&outside, b"").unwrap();
        let linked = recordings.join("ses_2");
        std::os::unix::fs::symlink(&outside, linked.with_extension("timing")).unwrap();
        assert!(check_recording_files(&linked).is_err(), "a link out");
        // A second name of a file elsewhere.
        let hard = recordings.join("ses_3");
        std::fs::hard_link(&outside, hard.with_extension("out")).unwrap();
        assert!(check_recording_files(&hard).is_err(), "a hard link");
        // Not a file.
        let folder = recordings.join("ses_4");
        std::fs::create_dir(folder.with_extension("out")).unwrap();
        assert!(check_recording_files(&folder).is_err(), "a folder");
        // The folder itself is a link to another one.
        let via = dir.join("via");
        std::os::unix::fs::symlink(&recordings, &via).unwrap();
        assert!(
            check_recording_files(&via.join("ses_1")).is_err(),
            "the folder is a link"
        );
        // A link on the way to the folder, which is itself a folder.
        let up = dir.join("up");
        std::os::unix::fs::symlink(&dir, &up).unwrap();
        assert!(
            check_recording_files(&up.join("recordings").join("ses_1")).is_err(),
            "a link before it"
        );
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// The operator's helper (`ever-agent`): `script` as itself, the client as `agent`.
    /// Break-glass (`ever-ops`): `script` as `ever-agent` too.
    #[test]
    fn the_client_runs_as_the_servers_user_and_script_as_the_recordings() {
        let operator = client_command(&grant(), "ever-agent");
        assert_eq!(&operator[..3], ["/usr/bin/env", "SHELL=/bin/sh", "script"]);
        let inner = operator.last().unwrap();
        assert!(
            inner.starts_with("sudo -n -u agent ")
                && inner.ends_with("attach-session -r -t run-1h2j3k4m5n:1"),
            "{inner}"
        );
        let breakglass = client_command(&grant(), "ever-ops");
        assert_eq!(&breakglass[..4], ["sudo", "-n", "-u", "ever-agent"]);
        assert_eq!(breakglass[4], "/usr/bin/env");
        let mut g = grant();
        g.recording = None;
        g.read_only = false;
        let plain = client_command(&g, "agent");
        assert!(plain[0].ends_with("tmux") && !plain.contains(&"-r".to_owned()));
    }
}
