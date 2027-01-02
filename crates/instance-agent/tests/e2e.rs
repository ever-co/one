//! The runtime against `instance-fakes` over real TLS (spec 016 A5-1, A5-5 … A5-7, A5-12): enrollment
//! and its refusals, the link and its replay, meter events, the diary, bao-edge, the MCP lease, the
//! relay, certificate rotation, `status`.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::too_many_lines,
    clippy::double_ended_iterator_last,
    clippy::items_after_statements,
    clippy::default_trait_access,
    reason = "tests read as scenarios"
)]

mod common;

use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use common::{assign, release_files, sleep, temp_dir, tool, wait_file};
use ever_one_instance_agent::adapters::RuntimeAdapter;
use ever_one_instance_agent::adapters::scripted::ScriptedAdapter;
use ever_one_instance_agent::app::{self, RunOptions, Running};
use ever_one_instance_agent::config::{Config, Paths};
use ever_one_instance_agent::enroll::{self, EnrollError, EnrollOptions, Material};
use ever_one_instance_agent::launcher::DirectLauncher;
use ever_one_instance_agent::secrets::BaoTiming;
use ever_one_instance_fakes::{Fakes, FakesOptions, SignatureMode, TokenSpec};
use ever_one_instance_proto::enroll::RefusalReason;
use ever_one_instance_proto::link::{Body, InstanceCommand};
use ever_one_instance_proto::routes::{InstanceState, MeterKind, RuntimeKind};
use serde_json::json;

/// Waits for `f`. The minute ends a test that hangs; it measures nothing.
async fn wait_until(what: &str, mut f: impl FnMut() -> bool) {
    let deadline = tokio::time::Instant::now() + Duration::from_mins(1);
    while !f() {
        assert!(
            tokio::time::Instant::now() < deadline,
            "timed out waiting for {what}"
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

fn instance_id() -> String {
    format!(
        "0192f4a0-7c3e-7d2a-9b1e-{}",
        ulid::Ulid::new().to_string()[14..26].to_lowercase()
    )
}

struct Machine {
    dir: PathBuf,
    instance_id: String,
    ca: PathBuf,
    enroll_key: PathBuf,
    release_key: PathBuf,
}

fn paths(dir: &Path) -> Paths {
    let c = common::config(dir);
    c.paths
}

/// A machine with its trust files and an enrollment file for a fresh token.
fn machine(fakes: &Fakes, spec: impl FnOnce(&mut TokenSpec)) -> Machine {
    let dir = temp_dir("e2e");
    let id = instance_id();
    let trust = dir.join("trust");
    std::fs::create_dir_all(&trust).unwrap();
    let ca = trust.join("ca.pem");
    std::fs::write(&ca, fakes.ca.ca_pem()).unwrap();
    let enroll_key = trust.join("enrollment-response.pub");
    std::fs::write(&enroll_key, fakes.controller.enroll_public_key_pem()).unwrap();
    let release_key = trust.join("release-signing.pub");
    std::fs::write(&release_key, fakes.controller.release_public_key_pem()).unwrap();
    std::fs::write(dir.join("image-version"), "2026.10\n").unwrap();
    let mut token_spec = TokenSpec {
        instance_id: id.clone(),
        machine_id: Some("m-1".into()),
        image_version: Some("2026.10".into()),
    };
    spec(&mut token_spec);
    let token = fakes.controller.issue_token(token_spec);
    write_enroll_file(&dir, &fakes.controller.url(), &id, &token);
    Machine {
        dir,
        instance_id: id,
        ca,
        enroll_key,
        release_key,
    }
}

fn write_enroll_file(dir: &Path, url: &str, id: &str, token: &str) {
    let enroll_dir = dir.join("enroll");
    std::fs::create_dir_all(&enroll_dir).unwrap();
    let file = enroll_dir.join("enroll.toml");
    let _ = std::fs::remove_file(&file);
    std::fs::write(
        &file,
        format!("platform_url = \"{url}\"\ninstance_id = \"{id}\"\ntoken = \"{token}\"\n"),
    )
    .unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o400)).unwrap();
    }
}

fn enroll_options(m: &Machine, machine_id: &str) -> EnrollOptions {
    EnrollOptions {
        enroll_file: m.dir.join("enroll/enroll.toml"),
        config_path: m.dir.join("config.toml"),
        identity_dir: m.dir.join("tls"),
        enroll_key: m.enroll_key.clone(),
        image_version_file: m.dir.join("image-version"),
        server_ca: Some(m.ca.clone()),
        token: None,
        machine_id: Some(machine_id.into()),
        run_dir: m.dir.join("run"),
        paths: paths(&m.dir),
        skip_tailscale: true,
        // Not root in a test: a pod's Secret mount (0400, this uid) is the material shape available.
        material: if cfg!(unix) {
            Material::Pod
        } else {
            Material::Vm
        },
        settle: Duration::ZERO,
        parse_retry: Duration::ZERO,
    }
}

