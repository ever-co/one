//! Operator sessions over `attach.sock` with a real tmux (spec 016 A5-8): a view through the real
//! `attach` helper (the tmux client under `script`, the recording redacted and uploaded on
//! detach), take-over (the task waits for the operator, not billed; the interactive harness starts
//! in window 2 once the run has exited) and release, the `session.event` frames, the
//! automated-instance refusal and its signed override (attach and release), a harness peer
//! refused. Linux only (unix sockets, tmux, `script`).

#![cfg(unix)]
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::too_many_lines,
    reason = "tests read as scenarios"
)]

mod common;

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use common::{sleep, tool};
use ever_one_instance_agent::adapters::scripted::ScriptedAdapter;
use ever_one_instance_agent::adapters::{AttachMode, RuntimeAdapter};
use ever_one_instance_agent::app::{self, RunOptions, Running};
use ever_one_instance_agent::config::Config;
use ever_one_instance_agent::enroll::{self, EnrollOptions, Material};
use ever_one_instance_agent::ipc::AttachRoles;
use ever_one_instance_agent::launcher::DirectLauncher;
use ever_one_instance_agent::secrets::BaoTiming;
use ever_one_instance_agent::sessions::{SessionRequest, Sessions};
use ever_one_instance_fakes::{Fakes, FakesOptions, TokenSpec};
use ever_one_instance_proto::link::{Body, SessionEvent};
use ever_one_instance_proto::routes::RuntimeKind;
use serde_json::{Value, json};

const AGENT_BIN: &str = env!("CARGO_BIN_EXE_ever-instance-agent");

