//! `ever-instance-agent` (spec 016; IA §2.2).

use std::io::Write as _;
use std::path::PathBuf;
use std::process::ExitCode;
use std::sync::Arc;
use std::time::Duration;

use clap::{Parser, Subcommand};
use ever_one_instance_agent::config::{self, Config};
use ever_one_instance_agent::enroll::{self, EnrollOptions, Material};
use ever_one_instance_agent::launcher::{DirectLauncher, Launcher};
use ever_one_instance_agent::{app, cli};

#[derive(Parser)]
#[command(
    name = "ever-instance-agent",
    version,
    about = "The agent runtime on an agent machine (Ever One, spec 016)."
)]
struct Args {
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Enrolls the machine (once; again with a fresh token).
    Enroll {
        /// The enrollment file.
        #[arg(long, default_value = config::ENROLL_PATH)]
        enroll_file: PathBuf,
        /// `config.toml` to write (and to read on a re-enroll).
        #[arg(long, default_value = config::CONFIG_PATH)]
        config: PathBuf,
        /// The identity directory.
        #[arg(long)]
        identity_dir: Option<PathBuf>,
        /// The controller's enrollment-response key.
        #[arg(long, default_value = config::ENROLL_KEY_PATH)]
        enroll_key: PathBuf,
        /// The image version file.
        #[arg(long, default_value = config::IMAGE_VERSION_PATH)]
        image_version_file: PathBuf,
        /// Extra trust (a private CA).
        #[arg(long)]
        server_ca: Option<PathBuf>,
        /// A re-enrollment token in a file (checked like the enrollment file).
        #[arg(long, conflicts_with = "token_stdin")]
        token_file: Option<PathBuf>,
        /// A re-enrollment token on stdin.
        #[arg(long)]
        token_stdin: bool,
        /// The machine id (else the backend's metadata).
        #[arg(long)]
        machine_id: Option<String>,
        /// The runtime directory.
        #[arg(long, default_value = "/run/ever-instance-agent")]
        run_dir: PathBuf,
        /// Do not bring Tailscale up.
        #[arg(long)]
        skip_tailscale: bool,
        /// The enrollment file is a read-only Secret mount (pods).
        #[arg(long)]
        pod: bool,
    },
    /// Runs the supervisor.
    Run {
        /// `config.toml`.
        #[arg(long, default_value = config::CONFIG_PATH)]
        config: PathBuf,
        /// Extra trust (a private CA).
        #[arg(long)]
        server_ca: Option<PathBuf>,
        /// Enroll first when there is no configuration (pods, IA §2.2).
        #[arg(long)]
        init: bool,
        /// `direct` or `systemd` (default: the configuration's).
        #[arg(long)]
        launcher: Option<String>,
        /// Replay scripts from this directory instead of a harness (tests, smoke).
        #[arg(long)]
        scripted: Option<PathBuf>,
    },
    /// Runs one harness for the systemd launcher (the `ever-harness@` unit).
    HarnessShim {
        /// The run (or `<task>-brief`).
        #[arg(long)]
        run: String,
        /// The runtime directory.
        #[arg(long, default_value = "/run/ever-instance-agent")]
        run_dir: PathBuf,
    },
    /// A Claude Code hook: asks the supervisor over `hook.sock`.
    Hook {
        /// `PreToolUse`, `PostToolUse`, `Stop`, `SessionStart`, `PreCompact`.
        event: String,
        /// The socket.
        #[arg(
            long,
            env = "EVER_HOOK_SOCKET",
            default_value = "/run/ever-instance-agent/hook.sock"
        )]
        socket: PathBuf,
    },
    /// The `ever` MCP server (stdio) for a run.
    McpServe {
        /// The run.
        #[arg(long, env = "EVER_RUN_ID")]
        run: String,
        /// The socket.
        #[arg(
            long,
            env = "EVER_MCP_SOCKET",
            default_value = "/run/ever-instance-agent/mcp.sock"
        )]
        socket: PathBuf,
    },
    /// Starts an MCP server with its leased secrets in its own environment only.
    McpExec {
        /// The server (`tools/mcp.toml` name).
        server: String,
        /// The run.
        #[arg(long, env = "EVER_RUN_ID")]
        run: String,
        /// The socket.
        #[arg(
            long,
            env = "EVER_MCP_SOCKET",
            default_value = "/run/ever-instance-agent/mcp.sock"
        )]
        socket: PathBuf,
        /// The command.
        #[arg(last = true, required = true)]
        command: Vec<String>,
    },
    /// An operator session on a run (run by `operator` through its sudo rule as `ever-agent`, or
    /// by `ever-ops`).
    Attach {
        /// The run.
        run: String,
        /// `view`, `drive` or `takeover`.
        #[arg(long, default_value = "view")]
        mode: String,
        /// Hand the run back (after a take-over).
        #[arg(long)]
        release: bool,
        /// The instruction that goes with `--release`.
        #[arg(long)]
        note: Option<String>,
        /// `tailscale_ssh` or `session_broker`.
        #[arg(long, default_value = "tailscale_ssh")]
        via: String,
        /// The socket.
        #[arg(
            long,
            env = "EVER_ATTACH_SOCKET",
            default_value = "/run/ever-instance-agent/attach.sock"
        )]
        socket: PathBuf,
    },
    /// A run's events, live (tmux window 0).
    Watch {
        /// The run.
        run: String,
        /// The socket.
        #[arg(
            long,
            env = "EVER_ATTACH_SOCKET",
            default_value = "/run/ever-instance-agent/attach.sock"
        )]
        socket: PathBuf,
    },
    /// Window 2 of a take-over: waits for the run's harness to exit, then runs the interactive one.
    TakeoverExec {
        /// The run.
        run: String,
        /// The socket.
        #[arg(
            long,
            env = "EVER_ATTACH_SOCKET",
            default_value = "/run/ever-instance-agent/attach.sock"
        )]
        socket: PathBuf,
        /// The interactive harness.
        #[arg(last = true, required = true)]
        command: Vec<String>,
    },
    /// The instance's state, without secrets.
    Status {
        /// `config.toml`.
        #[arg(long, default_value = config::CONFIG_PATH)]
        config: PathBuf,
        /// JSON.
        #[arg(long)]
        json: bool,
    },
    /// Checks the machine, without secrets.
    Doctor {
        /// `config.toml`.
        #[arg(long, default_value = config::CONFIG_PATH)]
        config: PathBuf,
        /// JSON.
        #[arg(long)]
        json: bool,
    },
    /// Parses the configuration and dry-runs the state migrations.
    Selftest {
        /// `config.toml`.
        #[arg(long, default_value = config::CONFIG_PATH)]
        config: PathBuf,
    },
    /// The data volume unlock (with spec 018's volume key).
    Unlock,
    /// The egress proxy (the agent runtime v1, spec 016 decision 30).
    Egress,
    /// Packs the export roots onto stdout (`export_workspace`'s worker, run as the harness user;
    /// spec 019 decision 44).
    #[command(hide = true)]
    WorkspacePack {
        /// The instance's archive recipient (`age1…`).
        #[arg(long)]
        recipient: String,
        /// `name=path`, once per export root.
        #[arg(long = "root", value_parser = ever_one_instance_agent::export::parse_root)]
        roots: Vec<ever_one_workspace_export::Root>,
    },
    /// Unpacks a restore hand-over from stdin (`restore_workspace`'s worker, run as the harness user;
    /// the restore key is stdin's first line).
    #[command(hide = true)]
    WorkspaceUnpack {
        /// The export's manifest (JSON).
        #[arg(long)]
        manifest: String,
        /// Restore into roots that hold files (their entries are moved aside).
        #[arg(long)]
        overwrite: bool,
        /// `name=path`, once per root to restore.
        #[arg(long = "root", value_parser = ever_one_instance_agent::export::parse_root)]
        roots: Vec<ever_one_workspace_export::Root>,
    },
    /// Removes what an interrupted restore left in its staging directories (run as the harness user).
    #[command(hide = true)]
    WorkspaceClean {
        /// `name=path`, once per root.
        #[arg(long = "root", value_parser = ever_one_instance_agent::export::parse_root)]
        roots: Vec<ever_one_workspace_export::Root>,
    },
}