async fn fakes(tweak: impl FnOnce(&mut FakesOptions)) -> Fakes {
    let mut opts = FakesOptions::default();
    opts.controller.lease_items.insert(
        "mcp/tracker".into(),
        BTreeMap::from([("TRACKER_TOKEN".to_owned(), "trk-s3cret-value".to_owned())]),
    );
    tweak(&mut opts);
    let fakes = Fakes::start(opts).await.unwrap();
    let files: Vec<(&str, &[u8])> = release_files()
        .into_iter()
        .map(|(p, b)| (p, b.as_bytes()))
        .collect();
    let pin = fakes
        .controller
        .publish_bundle(&files, "juno", "1.0.0")
        .unwrap();
    fakes.controller.set_release(pin);
    fakes
}

/// Enrolls and starts an agent with the `scripted` adapter.
async fn agent(fakes: &Fakes) -> (Machine, Running, Arc<ScriptedAdapter>, PathBuf) {
    agent_with(fakes, false).await
}

/// As [`agent`], with the local sockets bound (any peer uid) when `ipc`.
async fn agent_with(fakes: &Fakes, ipc: bool) -> (Machine, Running, Arc<ScriptedAdapter>, PathBuf) {
    let m = machine(fakes, |_| {});
    let enrolled = enroll::enroll(&enroll_options(&m, "m-1")).await.unwrap();
    assert_eq!(enrolled.config.instance_id, m.instance_id);
    let config_path = m.dir.join("config.toml");
    let mut config = Config::load(&config_path).unwrap();
    config.relay.listen = vec!["127.0.0.1:0".into()];
    config.metrics.listen = vec!["127.0.0.1:0".into()];
    config.link.reconnect_backoff_max_secs = 1;
    let scripted = Arc::new(ScriptedAdapter::new(RuntimeKind::ClaudeCode));
    let mut adapters: HashMap<RuntimeKind, Arc<dyn RuntimeAdapter>> = HashMap::new();
    adapters.insert(RuntimeKind::ClaudeCode, scripted.clone());
    let running = Box::pin(app::start(RunOptions {
        config,
        server_ca: Some(m.ca.clone()),
        release_key: m.release_key.clone(),
        enroll_key: m.enroll_key.clone(),
        adapters,
        runtime: None,
        launcher: Arc::new(DirectLauncher),
        ipc_uids: ipc.then(Vec::new),
        metrics: true,
        tick: Duration::from_millis(50),
        bao_timing: BaoTiming {
            fail_after: Duration::from_secs(2),
            retry: Duration::from_millis(200),
        },
        log_level: None,
        sessions: None,
        attach_roles: None,
        // The workers run as child processes of this test (the direct launcher), as on a machine they
        // run as the harness user.
        workspace_exe: Some(PathBuf::from(env!("CARGO_BIN_EXE_ever-instance-agent"))),
    }))
    .await
    .unwrap();
    scripted.connect(Arc::new(running.handle.clone()));
    let c = fakes.controller.clone();
    wait_until("the link", || c.connected()).await;
    (m, running, scripted, config_path)
}

fn states(fakes: &Fakes, task: &str) -> Vec<String> {
    fakes
        .controller
        .durable_bodies()
        .into_iter()
        .filter_map(|b| match b {
            Body::TaskState(s) if s.task_id == task => Some(format!("{}→{}", s.from, s.to)),
            _ => None,
        })
        .collect()
}

fn reached(fakes: &Fakes, task: &str, to: &str) -> bool {
    states(fakes, task)
        .last()
        .is_some_and(|s| s.ends_with(&format!("→{to}")))
}