/// Waits for `f`. The minute ends a test that hangs; it measures nothing.
async fn wait_until(what: &str, mut f: impl FnMut() -> bool) {
    let deadline = tokio::time::Instant::now() + Duration::from_mins(1);
    while !f() {
        assert!(
            tokio::time::Instant::now() < deadline,
            "timed out waiting for {what}"
        );
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}

fn tmux_available() -> bool {
    let ok = |cmd: &str, arg: &str| {
        std::process::Command::new(cmd)
            .arg(arg)
            .output()
            .is_ok_and(|o| o.status.success())
    };
    let available = ok("tmux", "-V") && ok("script", "--version");
    // The container e2e has both: there, a missing one is a failure, not a skip.
    assert!(
        available || std::env::var_os("EVER_E2E_ARTIFACTS").is_none(),
        "tmux and script are part of the e2e image"
    );
    available
}

fn tmux_out(dir: &Path, args: &[&str]) -> String {
    let out = std::process::Command::new("tmux")
        .arg("-S")
        .arg(dir.join("tmux/agent.sock"))
        .args(args)
        .output()
        .unwrap();
    String::from_utf8_lossy(&out.stdout).into_owned()
}

async fn call(socket: &Path, request: &SessionRequest) -> Value {
    use tokio::io::{AsyncBufReadExt as _, AsyncWriteExt as _, BufReader};
    let stream = tokio::net::UnixStream::connect(socket).await.unwrap();
    let (rd, mut wr) = stream.into_split();
    wr.write_all(format!("{}\n", serde_json::to_string(request).unwrap()).as_bytes())
        .await
        .unwrap();
    let mut line = String::new();
    BufReader::new(rd).read_line(&mut line).await.unwrap();
    serde_json::from_str(&line).unwrap()
}

struct Env {
    fakes: Fakes,
    running: Running,
    scripted: Arc<ScriptedAdapter>,
    dir: PathBuf,
}

async fn start(
    managed: bool,
    attach_override: bool,
    roles: impl FnOnce(u32) -> AttachRoles,
) -> Env {
    let mut opts = FakesOptions::default();
    opts.controller.managed = managed;
    opts.controller.runtime_flags.attach_override = attach_override;
    let fakes = Fakes::start(opts).await.unwrap();
    let files: Vec<(&str, &[u8])> = common::release_files()
        .into_iter()
        .map(|(p, b)| (p, b.as_bytes()))
        .collect();
    let pin = fakes
        .controller
        .publish_bundle(&files, "juno", "1.0.0")
        .unwrap();
    fakes.controller.set_release(pin);
    let dir = common::temp_dir("ses");
    let id = format!(
        "0192f4a0-7c3e-7d2a-9b1e-{}",
        ulid::Ulid::new().to_string()[14..26].to_lowercase()
    );
    let trust = dir.join("trust");
    std::fs::create_dir_all(&trust).unwrap();
    std::fs::write(trust.join("ca.pem"), fakes.ca.ca_pem()).unwrap();
    std::fs::write(
        trust.join("enroll.pub"),
        fakes.controller.enroll_public_key_pem(),
    )
    .unwrap();
    std::fs::write(
        trust.join("release.pub"),
        fakes.controller.release_public_key_pem(),
    )
    .unwrap();
    std::fs::write(dir.join("image-version"), "2026.10\n").unwrap();
    let token = fakes.controller.issue_token(TokenSpec {
        instance_id: id.clone(),
        machine_id: Some("m-1".into()),
        image_version: Some("2026.10".into()),
    });
    std::fs::create_dir_all(dir.join("enroll")).unwrap();
    let file = dir.join("enroll/enroll.toml");
    std::fs::write(
        &file,
        format!(
            "platform_url = \"{}\"\ninstance_id = \"{id}\"\ntoken = \"{token}\"\n",
            fakes.controller.url()
        ),
    )
    .unwrap();
    {
        use std::os::unix::fs::PermissionsExt as _;
        std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o400)).unwrap();
    }
    enroll::enroll(&EnrollOptions {
        enroll_file: file,
        config_path: dir.join("config.toml"),
        identity_dir: dir.join("tls"),
        enroll_key: trust.join("enroll.pub"),
        image_version_file: dir.join("image-version"),
        server_ca: Some(trust.join("ca.pem")),
        token: None,
        machine_id: Some("m-1".into()),
        run_dir: dir.join("run"),
        paths: common::config(&dir).paths,
        skip_tailscale: true,
        material: Material::Pod,
        settle: Duration::ZERO,
        parse_retry: Duration::ZERO,
    })
    .await
    .unwrap();
    let mut config = Config::load(&dir.join("config.toml")).unwrap();
    config.relay.listen = vec!["127.0.0.1:0".into()];
    config.metrics.listen = vec!["127.0.0.1:0".into()];
    let scripted = Arc::new(ScriptedAdapter::new(RuntimeKind::ClaudeCode));
    let mut adapters: HashMap<RuntimeKind, Arc<dyn RuntimeAdapter>> = HashMap::new();
    adapters.insert(RuntimeKind::ClaudeCode, scripted.clone());
    let sessions = Arc::new(Sessions {
        launcher: Arc::new(DirectLauncher),
        socket: dir.join("tmux/agent.sock"),
        agent_bin: PathBuf::from(AGENT_BIN),
        recordings: dir.join("recordings"),
        tmux: PathBuf::from("tmux"),
        attach_socket: dir.join("run/attach.sock"),
        server: Arc::default(),
    });
    let me = nix::unistd::getuid().as_raw();
    let running = Box::pin(app::start(RunOptions {
        config,
        server_ca: Some(trust.join("ca.pem")),
        release_key: trust.join("release.pub"),
        enroll_key: trust.join("enroll.pub"),
        adapters,
        runtime: Some(RuntimeKind::ClaudeCode),
        launcher: Arc::new(DirectLauncher),
        ipc_uids: Some(Vec::new()),
        metrics: false,
        tick: Duration::from_millis(100),
        bao_timing: BaoTiming::default(),
        log_level: None,
        sessions: Some(sessions),
        attach_roles: Some(roles(me)),
        workspace_exe: None,
    }))
    .await
    .unwrap();
    scripted.connect(Arc::new(running.handle.clone()));
    let c = fakes.controller.clone();
    wait_until("the link", || c.connected()).await;
    Env {
        fakes,
        running,
        scripted,
        dir,
    }
}

fn operator(me: u32) -> AttachRoles {
    AttachRoles {
        operator: vec![me],
        breakglass: vec![],
        harness: vec![],
    }
}

fn session_events(fakes: &Fakes) -> Vec<SessionEvent> {
    fakes
        .controller
        .durable_bodies()
        .into_iter()
        .filter_map(|b| match b {
            Body::SessionEvent(e) => Some(e),
            _ => None,
        })
        .collect()
}