/// This binary as the harness units start it.
fn agent_bin() -> PathBuf {
    let installed = std::path::Path::new("/usr/local/bin/ever-instance-agent");
    if installed.exists() {
        installed.to_path_buf()
    } else {
        std::env::current_exe().unwrap_or_else(|_| installed.to_path_buf())
    }
}

/// A worker's exit code.
fn exit_code(code: i32) -> ExitCode {
    ExitCode::from(u8::try_from(code).unwrap_or(1))
}

fn out(text: &str) {
    let mut stdout = std::io::stdout().lock();
    let _ = writeln!(stdout, "{text}");
}

fn err(text: &str) {
    let mut stderr = std::io::stderr().lock();
    let _ = writeln!(stderr, "{text}");
}

fn init_logging(level: &str) -> Arc<dyn Fn(&str) + Send + Sync> {
    use tracing_subscriber::prelude::*;
    let filter = tracing_subscriber::EnvFilter::try_from_default_env()
        .map_or_else(|_| cli::log_filter(level), cli::without_messages);
    let (filter, reload) = tracing_subscriber::reload::Layer::new(filter);
    let _ = tracing_subscriber::registry()
        .with(filter)
        .with(
            tracing_subscriber::fmt::layer()
                .json()
                .with_writer(std::io::stderr),
        )
        .try_init();
    Arc::new(move |level: &str| {
        let _ = reload.modify(|f| *f = cli::log_filter(level));
    })
}