async fn run_of(running: &Running, task: &str) -> String {
    for _ in 0..1_200 {
        let status = running.handle.status().await;
        if let Some(run) = status["tasks"]
            .as_array()
            .unwrap()
            .iter()
            .find(|t| t["task_id"] == task)
            .and_then(|t| t["run_id"].as_str())
        {
            return run.to_owned();
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    panic!("no run for {task}");
}

fn files_under(dir: &Path) -> Vec<PathBuf> {
    let mut out = Vec::new();
    let mut stack = vec![dir.to_path_buf()];
    while let Some(d) = stack.pop() {
        for e in std::fs::read_dir(&d).into_iter().flatten().flatten() {
            let p = e.path();
            if p.is_dir() {
                stack.push(p);
            } else {
                out.push(p);
            }
        }
    }
    out
}

/// A5-1 (happy path) and A5-2/A5-12 over the network: enrolled, release installed, `instance.ready`,
/// a task end to end with its frames, meter events and diary at the controller; `status`; `rotate`.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn enroll_run_a_task_and_rotate_against_the_fakes() {
    let fakes = fakes(|_| {}).await;
    let (m, running, scripted, config_path) = agent(&fakes).await;
    // Enrollment: identity files private, config rendered, the request carried the CSR.
    let tls = m.dir.join("tls");
    for f in ["key.pem", "cert.pem", "ca.pem"] {
        assert!(tls.join(f).exists(), "{f}");
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        let mode = std::fs::metadata(tls.join("key.pem"))
            .unwrap()
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(mode, 0o600);
    }
    let requests = fakes.controller.enroll_requests();
    assert_eq!(requests[0].instance_id, m.instance_id);
    assert!(requests[0].csr.contains("CERTIFICATE REQUEST"));
    assert_eq!(running.release.as_deref(), Some("juno@1.0.0"));
    let c = fakes.controller.clone();
    wait_until("instance.ready", || {
        c.durable_bodies().iter().any(|b| matches!(b, Body::InstanceReady(r) if r.smoke == "skipped" && r.release == "juno@1.0.0"))
    })
    .await;

    // A task end to end.
    scripted.push(
        "e1",
        vec![
            tool("get_task", json!({})),
            json!({"op": "write", "path": "src/clamp.js", "content": "export const clamp = () => 0;\n"}),
            tool("request_action", json!({"kind": "pr.draft", "target": {"repo": "acme/web"}, "reason": "open"})),
            tool("task_done", json!({"outcome": "completed", "summary": "clamp added"})),
        ],
    );
    let id = fakes.controller.send_down(assign("e1"));
    wait_until("e1 done", || reached(&fakes, "e1", "done")).await;
    assert_eq!(
        states(&fakes, "e1"),
        vec![
            "new→queued",
            "queued→briefing",
            "briefing→working",
            "working→done"
        ]
    );
    let c = fakes.controller.clone();
    wait_until("the ack", || c.acked_down().contains(&id)).await;
    wait_until("meter events", || {
        c.meter_events().iter().any(|e| {
            e.state == InstanceState::Ready && e.prev_state == Some(InstanceState::Working)
        })
    })
    .await;
    let meter = fakes.controller.meter_events();
    assert!(
        meter
            .iter()
            .all(|e| e.instance_id == m.instance_id && e.check().is_ok())
    );
    assert_eq!(
        meter[0].reason,
        Some(ever_one_instance_proto::routes::MeterReason::Recovery)
    );
    let seqs: Vec<u64> = meter.iter().map(|e| e.seq).collect();
    assert!(seqs.windows(2).all(|w| w[1] > w[0]), "{seqs:?}");
    assert!(
        meter
            .iter()
            .filter(|e| e.kind == MeterKind::StateChange)
            .count()
            >= 4
    );
    let bodies = fakes.controller.durable_bodies();
    assert!(bodies.iter().any(|b| matches!(b, Body::DiaryUpsert(d) if d.tasks.iter().any(|t| t.task_id == "e1" && t.state_at_end == "done"))));
    assert!(bodies.iter().any(
        |b| matches!(b, Body::ActionRequest(a) if a.kind == "pr.draft" && a.mode == "execute")
    ));
    let worktree = m.dir.join("work").join("e1").join("acme__web");
    assert!(worktree.join(".git").exists() && worktree.join("src/clamp.js").exists());

    // `status --json` (no secrets).
    let status = ever_one_instance_agent::cli::status(&config_path)
        .await
        .unwrap();
    assert_eq!(status["instance_id"], m.instance_id.as_str());
    let text = status.to_string();
    assert!(!text.contains("etie_") && !text.contains("etlp_"), "{text}");

    // Rotation with the controller's nonce.
    let serial = std::fs::read_to_string(tls.join("cert.pem")).unwrap();
    let nonce = fakes.controller.issue_rotate_nonce();
    let _ = fakes
        .controller
        .send_down(Body::InstanceCommand(InstanceCommand {
            command: "rotate".into(),
            args: json!({ "nonce": nonce }),
            issued_by: "staff:sec".into(),
            nonce: "cmd-1".into(),
        }));
    wait_until("the renewal", || c.renewals() == 1).await;
    wait_until("the new certificate", || {
        std::fs::read_to_string(tls.join("cert.pem")).unwrap() != serial
    })
    .await;
    if cfg!(unix) {
        assert!(
            m.dir.join("enroll/enroll.toml").exists(),
            "a pod's Secret is never deleted"
        );
    } else {
        assert!(
            !m.dir.join("enroll/enroll.toml").exists(),
            "the enrollment file is consumed"
        );
    }
    running.stop().await;
}

/// A5-1: refusals map to their exits; a bad or missing signature is refused.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn enrollment_refusals_and_bad_signatures() {
    let fakes = fakes(|_| {}).await;
    // Token reuse.
    let m = machine(&fakes, |_| {});
    enroll::enroll(&enroll_options(&m, "m-1")).await.unwrap();
    let token = std::fs::read_to_string(m.dir.join("enroll/enroll.toml")).ok();
    if let Some(text) = token {
        // (A pod keeps its Secret: replay the same token.)
        let again = enroll::enroll(&enroll_options(&m, "m-1"))
            .await
            .unwrap_err();
        assert!(
            matches!(again, EnrollError::Refused(RefusalReason::TokenInvalid)),
            "{again:?} {text}"
        );
        assert_eq!(again.exit_code(), 65);
    }
    // Binding mismatch.
    let m = machine(&fakes, |_| {});
    let e = enroll::enroll(&enroll_options(&m, "m-2"))
        .await
        .unwrap_err();
    assert!(
        matches!(e, EnrollError::Refused(RefusalReason::BindingMismatch)),
        "{e:?}"
    );
    assert_eq!(e.exit_code(), 66);
    // Image mismatch.
    let m = machine(&fakes, |s| s.image_version = Some("2025.01".into()));
    let e = enroll::enroll(&enroll_options(&m, "m-1"))
        .await
        .unwrap_err();
    assert!(
        matches!(e, EnrollError::Refused(RefusalReason::ImageMismatch)),
        "{e:?}"
    );
    assert_eq!(e.exit_code(), 67);
    // A bad and a missing signature.
    for mode in [SignatureMode::Bad, SignatureMode::Missing] {
        fakes.controller.set_signature_mode(mode);
        let m = machine(&fakes, |_| {});
        let e = enroll::enroll(&enroll_options(&m, "m-1"))
            .await
            .unwrap_err();
        assert!(matches!(e, EnrollError::BadSignature), "{e:?}");
        assert_eq!(e.exit_code(), 77);
        assert!(
            !m.dir.join("config.toml").exists(),
            "nothing is written from an unverified response"
        );
    }
}