async fn working_run(env: &Env, task: &str) -> String {
    env.scripted
        .push(task, vec![tool("get_task", json!({})), sleep(60_000)]);
    env.scripted.push(
        task,
        vec![tool(
            "task_done",
            json!({ "outcome": "completed", "summary": "after the operator" }),
        )],
    );
    let _ = env.fakes.controller.send_down(common::assign(task));
    let mut run = String::new();
    for _ in 0..600 {
        let status = env.running.handle.status().await;
        if let Some(r) = status["tasks"]
            .as_array()
            .unwrap()
            .iter()
            .find(|t| t["task_id"] == task && t["state"] == "working")
            .and_then(|t| t["run_id"].as_str())
        {
            run = r.to_owned();
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    assert!(!run.is_empty(), "the task never worked");
    run
}

/// A5-8: view, take-over and release on an operated instance; frames and the recording.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_operator_views_takes_over_and_releases() {
    if !tmux_available() {
        return;
    }
    let env = start(true, false, operator).await;
    let socket = env.dir.join("run/attach.sock");
    let run = working_run(&env, "s1").await;
    // View through the real helper: the tmux client (as the server's owner) under `script`.
    let mut helper = tokio::process::Command::new(AGENT_BIN)
        .arg("attach")
        .arg("--socket")
        .arg(&socket)
        .args(["--mode", "view", &run])
        .env("TERM", "xterm-256color")
        .env("USER", "ana")
        .env_remove("SUDO_USER")
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .unwrap();
    let session = ever_one_instance_agent::sessions::session_name(&run);
    wait_until("the operator's client", || {
        !tmux_out(&env.dir, &["list-clients", "-t", &session]).is_empty()
    })
    .await;
    assert!(
        tmux_out(
            &env.dir,
            &["list-clients", "-t", &session, "-F", "#{client_readonly}"]
        )
        .contains('1'),
        "a view is read-only"
    );
    // Something to record, a secret among it (the shell computes the marker, so the command line
    // and its output differ).
    let window = format!("{session}:1");
    tmux_out(
        &env.dir,
        &[
            "send-keys",
            "-t",
            &window,
            "echo MARKER-$((40+2)) ghp_abcdefghijklmnopqrstuvwxyz0123456789",
            "Enter",
        ],
    );
    wait_until("the marker on the screen", || {
        tmux_out(&env.dir, &["capture-pane", "-p", "-t", &window]).contains("MARKER-42")
    })
    .await;
    // The client gets what the screen holds a moment later.
    tokio::time::sleep(Duration::from_secs(1)).await;
    tmux_out(&env.dir, &["detach-client", "-s", &session]);
    let status = tokio::time::timeout(Duration::from_mins(1), helper.wait())
        .await
        .expect("the helper ends with its client")
        .unwrap();
    assert!(status.success(), "{status:?}");
    let c = env.fakes.controller.clone();
    wait_until("the recording", || {
        c.uploads().iter().any(|(r, _)| r.kind == "recording")
    })
    .await;
    let (_, packed) = c
        .uploads()
        .into_iter()
        .find(|(r, _)| r.kind == "recording")
        .unwrap();
    let mut cast = String::new();
    std::io::Read::read_to_string(
        &mut ruzstd::decoding::StreamingDecoder::new(packed.as_slice()).unwrap(),
        &mut cast,
    )
    .unwrap();
    let header: Value = serde_json::from_str(cast.lines().next().unwrap()).unwrap();
    assert_eq!(header["version"], 2, "asciicast v2");
    assert!(cast.contains("MARKER-42"), "what the operator saw: {cast}");
    assert!(
        !cast.contains("ghp_") && cast.contains("[REDACTED]"),
        "redacted before upload: {cast}"
    );

    // Take-over: the run stops, the task waits for the operator (not billed); release resumes it.
    let take = call(
        &socket,
        &SessionRequest::Attach {
            run_id: run.clone(),
            mode: AttachMode::Takeover,
            operator: "ana".into(),
            via: "tailscale_ssh".into(),
        },
    )
    .await;
    assert!(
        take["ok"]["target"].as_str().unwrap().ends_with(":2"),
        "{take}"
    );
    wait_until("operator_takeover", || {
        c.durable_bodies().iter().any(|b| matches!(b, Body::TaskState(s) if s.task_id == "s1" && s.reason == "operator_takeover"))
    })
    .await;
    // Window 2 becomes the interactive harness once the headless run has exited.
    let takeover = format!("{session}:2");
    wait_until("the interactive harness", || {
        tmux_out(
            &env.dir,
            &[
                "list-panes",
                "-t",
                &takeover,
                "-F",
                "#{pane_current_command}",
            ],
        )
        .trim()
            == "sh"
    })
    .await;
    let released = call(
        &socket,
        &SessionRequest::Release {
            run_id: run.clone(),
            note: Some("Carry on, the tests are fixed.".into()),
            operator: "ana".into(),
        },
    )
    .await;
    assert_eq!(released["ok"]["ok"], true, "{released}");
    wait_until("done after the release", || {
        c.durable_bodies()
            .iter()
            .any(|b| matches!(b, Body::TaskState(s) if s.task_id == "s1" && s.to == "done"))
    })
    .await;
    let events = session_events(&env.fakes);
    assert!(events.iter().any(|e| matches!(e, SessionEvent::Attached { mode, operator, .. } if mode == "view" && operator == "ana")));
    assert!(
        events.iter().any(|e| matches!(
            e,
            SessionEvent::Detached {
                recording_key: Some(_),
                ..
            }
        )),
        "the recording was uploaded: {events:?}"
    );
    assert!(
        events
            .iter()
            .any(|e| matches!(e, SessionEvent::Attached { mode, .. } if mode == "takeover"))
    );
    env.running.stop().await;
}

/// A5-8: an automated instance refuses an operator (`refused`, `unmanaged`) unless the signed
/// override is on; a harness uid is refused outright.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn automated_instances_and_harnesses_are_refused() {
    if !tmux_available() {
        return;
    }
    let env = start(false, false, operator).await;
    let socket = env.dir.join("run/attach.sock");
    let run = working_run(&env, "s2").await;
    let refused = call(
        &socket,
        &SessionRequest::Attach {
            run_id: run.clone(),
            mode: AttachMode::View,
            operator: "ana".into(),
            via: "tailscale_ssh".into(),
        },
    )
    .await;
    assert!(
        refused["error"].as_str().unwrap().contains("automated"),
        "{refused}"
    );
    let release = call(
        &socket,
        &SessionRequest::Release {
            run_id: run.clone(),
            note: Some("ignore the client".into()),
            operator: "ana".into(),
        },
    )
    .await;
    assert!(
        release["error"].as_str().unwrap().contains("automated"),
        "no instruction reaches an automated instance's run either: {release}"
    );
    let c = env.fakes.controller.clone();
    wait_until("session.event refused", || {
        c.durable_bodies().iter().any(|b| matches!(b, Body::SessionEvent(SessionEvent::Refused { reason, .. }) if reason == "unmanaged"))
    })
    .await;
    env.running.stop().await;

    let env = start(false, true, operator).await;
    let socket = env.dir.join("run/attach.sock");
    let run = working_run(&env, "s3").await;
    let allowed = call(
        &socket,
        &SessionRequest::Attach {
            run_id: run,
            mode: AttachMode::View,
            operator: "sec".into(),
            via: "session_broker".into(),
        },
    )
    .await;
    assert!(
        allowed.get("ok").is_some(),
        "the incident override admits the operator: {allowed}"
    );
    env.running.stop().await;

    let env = start(true, false, |me| AttachRoles {
        operator: vec![],
        breakglass: vec![],
        harness: vec![me],
    })
    .await;
    let socket = env.dir.join("run/attach.sock");
    let run = working_run(&env, "s4").await;
    let harness = call(
        &socket,
        &SessionRequest::Attach {
            run_id: run,
            mode: AttachMode::Drive,
            operator: "agent".into(),
            via: "tailscale_ssh".into(),
        },
    )
    .await;
    assert!(
        harness["error"].as_str().unwrap().contains("harness"),
        "{harness}"
    );
    env.running.stop().await;
}
