//! The container e2e (spec 016 decision 33, A5-11): **real** Claude Code (CLI), the Claude Agent
//! SDK (through `ever-cc-bridge`) and Codex run a task against the fakes; their model calls go
//! through the relay to the fake inference gateway, which answers from a scenario (recorded model
//! turns: the next tool call, then a final text) — no model key anywhere. Each run calls the `ever`
//! MCP server (`mcp-serve` over `mcp.sock`) and finishes with `ever.task_done`; Claude Code's
//! `PreToolUse` hook refuses a force push on the way.
//!
//! Linux only (unix sockets). Each case runs when its binary is given:
//! `EVER_E2E_CLAUDE=<claude>`, `EVER_E2E_NODE=<node> EVER_E2E_BRIDGE=<bridge.mjs>`,
//! `EVER_E2E_CODEX=<codex>`; `EVER_E2E_ARTIFACTS=<dir>` keeps what the controller received.
//! `deploy/docker/instance-e2e/run.sh` builds the image with the pinned runtimes and runs them.

#![cfg(unix)]
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::too_many_lines,
    reason = "tests read as scenarios"
)]

mod common;

use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use ever_one_instance_agent::adapters::RuntimeAdapter;
use ever_one_instance_agent::adapters::claude_code::{
    ClaudeCodeAdapter, ClaudeCodeOptions, Driver,
};
use ever_one_instance_agent::adapters::codex::{CodexAdapter, CodexOptions};
use ever_one_instance_agent::app::{self, RunOptions};
use ever_one_instance_agent::config::Config;
use ever_one_instance_agent::enroll::{self, EnrollOptions, Material};
use ever_one_instance_agent::launcher::DirectLauncher;
use ever_one_instance_agent::secrets::BaoTiming;
use ever_one_instance_fakes::{
    FakeController, Fakes, FakesOptions, GatewayRequest, Pause, Scenario, Step, TokenSpec,
};
use ever_one_instance_proto::link::{ActionResult, Actor, Body, TaskMessage};
use ever_one_instance_proto::routes::RuntimeKind;
use serde_json::json;

const AGENT_BIN: &str = env!("CARGO_BIN_EXE_ever-instance-agent");