/// A5-5: the link drops mid-task; the frames written meanwhile are replayed in order after the
/// reconnect, with no gap.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn link_loss_buffers_and_replays_in_order() {
    let fakes = fakes(|_| {}).await;
    let (m, running, scripted, _) = agent(&fakes).await;
    let link_is_down = m.dir.join("link-is-down");
    scripted.push(
        "e2",
        vec![
            tool("get_task", json!({})),
            wait_file(&link_is_down),
            tool("report_progress", json!({"text": "offline progress"})),
            tool(
                "task_done",
                json!({"outcome": "completed", "summary": "done offline"}),
            ),
        ],
    );
    let _ = fakes.controller.send_down(assign("e2"));
    wait_until("e2 working", || reached(&fakes, "e2", "working")).await;
    fakes.controller.set_link_refused(true);
    fakes.controller.disconnect();
    std::fs::write(&link_is_down, "").unwrap();
    tokio::time::sleep(Duration::from_secs(3)).await;
    assert!(
        !reached(&fakes, "e2", "done"),
        "nothing arrives while the link is down"
    );
    fakes.controller.set_link_refused(false);
    wait_until("the replay", || reached(&fakes, "e2", "done")).await;
    let seqs: Vec<u64> = fakes
        .controller
        .up_frames()
        .iter()
        .filter_map(|f| f.seq)
        .collect();
    assert_eq!(
        seqs,
        (1..=seqs.len() as u64).collect::<Vec<_>>(),
        "durable frames in order, no gap"
    );
    assert!(fakes.controller.hellos().len() >= 2);
    running.stop().await;
}

/// A5-6: bao-edge login, reads (never `volume`; `archive` is a public recipient, spec 019), renewal,
/// re-login after a revocation; the MCP lease only for declared servers; no secret on disk
/// afterwards.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn secrets_are_leased_renewed_and_never_written() {
    let fakes = fakes(|o| o.bao.token_ttl = Duration::from_secs(2)).await;
    let llm_token = fakes.bao.llm_token();
    let (m, running, scripted, _) = agent(&fakes).await;
    let bao = fakes.bao.clone();
    wait_until("a renewal", || bao.renewals() >= 1).await;
    bao.revoke_all();
    wait_until("a second login", || bao.logins() >= 2).await;
    let reads = fakes.bao.reads();
    assert!(reads.iter().any(|r| r == "llm"));
    assert!(reads.iter().all(|r| r != "volume"), "{reads:?}");

    let leased = m.dir.join("leased");
    scripted.push(
        "e3",
        vec![
            tool("get_task", json!({})),
            wait_file(&leased),
            tool("task_done", json!({"outcome": "completed", "summary": "x"})),
        ],
    );
    let _ = fakes.controller.send_down(assign("e3"));
    let run = run_of(&running, "e3").await;
    let exec = running.handle.mcp_env(&run, "tracker").await.unwrap();
    assert_eq!(
        exec.env.get("TRACKER_TOKEN").map(String::as_str),
        Some("trk-s3cret-value")
    );
    assert_eq!(
        exec.command,
        vec!["npx", "--yes", "@acme/tracker-mcp@1.0.0"],
        "the declared command"
    );
    assert!(
        running.handle.mcp_env(&run, "tracker").await.is_err(),
        "once per run"
    );
    let docs = running.handle.mcp_env(&run, "docs").await.unwrap();
    assert!(docs.env.is_empty(), "declared without secrets");
    assert!(
        running.handle.mcp_env(&run, "elsewhere").await.is_err(),
        "undeclared"
    );
    assert!(
        running
            .handle
            .mcp_env("not-a-run", "tracker")
            .await
            .is_err()
    );
    assert_eq!(fakes.controller.leases(), vec!["mcp/tracker".to_owned()]);
    std::fs::write(&leased, "").unwrap();
    wait_until("e3 done", || reached(&fakes, "e3", "done")).await;
    running.stop().await;
    // The sweep: no secret in any file the runtime wrote.
    for file in files_under(&m.dir) {
        let bytes = std::fs::read(&file).unwrap_or_default();
        let text = String::from_utf8_lossy(&bytes);
        for secret in ["trk-s3cret-value", llm_token.as_str()] {
            assert!(!text.contains(secret), "{} holds a secret", file.display());
        }
    }
}