#[allow(clippy::too_many_lines, reason = "one arm per subcommand")]
#[tokio::main]
async fn main() -> ExitCode {
    let args = Args::parse();
    match args.command {
        Command::Enroll {
            enroll_file,
            config,
            identity_dir,
            enroll_key,
            image_version_file,
            server_ca,
            token_file,
            token_stdin,
            machine_id,
            run_dir,
            skip_tailscale,
            pod,
        } => {
            init_logging("info");
            let token = if let Some(path) = token_file {
                match enroll::read_material(&path, Material::Vm) {
                    Ok(t) => Some(t),
                    Err(e) => {
                        err(&format!("ever-instance-agent: {e}"));
                        return ExitCode::from(u8::try_from(e.exit_code()).unwrap_or(1));
                    }
                }
            } else if token_stdin {
                let mut t = String::new();
                let _ = std::io::stdin().read_line(&mut t);
                Some(t)
            } else {
                None
            };
            let opts = EnrollOptions {
                enroll_file,
                config_path: config,
                identity_dir: identity_dir.unwrap_or_else(|| config::IdentityConfig::default().dir),
                enroll_key,
                image_version_file,
                server_ca,
                token,
                machine_id,
                run_dir,
                skip_tailscale,
                material: if pod { Material::Pod } else { Material::Vm },
                ..EnrollOptions::default()
            };
            match enroll::enroll(&opts).await {
                Ok(done) => {
                    tracing::info!(instance = %done.config.instance_id, serial = %done.serial, enroll_ms = done.enroll_ms, "enrolled");
                    ExitCode::SUCCESS
                }
                Err(e) => {
                    tracing::error!(error = %e, "enrollment failed");
                    err(&format!("ever-instance-agent: {e}"));
                    ExitCode::from(u8::try_from(e.exit_code()).unwrap_or(1))
                }
            }
        }
        Command::Run {
            config: path,
            server_ca,
            init,
            launcher,
            scripted,
        } => {
            if init && !path.exists() {
                let opts = EnrollOptions {
                    config_path: path.clone(),
                    server_ca: server_ca.clone(),
                    material: Material::Pod,
                    skip_tailscale: true,
                    ..EnrollOptions::default()
                };
                if let Err(e) = enroll::enroll(&opts).await {
                    err(&format!("ever-instance-agent: {e}"));
                    return ExitCode::from(u8::try_from(e.exit_code()).unwrap_or(1));
                }
            }
            let config = match Config::load(&path) {
                Ok(c) => c,
                Err(e) => {
                    err(&format!("ever-instance-agent: {e}"));
                    return ExitCode::from(u8::try_from(config::EX_CONFIG).unwrap_or(78));
                }
            };
            let set_level = init_logging(&config.log_level);
            let launcher: Arc<dyn Launcher> = match launcher
                .as_deref()
                .unwrap_or(config.adapters.launcher.as_str())
            {
                #[cfg(unix)]
                "systemd" => Arc::new(ever_one_instance_agent::launcher::SystemdLauncher::new(
                    &config.paths.run_dir,
                )),
                _ => Arc::new(DirectLauncher),
            };
            let scripted_mode = scripted.is_some();
            let built = match cli::adapters(
                &config,
                scripted,
                &launcher,
                &cli::boot_secret(&config.paths.run_dir),
            ) {
                Ok(b) => b,
                Err(e) => {
                    err(&format!("ever-instance-agent: {e:#}"));
                    return ExitCode::from(70);
                }
            };
            // The tmux socket's directory exists before any harness unit starts (the units list
            // it among their writable paths).
            #[cfg(unix)]
            if let Some(dir) = config.sessions.tmux_socket.parent() {
                let _ = std::fs::create_dir_all(dir);
                ever_one_instance_agent::launcher::shared_with_harness(dir, 0o0770);
            }
            #[cfg(unix)]
            let sessions = Some(Arc::new(ever_one_instance_agent::sessions::Sessions {
                launcher: launcher.clone(),
                socket: config.sessions.tmux_socket.clone(),
                agent_bin: agent_bin(),
                recordings: config.paths.recordings.clone(),
                tmux: PathBuf::from("tmux"),
                attach_socket: config.paths.run_dir.join("attach.sock"),
                server: Arc::default(),
            }));
            #[cfg(not(unix))]
            let sessions = None;
            let opts = app::RunOptions {
                config: config.clone(),
                server_ca,
                release_key: PathBuf::from(config::RELEASE_KEY_PATH),
                enroll_key: PathBuf::from(config::ENROLL_KEY_PATH),
                adapters: built.map.clone(),
                runtime: scripted_mode
                    .then_some(ever_one_instance_proto::routes::RuntimeKind::ClaudeCode),
                launcher,
                ipc_uids: Some(cli::harness_uids()),
                metrics: true,
                tick: Duration::from_secs(1),
                bao_timing: ever_one_instance_agent::secrets::BaoTiming::default(),
                log_level: Some(set_level),
                sessions,
                attach_roles: Some(cli::attach_roles()),
                workspace_exe: Some(agent_bin()),
            };
            let running = match Box::pin(app::start(opts)).await {
                Ok(r) => r,
                Err(e) => {
                    tracing::error!(error = %format!("{e:#}"), "start failed");
                    err(&format!("ever-instance-agent: {e:#}"));
                    return ExitCode::from(75);
                }
            };
            built.connect(&running.handle);
            let _ = ever_one_instance_agent::notify::sd_notify("READY=1");
            let metrics = running.metrics.clone();
            let watchdog = tokio::spawn(async move {
                let mut every = tokio::time::interval(Duration::from_secs(20));
                loop {
                    every.tick().await;
                    // Only while the supervisor loop turns (IA §10.1).
                    if metrics.alive(Duration::from_secs(60)) {
                        let _ = ever_one_instance_agent::notify::sd_notify("WATCHDOG=1");
                    }
                }
            });
            cli::wait_for_signal().await;
            tracing::info!("stopping");
            let _ = ever_one_instance_agent::notify::sd_notify("STOPPING=1");
            watchdog.abort();
            running.stop().await;
            ExitCode::SUCCESS
        }
        Command::HarnessShim { run, run_dir } => {
            #[cfg(unix)]
            {
                init_logging("info");
                let peer = nix::unistd::User::from_name("ever-agent")
                    .ok()
                    .flatten()
                    .map(|u| u.uid.as_raw());
                match ever_one_instance_agent::launcher::harness_shim(&run_dir, &run, peer).await {
                    Ok(code) => ExitCode::from(u8::try_from(code.clamp(0, 255)).unwrap_or(1)),
                    Err(e) => {
                        err(&format!("ever-instance-agent: {e:#}"));
                        ExitCode::from(71)
                    }
                }
            }
            #[cfg(not(unix))]
            {
                let _ = (run, run_dir);
                err("ever-instance-agent: harness-shim needs Linux");
                ExitCode::from(69)
            }
        }
        Command::Hook { event, socket } => {
            let mut text = String::new();
            let _ = std::io::Read::read_to_string(&mut std::io::stdin(), &mut text);
            let input: serde_json::Value =
                serde_json::from_str(&text).unwrap_or(serde_json::Value::Null);
            let run_id = std::env::var("EVER_RUN_ID").ok();
            let answer = ever_one_instance_agent::hook::answer(
                &event,
                &input,
                run_id.as_deref(),
                |request| async move {
                    #[cfg(unix)]
                    {
                        ever_one_instance_agent::ipc::call(&socket, &request).await
                    }
                    #[cfg(not(unix))]
                    {
                        let _ = (&socket, request);
                        Err(anyhow::anyhow!("hook.sock needs Linux"))
                    }
                },
            )
            .await;
            if !answer.stdout.is_empty() {
                out(&answer.stdout);
            }
            ExitCode::from(u8::try_from(answer.code).unwrap_or(0))
        }
        Command::McpServe { run, socket } => {
            #[cfg(unix)]
            {
                match ever_one_instance_agent::mcp::serve_stdio(&socket, &run).await {
                    Ok(()) => ExitCode::SUCCESS,
                    Err(e) => {
                        err(&format!("ever-instance-agent: {e:#}"));
                        ExitCode::from(74)
                    }
                }
            }
            #[cfg(not(unix))]
            {
                let _ = (run, socket);
                err("ever-instance-agent: mcp-serve needs Linux");
                ExitCode::from(69)
            }
        }
        Command::McpExec {
            server,
            run,
            socket,
            command,
        } => {
            #[cfg(unix)]
            {
                match ever_one_instance_agent::mcp::exec(&socket, &run, &server, &command).await {
                    Ok(never) => match never {},
                    Err(e) => {
                        err(&format!("ever-instance-agent: {e:#}"));
                        ExitCode::from(71)
                    }
                }
            }
            #[cfg(not(unix))]
            {
                let _ = (server, run, socket, command);
                err("ever-instance-agent: mcp-exec needs Linux");
                ExitCode::from(69)
            }
        }
        Command::Status { config: path, json } => match cli::status(&path).await {
            Ok(v) => {
                out(&if json { v.to_string() } else { cli::human(&v) });
                ExitCode::SUCCESS
            }
            Err(e) => {
                err(&format!("ever-instance-agent: {e:#}"));
                ExitCode::from(1)
            }
        },
        Command::Doctor { config: path, json } => {
            let report = cli::doctor(&path).await;
            let ok = report["ok"].as_bool().unwrap_or(false);
            out(&if json {
                report.to_string()
            } else {
                cli::human(&report)
            });
            if ok {
                ExitCode::SUCCESS
            } else {
                ExitCode::from(1)
            }
        }
        Command::Selftest { config: path } => match cli::selftest(&path).await {
            Ok(()) => {
                out("selftest: ok");
                ExitCode::SUCCESS
            }
            Err(e) => {
                err(&format!("selftest: {e:#}"));
                ExitCode::from(1)
            }
        },
        Command::Attach {
            run,
            mode,
            release,
            note,
            via,
            socket,
        } => {
            #[cfg(unix)]
            {
                ExitCode::from(cli::attach(&socket, &run, &mode, release, note, &via).await)
            }
            #[cfg(not(unix))]
            {
                let _ = (run, mode, release, note, via, socket);
                err("ever-instance-agent: attach needs Linux");
                ExitCode::from(69)
            }
        }
        Command::Watch { run, socket } => {
            #[cfg(unix)]
            {
                ExitCode::from(cli::watch(&socket, &run).await)
            }
            #[cfg(not(unix))]
            {
                let _ = (run, socket);
                err("ever-instance-agent: watch needs Linux");
                ExitCode::from(69)
            }
        }
        Command::TakeoverExec {
            run,
            socket,
            command,
        } => {
            #[cfg(unix)]
            {
                ExitCode::from(cli::takeover_exec(&socket, &run, &command).await)
            }
            #[cfg(not(unix))]
            {
                let _ = (run, socket, command);
                err("ever-instance-agent: takeover-exec needs Linux");
                ExitCode::from(69)
            }
        }
        Command::WorkspacePack { recipient, roots } => exit_code(
            ever_one_instance_agent::export::pack_main(&recipient, &roots),
        ),
        Command::WorkspaceUnpack {
            manifest,
            overwrite,
            roots,
        } => exit_code(ever_one_instance_agent::export::unpack_main(
            &manifest, overwrite, &roots,
        )),
        Command::WorkspaceClean { roots } => {
            exit_code(ever_one_instance_agent::export::clean_main(&roots))
        }
        Command::Unlock => {
            err(
                "ever-instance-agent unlock: the data-volume unlock comes with machine identity and unlock; this runtime version does not unlock volumes.",
            );
            ExitCode::from(69)
        }
        Command::Egress => {
            err(
                "ever-instance-agent egress: the egress proxy comes with the agent runtime v1; the image's nftables layer is the enforcing egress control.",
            );
            ExitCode::from(69)
        }
    }
}