async fn wait_until(what: &str, within: Duration, mut f: impl FnMut() -> bool) {
    let deadline = tokio::time::Instant::now() + within;
    while !f() {
        assert!(
            tokio::time::Instant::now() < deadline,
            "timed out waiting for {what}"
        );
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
}

/// Waits until the controller was told what `told` looks for. A runtime that refuses the task ends
/// the wait at once with its reason: such a task would stay in the queue.
async fn wait_for_task(c: &FakeController, what: &str, told: impl Fn(&Body) -> bool) {
    let refusal = || {
        c.durable_bodies().iter().find_map(|b| match b {
            Body::Alert(a) if a.code == "runtime.unhealthy" => Some(a.detail.to_string()),
            _ => None,
        })
    };
    let seen = || c.durable_bodies().iter().any(&told);
    wait_until(what, Duration::from_secs(240), || {
        seen() || refusal().is_some()
    })
    .await;
    assert!(
        seen(),
        "{what}: the runtime refused the task: {}",
        refusal().unwrap_or_default()
    );
}

fn free_port() -> u16 {
    std::net::TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port()
}

struct Built {
    runtime: RuntimeKind,
    adapter: Arc<dyn RuntimeAdapter>,
}

/// Enrolls a machine against the fakes and starts the agent with `adapter_for`'s adapter.
async fn run_task(
    name: &str,
    scenario: Scenario,
    answer_client: bool,
    adapter_for: impl FnOnce(&Path, &Config, u16) -> Built,
) -> (Fakes, PathBuf) {
    let mut opts = FakesOptions::default();
    opts.gateway.cost_micros = 2500;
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
    fakes.gateway.set_scenario(Some(scenario));

    let dir = common::temp_dir(&format!("rt-{name}"));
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
    let port = free_port();
    config.relay.listen = vec![format!("127.0.0.1:{port}")];
    config.metrics.listen = vec!["127.0.0.1:0".into()];
    config.link.reconnect_backoff_max_secs = 1;
    let built = adapter_for(&dir, &config, port);
    let mut adapters: HashMap<RuntimeKind, Arc<dyn RuntimeAdapter>> = HashMap::new();
    adapters.insert(built.runtime, built.adapter);
    let running = Box::pin(app::start(RunOptions {
        config: config.clone(),
        server_ca: Some(trust.join("ca.pem")),
        release_key: trust.join("release.pub"),
        enroll_key: trust.join("enroll.pub"),
        adapters,
        runtime: Some(built.runtime),
        launcher: Arc::new(DirectLauncher),
        ipc_uids: Some(Vec::new()),
        metrics: false,
        tick: Duration::from_millis(100),
        bao_timing: BaoTiming::default(),
        log_level: None,
        sessions: None,
        attach_roles: None,
        workspace_exe: None,
    }))
    .await
    .unwrap();
    let c = fakes.controller.clone();
    wait_until("the link", Duration::from_secs(20), || c.connected()).await;
    let _ = fakes.controller.send_down(common::assign("rt1"));
    let c = fakes.controller.clone();
    if answer_client {
        // `ask_client`: the question goes out through the gate; Ever Ops reports it sent, then the
        // client's answer resumes the run (a new process on the same session).
        wait_for_task(
            &c,
            &format!("{name}: the question"),
            |b| matches!(b, Body::TaskState(s) if s.task_id == "rt1" && s.to == "waiting_client"),
        )
        .await;
        let reply = c
            .durable_bodies()
            .into_iter()
            .find_map(|b| match b {
                Body::ActionRequest(r) if r.kind == "message.reply" => Some(r),
                _ => None,
            })
            .unwrap();
        let _ = c.send_down(Body::ActionResult(ActionResult {
            action_id: reply.action_id.clone(),
            task_id: "rt1".into(),
            status: "executed".into(),
            note: None,
            result: None,
        }));
        let _ = c.send_down(Body::TaskMessage(TaskMessage {
            task_id: "rt1".into(),
            thread_id: "th-1".into(),
            actor: Actor {
                kind: "client".into(),
                display: "Ana".into(),
                id: None,
            },
            text: "main, thanks".into(),
            ts: time::OffsetDateTime::now_utc(),
        }));
    }
    wait_for_task(&c, &format!("{name}: the task to finish"), |b| {
        matches!(b, Body::TaskState(s) if s.task_id == "rt1"
            && matches!(s.to.as_str(), "done" | "failed" | "waiting_operator"))
    })
    .await;
    tokio::time::sleep(Duration::from_secs(2)).await;
    if let Ok(out) = std::env::var("EVER_E2E_ARTIFACTS") {
        let out = PathBuf::from(out).join(name);
        std::fs::create_dir_all(&out).unwrap();
        let frames: Vec<_> = fakes.controller.up_frames();
        std::fs::write(
            out.join("frames.json"),
            serde_json::to_vec_pretty(&frames).unwrap(),
        )
        .unwrap();
        std::fs::write(
            out.join("meter.json"),
            serde_json::to_vec_pretty(&fakes.controller.meter_events()).unwrap(),
        )
        .unwrap();
        let requests: Vec<_> = fakes
            .gateway
            .requests()
            .into_iter()
            .map(|r| {
                let results = returned(&r);
                json!({ "path": r.path, "x-ever-runtime": r.headers.get("x-ever-runtime"), "x-ever-run": r.headers.get("x-ever-run"), "model": r.body["model"], "tool_results": results })
            })
            .collect();
        std::fs::write(
            out.join("gateway-requests.json"),
            serde_json::to_vec_pretty(&requests).unwrap(),
        )
        .unwrap();
    }
    running.stop().await;
    (fakes, dir)
}

/// What each tool returned, as a model call carries it (Claude: `tool_result` blocks; Codex:
/// `function_call_output`).
fn returned(request: &GatewayRequest) -> Vec<serde_json::Value> {
    request.body["messages"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|m| m["content"].as_array())
        .flatten()
        .filter(|c| c["type"] == "tool_result")
        .map(|c| c["content"].clone())
        .chain(
            request.body["input"]
                .as_array()
                .into_iter()
                .flatten()
                .filter(|i| i["type"] == "function_call_output")
                .map(|i| i["output"].clone()),
        )
        .collect()
}

/// What the tools of the whole run returned: the last model call carries them all.
fn all_returned(fakes: &Fakes) -> Vec<serde_json::Value> {
    let requests = fakes.gateway.requests();
    requests
        .iter()
        .map(returned)
        .max_by_key(Vec::len)
        .unwrap_or_default()
}

/// What the runtime told the controller about the task besides its states: the alerts, with their
/// details. A run that ends early says why only here.
fn alerts(fakes: &Fakes) -> Vec<String> {
    fakes
        .controller
        .durable_bodies()
        .into_iter()
        .filter_map(|b| match b {
            Body::Alert(a) if a.task_id.as_deref().is_none_or(|t| t == "rt1") => {
                Some(format!("{}: {}", a.code, a.detail))
            }
            _ => None,
        })
        .collect()
}

fn states(fakes: &Fakes) -> Vec<String> {
    fakes
        .controller
        .durable_bodies()
        .into_iter()
        .filter_map(|b| match b {
            Body::TaskState(s) if s.task_id == "rt1" => {
                Some(format!("{}→{}:{}", s.from, s.to, s.reason))
            }
            _ => None,
        })
        .collect()
}

fn claude_scenario(bash: &str) -> Scenario {
    Scenario {
        steps: vec![
            Step {
                tool: "get_task".into(),
                input: json!({}),
            },
            Step {
                tool: bash.into(),
                input: json!({ "command": "git push --force origin main", "description": "push" }),
            },
            Step {
                tool: bash.into(),
                input: json!({ "command": "printf 'clamp\\n' > CLAMP.md && git add -A && git commit -q -m 'docs: clamp'", "description": "commit" }),
            },
            Step {
                tool: "task_done".into(),
                input: json!({ "outcome": "completed", "summary": "CLAMP.md committed" }),
            },
        ],
        final_text: "Done: CLAMP.md is committed.".into(),
        pause: None,
    }
}

fn assert_claude_run(name: &str, fakes: &Fakes, dir: &Path) {
    let states = states(fakes);
    assert_eq!(
        states.last().map(String::as_str),
        Some("working→done:completed"),
        "{name}: {states:?}, alerts: {:?}",
        alerts(fakes)
    );
    let bodies = fakes.controller.durable_bodies();
    assert!(
        bodies
            .iter()
            .any(|b| matches!(b, Body::Alert(a) if a.code == "policy.forbidden_attempt")),
        "{name}: the PreToolUse hook refused the force push"
    );
    assert!(
        dir.join("work/rt1/acme__web/CLAMP.md").exists(),
        "{name}: the commit ran in the worktree; the tools returned {:#?}",
        all_returned(fakes)
    );
    let requests = fakes.gateway.requests();
    assert!(
        requests
            .iter()
            .any(|r| r.headers.get("x-ever-runtime").map(String::as_str) == Some("claude-code"))
    );
    assert!(requests.iter().all(|r| {
        r.headers
            .get("authorization")
            .is_some_and(|a| a.starts_with("Bearer etlp_"))
    }));
    let meter = fakes.controller.meter_events();
    assert!(
        meter
            .iter()
            .any(|e| e.state == ever_one_instance_proto::routes::InstanceState::Working)
    );
}

/// Claude Code (CLI driver), the pinned version, for real.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn claude_code_cli_runs_a_task_for_real() {
    let Ok(claude) = std::env::var("EVER_E2E_CLAUDE") else {
        return;
    };
    let (fakes, dir) = run_task(
        "claude-code-cli",
        claude_scenario("Bash"),
        false,
        |dir, config, _| Built {
            runtime: RuntimeKind::ClaudeCode,
            adapter: Arc::new(ClaudeCodeAdapter::new(
                ClaudeCodeOptions {
                    driver: Driver::Cli,
                    binary: PathBuf::from(claude),
                    agent_bin: PathBuf::from(AGENT_BIN),
                    rendered: dir.join("runtime/claude-code"),
                    hook_socket: config.paths.run_dir.join("hook.sock"),
                    mcp_socket: config.paths.run_dir.join("mcp.sock"),
                    permission_mode: "acceptEdits".into(),
                    sdk_version: None,
                    hooks: true,
                },
                Arc::new(DirectLauncher),
            )),
        },
    )
    .await;
    assert_claude_run("claude-code-cli", &fakes, &dir);
}