/// A5-7: the relay — allowlists, header injection, SSE pass-through, `include_usage`, usage into the
/// diary, `budget_exhausted` → `budget.100` and the task parked.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_relay_injects_headers_meters_usage_and_honours_the_gateway_budget() {
    let fakes = fakes(|_| {}).await;
    let (m, running, scripted, _) = agent(&fakes).await;
    scripted.push(
        "e4",
        vec![
            tool("get_task", json!({})),
            sleep(600_000),
            tool("task_done", json!({"outcome": "completed", "summary": "x"})),
        ],
    );
    let _ = fakes.controller.send_down(assign("e4"));
    let run = run_of(&running, "e4").await;
    let base = format!("http://{}", running.relay_addr);
    let http = reqwest::Client::new();
    let r = http
        .post(format!("{base}/anthropic/r/{run}/v1/messages?beta=true"))
        .header("x-api-key", "ever-local")
        .header("anthropic-version", "2023-06-01")
        .json(&json!({"model": "claude-sonnet-5-5", "stream": true, "max_tokens": 16, "messages": [{"role": "user", "content": "hi"}]}))
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 200);
    let text = r.text().await.unwrap();
    assert!(text.contains("message_stop"), "{text}");
    let request = fakes.gateway.requests().pop().unwrap();
    assert_eq!(request.path, "/v1/messages");
    assert_eq!(
        request.query.as_deref(),
        Some("beta=true"),
        "the query travels"
    );
    assert!(
        !request.headers.contains_key("x-api-key"),
        "the local key never leaves"
    );
    assert_eq!(request.headers["x-ever-instance"], m.instance_id);
    assert_eq!(request.headers["x-ever-task-id"], "e4");
    assert_eq!(request.headers["x-ever-run"], run);
    assert_eq!(request.headers["x-ever-runtime"], "claude-code");
    assert_eq!(request.headers["x-ever-task-class"], "code");
    assert_eq!(
        request.headers["authorization"],
        format!("Bearer {}", fakes.bao.llm_token())
    );
    let r = http
        .post(format!("{base}/openai/r/{run}/v1/chat/completions"))
        .json(&json!({"model": "gpt-5-codex", "stream": true, "messages": [{"role": "user", "content": "hi"}]}))
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 200);
    let _ = r.text().await.unwrap();
    let request = fakes.gateway.requests().pop().unwrap();
    assert_eq!(request.body["stream_options"]["include_usage"], true);
    let refused = http
        .post(format!("{base}/anthropic/r/{run}/v1/messages"))
        .json(&json!({"model": "claude-opus-9", "messages": []}))
        .send()
        .await
        .unwrap();
    assert_eq!(refused.status(), 403);
    assert!(refused.text().await.unwrap().contains("model_not_allowed"));
    let unknown = http
        .post(format!("{base}/anthropic/r/run-nope/v1/messages"))
        .json(&json!({"model": "claude-sonnet-5-5", "messages": []}))
        .send()
        .await
        .unwrap();
    assert_eq!(unknown.status(), 403);
    fakes.gateway.set_budget_exhausted(true);
    let exhausted = http
        .post(format!("{base}/anthropic/r/{run}/v1/messages"))
        .json(&json!({"model": "claude-sonnet-5-5", "messages": []}))
        .send()
        .await
        .unwrap();
    assert_eq!(exhausted.status(), 429);
    assert!(exhausted.text().await.unwrap().contains("budget_exhausted"));
    wait_until("the task parked", || {
        reached(&fakes, "e4", "waiting_operator")
    })
    .await;
    // The diary written with the parking is the outbox's next frame after the state: the controller
    // can hold the state and not yet that diary, whose last one is then from before the relay's call.
    wait_until("the diary written with the parking", || {
        let bodies = fakes.controller.durable_bodies();
        bodies
            .iter()
            .rposition(|b| {
                matches!(b, Body::TaskState(s) if s.task_id == "e4" && s.to == "waiting_operator")
            })
            .is_some_and(|at| {
                bodies[at..]
                    .iter()
                    .any(|b| matches!(b, Body::DiaryUpsert(_)))
            })
    })
    .await;
    let bodies = fakes.controller.durable_bodies();
    assert!(
        bodies
            .iter()
            .any(|b| matches!(b, Body::Alert(a) if a.code == "budget.100"))
    );
    let diary = bodies
        .iter()
        .filter_map(|b| match b {
            Body::DiaryUpsert(d) => Some(d.clone()),
            _ => None,
        })
        .last()
        .unwrap();
    assert!(
        diary.tokens_internal.iter().any(|t| t.cost_usd_micros > 0),
        "{:?}",
        diary.tokens_internal
    );
    running.stop().await;
}

/// A5-12: the certificate renews by itself at ⅔ of its life; `doctor --json` holds no secret.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_certificate_renews_at_two_thirds_and_doctor_reports() {
    // Two thirds of its life are over four seconds after it is issued, and ten minutes are left.
    let fakes = fakes(|o| {
        o.controller.cert_ttl = Duration::from_mins(30);
        o.controller.cert_age = Duration::from_mins(20) - Duration::from_secs(4);
    })
    .await;
    let (m, running, _scripted, config_path) = agent(&fakes).await;
    let c = fakes.controller.clone();
    wait_until("a scheduled renewal", || c.renewals() >= 1).await;
    let pem = std::fs::read_to_string(m.dir.join("tls/cert.pem")).unwrap();
    let info = ever_one_instance_agent::identity::cert_info(&pem).unwrap();
    assert_eq!(info.instance_id.as_deref(), Some(m.instance_id.as_str()));
    let report = ever_one_instance_agent::cli::doctor(&config_path).await;
    let text = report.to_string();
    assert!(
        !text.contains("etie_") && !text.contains("etlp_") && !text.contains("PRIVATE KEY"),
        "{text}"
    );
    assert!(
        report["checks"]
            .as_array()
            .unwrap()
            .iter()
            .any(|c| c["name"] == "identity.certificate" && c["ok"] == true),
        "{text}"
    );
    running.stop().await;
}

/// The local sockets (Linux): `mcp.sock` serves the `ever` tools to the run's peers only, `hook.sock`
/// answers pre-tool verdicts, `mcp-exec`'s request gets the declared server's lease.
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_local_sockets_answer_the_harness() {
    use ever_one_instance_agent::ipc::{Request, call};
    let fakes = fakes(|_| {}).await;
    let (m, running, scripted, _) = agent_with(&fakes, true).await;
    scripted.push(
        "e5",
        vec![
            tool("get_task", json!({})),
            sleep(600_000),
            tool("task_done", json!({"outcome": "completed", "summary": "x"})),
        ],
    );
    let _ = fakes.controller.send_down(assign("e5"));
    let run = run_of(&running, "e5").await;
    let run_dir = m.dir.join("run");
    let brief = call(
        &run_dir.join("mcp.sock"),
        &Request::Tool {
            run_id: run.clone(),
            tool: "get_task".into(),
            args: json!({}),
        },
    )
    .await
    .unwrap();
    assert_eq!(brief["ok"]["task"]["id"], "e5", "{brief}");
    let verdict = call(
        &run_dir.join("hook.sock"),
        &Request::PreTool {
            run_id: run.clone(),
            tool: "Bash".into(),
            input: json!({"command": "git push --force origin main"}),
        },
    )
    .await
    .unwrap();
    assert_eq!(verdict["ok"]["decision"], "deny", "{verdict}");
    let exec = call(
        &run_dir.join("mcp.sock"),
        &Request::McpEnv {
            run_id: run.clone(),
            server: "tracker".into(),
        },
    )
    .await
    .unwrap();
    assert_eq!(exec["ok"]["env"]["TRACKER_TOKEN"], "trk-s3cret-value");
    assert_eq!(exec["ok"]["command"][0], "npx");
    let unknown = call(
        &run_dir.join("mcp.sock"),
        &Request::Tool {
            run_id: "nope".into(),
            tool: "get_task".into(),
            args: json!({}),
        },
    )
    .await
    .unwrap();
    assert_eq!(unknown["error"], "run_unknown");
    running.stop().await;
}