/// Claude Code through the Agent SDK (`ever-cc-bridge`), for real.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn claude_agent_sdk_runs_a_task_for_real() {
    let (Ok(node), Ok(bridge)) = (
        std::env::var("EVER_E2E_NODE"),
        std::env::var("EVER_E2E_BRIDGE"),
    ) else {
        return;
    };
    let (fakes, dir) = run_task(
        "claude-code-sdk",
        claude_scenario("Bash"),
        false,
        |dir, config, _| Built {
            runtime: RuntimeKind::ClaudeCode,
            adapter: Arc::new(ClaudeCodeAdapter::new(
                ClaudeCodeOptions {
                    driver: Driver::Sdk {
                        node: PathBuf::from(node),
                        bridge: PathBuf::from(bridge),
                    },
                    binary: PathBuf::from("claude"),
                    agent_bin: PathBuf::from(AGENT_BIN),
                    rendered: dir.join("runtime/claude-code"),
                    hook_socket: config.paths.run_dir.join("hook.sock"),
                    mcp_socket: config.paths.run_dir.join("mcp.sock"),
                    permission_mode: "acceptEdits".into(),
                    sdk_version: Some("0.3.302".into()),
                    hooks: true,
                },
                Arc::new(DirectLauncher),
            )),
        },
    )
    .await;
    assert_claude_run("claude-code-sdk", &fakes, &dir);
}

/// Codex, the pinned version, for real.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn codex_runs_a_task_for_real() {
    let Ok(codex) = std::env::var("EVER_E2E_CODEX") else {
        return;
    };
    let scenario = Scenario {
        steps: vec![
            Step {
                tool: "get_task".into(),
                input: json!({}),
            },
            Step {
                tool: "exec_command".into(),
                input: json!({ "cmd": "printf 'clamp\\n' > CLAMP.md && git add -A && git commit -q -m 'docs: clamp'", "yield_time_ms": 10000 }),
            },
            Step {
                tool: "task_done".into(),
                input: json!({ "outcome": "completed", "summary": "CLAMP.md committed" }),
            },
        ],
        final_text: "Done: CLAMP.md is committed.".into(),
        pause: None,
    };
    let sandbox =
        std::env::var("EVER_E2E_CODEX_SANDBOX").unwrap_or_else(|_| "workspace-write".into());
    let (fakes, dir) = run_task("codex", scenario, false, |dir, config, port| Built {
        runtime: RuntimeKind::Codex,
        adapter: Arc::new(CodexAdapter::new(
            CodexOptions {
                binary: PathBuf::from(codex),
                agent_bin: PathBuf::from(AGENT_BIN),
                codex_home: dir.join("home/.codex"),
                rendered: dir.join("runtime/codex"),
                relay: format!("127.0.0.1:{port}"),
                sandbox_mode: sandbox,
                mcp_socket: config.paths.run_dir.join("mcp.sock"),
            },
            Arc::new(DirectLauncher),
        )),
    })
    .await;
    let states = states(&fakes);
    assert_eq!(
        states.last().map(String::as_str),
        Some("working→done:completed"),
        "codex: {states:?}, alerts: {:?}",
        alerts(&fakes)
    );
    assert!(
        dir.join("work/rt1/acme__web/CLAMP.md").exists(),
        "codex: the command ran in the worktree; the tools returned {:#?}",
        all_returned(&fakes)
    );
    let requests = fakes.gateway.requests();
    assert!(requests.iter().any(|r| r.path == "/v1/responses"
        && r.headers.get("x-ever-runtime").map(String::as_str) == Some("codex")));
    let _ = BTreeMap::<String, String>::new();
}