/// Spec 019 A13-8: `export_workspace` through the fake controller, the archive recipient read from
/// the bao-edge fake, the ciphertext streamed into the S3 double's presigned part URLs; the joined
/// object verifies with the instance's identity against the answered manifest. `restore_workspace`
/// prepares an in-memory key, then restores a hand-over re-encrypted to it (refused into roots that
/// hold files until `overwrite`). Every command is answered by a durable `command.result`. The
/// packing and unpacking run in processes of their own, as on a machine.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_workspace_exports_and_restores_through_the_doubles() {
    use ever_one_instance_proto::link::{CommandResult, ExportWorkspaceResult};
    use ever_one_provisioner_mocks::s3::{S3Config, S3Mock};
    use ever_one_workspace_export as wx;

    const BUCKET: &str = "ever-one-archive-test";
    const PART: u64 = 5 * 1024 * 1024;
    let instance_key = wx::generate();
    let recipient = instance_key.recipient.clone();
    let fakes = fakes(|o| {
        o.bao
            .items
            .insert("archive".into(), json!({ "recipient": recipient }));
    })
    .await;
    let s3 = S3Mock::spawn(S3Config::default()).await.unwrap();
    let (m, running, _scripted, _) = agent(&fakes).await;
    // The supervisor holds the recipient once the secrets loop read and reported it.
    for attempt in 0.. {
        if running.handle.status().await["archive_recipient"] == true {
            break;
        }
        assert!(attempt < 1_200, "the supervisor never took the recipient");
        tokio::time::sleep(Duration::from_millis(50)).await;
    }

    // The machine's tree (PS §8.1): a repository with its HEAD, a dependency directory left out,
    // 6 MiB of noise (two parts), the memory checkout.
    let p = paths(&m.dir);
    let repo = p.workspace.join("acme-web");
    std::fs::create_dir_all(repo.join(".git/refs/heads")).unwrap();
    std::fs::create_dir_all(repo.join("node_modules/left")).unwrap();
    std::fs::write(repo.join(".git/HEAD"), "ref: refs/heads/main\n").unwrap();
    let head = "0123456789abcdef0123456789abcdef01234567";
    std::fs::write(repo.join(".git/refs/heads/main"), format!("{head}\n")).unwrap();
    std::fs::write(repo.join("README.md"), "acme web\n").unwrap();
    std::fs::write(repo.join("node_modules/left/index.js"), "x").unwrap();
    let mut noise = vec![0u8; 6 * 1024 * 1024];
    ring::rand::SecureRandom::fill(&ring::rand::SystemRandom::new(), &mut noise).unwrap();
    std::fs::write(p.workspace.join("noise.bin"), &noise).unwrap();
    std::fs::create_dir_all(&p.memory).unwrap();
    std::fs::write(p.memory.join("notes.md"), "remember\n").unwrap();

    let send = |command: &str, args: serde_json::Value, nonce: &str| {
        let _ = fakes
            .controller
            .send_down(Body::InstanceCommand(InstanceCommand {
                command: command.into(),
                args,
                issued_by: "system:ever-ops".into(),
                nonce: nonce.into(),
            }));
    };
    let answer = |nonce: &'static str| {
        let c = fakes.controller.clone();
        async move {
            wait_until(nonce, || {
                c.command_results().iter().any(|r| r.nonce == nonce)
            })
            .await;
            let mut answers = c.command_results();
            answers.retain(|r| r.nonce == nonce);
            answers.remove(0)
        }
    };
    let code = |r: &CommandResult| r.error.as_ref().map(|e| e.code.clone());

    // Ever One's export: a multipart upload in the archive store and its presigned part URLs.
    let key = "tnt/_/ins/20261025T120000Z-exp_1.tar.zst.age";
    let upload_id = s3.begin_upload(BUCKET, key);
    let upload = json!({
        "urls": s3.presign_parts(BUCKET, key, &upload_id, 4, 3600),
        "part_size": PART,
        "expires_at": "2099-01-01T00:00:00Z",
    });
    // The controller's recipient must be the one the secrets edge holds.
    let other = wx::generate();
    send(
        "export_workspace",
        json!({"export_id": "exp_0", "upload": upload, "recipient": other.recipient}),
        "n-mismatch",
    );
    assert_eq!(
        code(&answer("n-mismatch").await).as_deref(),
        Some("recipient_mismatch")
    );
    send(
        "export_workspace",
        json!({"export_id": "exp_1", "upload": upload, "recipient": instance_key.recipient}),
        "n-export",
    );
    let done = answer("n-export").await;
    assert!(done.ok, "{done:?}");
    let exported: ExportWorkspaceResult = serde_json::from_value(done.result.unwrap()).unwrap();
    assert_eq!((exported.export_id.as_str(), exported.parts), ("exp_1", 2));
    assert_eq!(
        exported
            .manifest
            .git_heads
            .get("workspace/acme-web")
            .map(String::as_str),
        Some(head)
    );
    let (ciphertext, sizes) = s3.upload_bytes(&upload_id).unwrap();
    assert_eq!(sizes.len(), 2);
    assert_eq!(
        sizes[0] as u64, PART,
        "every part but the last is part_size"
    );
    assert_eq!(ciphertext.len() as u64, exported.ciphertext_bytes);
    // What Ever One's verification does: the whole object, with the instance's identity.
    let claimed: wx::Manifest =
        serde_json::from_value(serde_json::to_value(&exported.manifest).unwrap()).unwrap();
    let figures = wx::verify(ciphertext.as_slice(), &instance_key.identity, &claimed).unwrap();
    assert_eq!(figures.file_count, exported.manifest.file_count);
    assert_eq!(
        figures.sha256_ciphertext,
        exported.manifest.sha256_ciphertext
    );

    // Restore: an in-memory key, a hand-over re-encrypted to it, then fetch.
    send(
        "restore_workspace",
        json!({"restore_id": "rst_1", "phase": "prepare"}),
        "n-prepare",
    );
    let prepared = answer("n-prepare").await;
    let restore_recipient = prepared.result.unwrap()["recipient"]
        .as_str()
        .unwrap()
        .to_owned();
    let mut copy = Vec::new();
    wx::reencrypt(
        ciphertext.as_slice(),
        &instance_key.identity,
        &restore_recipient,
        &mut copy,
    )
    .unwrap();
    assert!(
        wx::verify(copy.as_slice(), &instance_key.identity, &claimed).is_err(),
        "the copy is not readable with the instance's identity"
    );
    // A store that hangs up one kilobyte before the end: nothing of the copy stays, and the same key
    // restores the next try.
    let cut = {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}/rst_1", listener.local_addr().unwrap());
        let (len, part) = (copy.len(), copy[..copy.len() - 1024].to_vec());
        tokio::spawn(async move {
            use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
            let (mut socket, _) = listener.accept().await.unwrap();
            let _ = socket.read(&mut [0u8; 4096]).await;
            let head = format!("HTTP/1.1 200 OK\r\ncontent-length: {len}\r\n\r\n");
            let _ = socket.write_all(head.as_bytes()).await;
            let _ = socket.write_all(&part).await;
            let _ = socket.shutdown().await;
        });
        url
    };
    s3.put_object(BUCKET, "handover/rst_1", copy);
    let fetch = json!({
        "restore_id": "rst_1",
        "phase": "fetch",
        "url": s3.presign_get(BUCKET, "handover/rst_1", 3600),
        "manifest": exported.manifest,
    });
    std::fs::write(repo.join("README.md"), "changed after the export\n").unwrap();
    std::fs::remove_dir_all(repo.join("node_modules")).unwrap();
    send("restore_workspace", fetch.clone(), "n-fetch-refused");
    assert_eq!(
        code(&answer("n-fetch-refused").await).as_deref(),
        Some("target_not_empty")
    );
    let names = || {
        let mut names: Vec<String> = std::fs::read_dir(&p.workspace)
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        names.sort();
        names
    };
    let mut overwrite = fetch.clone();
    overwrite["overwrite"] = json!(true);
    let mut broken = overwrite.clone();
    broken["url"] = json!(cut);
    send("restore_workspace", broken, "n-fetch-cut");
    assert_eq!(
        code(&answer("n-fetch-cut").await).as_deref(),
        Some("download")
    );
    assert_eq!(names(), ["acme-web", "noise.bin"], "nothing was touched");
    assert_eq!(
        std::fs::read_to_string(repo.join("README.md")).unwrap(),
        "changed after the export\n"
    );
    send("restore_workspace", overwrite.clone(), "n-fetch");
    let restored = answer("n-fetch").await;
    assert!(restored.ok, "{restored:?}");
    let r = restored.result.unwrap();
    assert_eq!(r["file_count"], json!(exported.manifest.file_count));
    assert_eq!(r["sha256_tar"], json!(exported.manifest.sha256_tar));
    assert_eq!(r["links_left_out"], json!(0));
    assert_eq!(
        std::fs::read_to_string(repo.join("README.md")).unwrap(),
        "acme web\n"
    );
    assert_eq!(std::fs::read(p.workspace.join("noise.bin")).unwrap(), noise);
    assert!(
        !repo.join("node_modules").exists(),
        "the excludes are not restored"
    );
    let after = names();
    assert_eq!(after.len(), 3, "{after:?}");
    assert!(after[0].starts_with(".before-restore-"), "{after:?}");
    // The key went with the fetch.
    send("restore_workspace", overwrite, "n-fetch-again");
    assert_eq!(
        code(&answer("n-fetch-again").await).as_deref(),
        Some("no_key")
    );
    let status = running.handle.status().await.to_string();
    running.stop().await;

    // No presigned URL and no key went up the link, into the status or onto the disk.
    let frames = serde_json::to_string(&fakes.controller.up_frames()).unwrap();
    for secret in ["X-Amz-", "AGE-SECRET-KEY"] {
        assert!(!frames.contains(secret), "{secret} went up the link");
        assert!(!status.contains(secret), "{secret} is in the status");
        let found = holding(&m.dir, secret.as_bytes());
        assert!(found.is_empty(), "{secret} is in {found:?}");
    }
}

/// The files below `dir` that hold `needle`.
fn holding(dir: &Path, needle: &[u8]) -> Vec<PathBuf> {
    let mut found = Vec::new();
    for entry in std::fs::read_dir(dir).into_iter().flatten().flatten() {
        let path = entry.path();
        if entry.file_type().is_ok_and(|t| t.is_dir()) {
            found.extend(holding(&path, needle));
        } else if std::fs::read(&path)
            .is_ok_and(|bytes| bytes.windows(needle.len()).any(|w| w == needle))
        {
            found.push(path);
        }
    }
    found
}