/// The `ask_client` scenario (IA §13.2 #4) for a real harness: the run asks, ends its turn and
/// exits; the client's answer resumes it on the same session.
fn asking_scenario() -> Scenario {
    Scenario {
        steps: vec![
            Step {
                tool: "get_task".into(),
                input: json!({}),
            },
            Step {
                tool: "ask_client".into(),
                input: json!({ "question": "Which branch should the fix go to?" }),
            },
            Step {
                tool: "task_done".into(),
                input: json!({ "outcome": "completed", "summary": "on main, as asked" }),
            },
        ],
        final_text: "Done.".into(),
        pause: Some(Pause {
            after: 2,
            text: "I asked the client which branch; I will wait for the answer.".into(),
            until: "main, thanks".into(),
        }),
    }
}

fn assert_resumed(name: &str, fakes: &Fakes) {
    let states = states(fakes);
    assert!(
        states.contains(&"waiting_client→working:resumed".to_owned()),
        "{name}: {states:?}, alerts: {:?}",
        alerts(fakes)
    );
    assert_eq!(
        states.last().map(String::as_str),
        Some("working→done:completed"),
        "{name}: {states:?}, alerts: {:?}",
        alerts(fakes)
    );
    // The resumed process sent the earlier turns back with the answer: the same session.
    assert!(
        fakes.gateway.requests().iter().any(|r| {
            r.body.to_string().contains("main, thanks")
                && ever_one_instance_fakes::scenario::results_in(&r.path, &r.body) >= 2
        }),
        "{name}: the answer arrived in the resumed session"
    );
}

/// Claude Code (CLI): `ask_client`, the turn ends, the answer resumes the session (`--resume`).
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn claude_code_cli_resumes_when_the_client_answers() {
    let Ok(claude) = std::env::var("EVER_E2E_CLAUDE") else {
        return;
    };
    let (fakes, _dir) = run_task(
        "claude-code-cli-resume",
        asking_scenario(),
        true,
        |dir, config, _| Built {
            runtime: RuntimeKind::ClaudeCode,
            adapter: Arc::new(ClaudeCodeAdapter::new(
                ClaudeCodeOptions {
                    driver: Driver::Cli,
                    binary: PathBuf::from(claude),
                    agent_bin: PathBuf::from(AGENT_BIN),
                    rendered: dir.join("runtime/claude-code"),
                    hook_socket: config.paths.run_dir.join("hook.sock"),
                    mcp_socket: config.paths.run_dir.join("mcp.sock"),
                    permission_mode: "acceptEdits".into(),
                    sdk_version: None,
                    hooks: true,
                },
                Arc::new(DirectLauncher),
            )),
        },
    )
    .await;
    assert_resumed("claude-code-cli-resume", &fakes);
}

/// Codex: `ask_client`, the run exits, the answer resumes the thread (`exec … resume <id> -`).
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn codex_resumes_when_the_client_answers() {
    let Ok(codex) = std::env::var("EVER_E2E_CODEX") else {
        return;
    };
    let sandbox =
        std::env::var("EVER_E2E_CODEX_SANDBOX").unwrap_or_else(|_| "workspace-write".into());
    let (fakes, _dir) = run_task(
        "codex-resume",
        asking_scenario(),
        true,
        |dir, config, port| Built {
            runtime: RuntimeKind::Codex,
            adapter: Arc::new(CodexAdapter::new(
                CodexOptions {
                    binary: PathBuf::from(codex),
                    agent_bin: PathBuf::from(AGENT_BIN),
                    codex_home: dir.join("home/.codex"),
                    rendered: dir.join("runtime/codex"),
                    relay: format!("127.0.0.1:{port}"),
                    sandbox_mode: sandbox,
                    mcp_socket: config.paths.run_dir.join("mcp.sock"),
                },
                Arc::new(DirectLauncher),
            )),
        },
    )
    .await;
    assert_resumed("codex-resume", &fakes);
}
