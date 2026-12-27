//! The SSH bootstrap end to end (spec 025 / H04) on the assembled app and real Postgres: the
//! program `compute.servers_bootstrap` with the real SSH client against an SSH server in the test
//! process (`compute`'s `ssh_standin`, which keeps `authorized_keys` as sshd does). The fake host
//! answers the frozen scripts like a Debian 12 host; when it receives the agent's settings it
//! starts the real agent in this process, which enrols and links.
//!
//! - A-H04-2 (in process): connect, validate, install, enrol, link, end; the generated key is
//!   gone from the host and from One (A-H04-19).
//! - A-H04-3: a failing host stops the program before anything is changed.
//! - A-H04-4: a changed host key aborts.
//! - A-H04-14: hostile values in every field a person types leave the executed command list
//!   byte-identical to a control run; no secret is ever in a command.
//! - A rotation that cannot log in with the new key keeps the old key working.
//! - Spec 081: a server's key is kept while a bootstrap of it runs.

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::http::{Method, StatusCode};
use ever_one_plugin_compute::ssh_standin::{self as standin, Host, Ran};
use serde_json::{Value, json};
use tokio_util::sync::CancellationToken;

use super::{App, Client, billing_until, pay, served_app, unique};

/// The fake host's answers. `fail_validation` makes it a host with cgroups v1 and no free disk.
pub(super) fn answers(
    base: String,
    agents: Arc<Mutex<Vec<CancellationToken>>>,
    fail_validation: bool,
) -> standin::Answer {
    Arc::new(move |command: &str, stdin: &[u8]| {
        let input = String::from_utf8_lossy(stdin);
        if command == standin::SH && input == standin::VALIDATE {
            let now = time::OffsetDateTime::now_utc().unix_timestamp();
            let (cgroup, free_kb) = if fail_validation {
                ("tmpfs", 1_048_576)
            } else {
                ("cgroup2fs", 41_943_040)
            };
            return (
                0,
                format!(
                    "### uname\nLinux 6.1.0-25-amd64 x86_64\n### os-release\nID=debian\nVERSION_ID=\"12\"\nPRETTY_NAME=\"Debian GNU/Linux 12 (bookworm)\"\n\
                     ### cgroup\n{cgroup}\n### systemd\nyes\n### nproc\n2\n### meminfo\nMemTotal:        4028440 kB\n\
                     ### df\n/dev/vda1 82535812 10000000 {free_kb} 12% /\n### ports\n0.0.0.0:22\n[::]:22\n\
                     ### clock\n{now}\nyes\n### docker\n### podman\n### sudo\nroot\n### end\n"
                ),
            );
        }
        if command == standin::WRITE_AGENT_ENV {
            // The settings arrive on stdin: start the agent they describe, in this process.
            let env: BTreeMap<String, String> = input
                .lines()
                .filter_map(|l| l.split_once('='))
                .map(|(k, v)| (k.to_owned(), v.to_owned()))
                .collect();
            let mut cfg =
                ever_one_runner_agent::connect::ConnectConfig::from_env(&env).expect("settings");
            assert_eq!(cfg.url, base, "the agent is pointed at this One");
            cfg.in_process = true;
            let cancel = CancellationToken::new();
            agents.lock().unwrap().push(cancel.clone());
            tokio::spawn(async move {
                let _ = ever_one_runner_agent::connect::connect(cfg, cancel).await;
            });
            return (0, String::new());
        }
        (0, "ok\n".to_owned())
    })
}

async fn pro_team(app: &App, owner: &mut Client) {
    let (status, team) = owner
        .call(
            Method::POST,
            "/v1/teams",
            Some(json!({ "name": format!("Bootstrap {}", unique("t")) })),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{team}");
    let (_, checkout) = owner
        .call(
            Method::POST,
            "/v1/billing/checkout",
            Some(json!({ "plan": "pro" })),
        )
        .await;
    pay(owner, checkout["url"].as_str().unwrap()).await;
    billing_until(app, owner, |b| b["plan"]["key"] == "pro").await;
}

async fn server(owner: &mut Client, name: &str) -> String {
    let (status, server) = owner
        .call(
            Method::POST,
            "/v1/compute/servers",
            Some(json!({ "name": name })),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{server}");
    server["id"].as_str().unwrap().to_owned()
}

/// Puts the public key One generated into the fake host's `authorized_keys`, as a person would.
pub(super) fn install_key(host: &Host, public: &str) {
    let key = russh::keys::PublicKey::from_openssh(public).expect("an OpenSSH public key");
    host.authorized.lock().unwrap().push(key);
}

/// Drives a program until it ends (it parks while the agent enrols).
pub(super) async fn finish(app: &App, owner: &mut Client, program: &str) -> Value {
    for _ in 0..super::looks(250) {
        app.drive_program(program).await;
        let (_, view) = owner
            .call(Method::GET, &format!("/v1/programs/{program}"), None)
            .await;
        let status = view["status"].as_str().unwrap_or_default().to_owned();
        if matches!(status.as_str(), "succeeded" | "failed" | "canceled") {
            return view;
        }
        if view["wait_reason"] == "needs_human" {
            return view;
        }
        tokio::time::sleep(Duration::from_millis(250)).await;
    }
    panic!("program {program} did not end");
}

struct Run {
    ran: Vec<Ran>,
    view: Value,
    server: String,
    owner: Client,
}

/// A private key the person uploads, with `comment` (deterministic: the seed is fixed).
pub(super) fn uploaded(comment: &str) -> String {
    let pair = russh::keys::ssh_key::private::Ed25519Keypair::from_seed(&[7; 32]);
    let mut key = russh::keys::PrivateKey::from(pair);
    key.set_comment(comment);
    key.to_openssh(russh::keys::ssh_key::LineEnding::LF)
        .unwrap()
        .to_string()
}

/// One whole bootstrap; `name`, `user` and the key are what a person typed (`None`: One
/// generates the key).
async fn bootstrap(app: &App, name: &str, user: &str, key: Option<&str>) -> (Run, Host) {
    let base = app
        .assembled
        .composition
        .host
        .resources()
        .get::<ever_one_http_api::PublicUrl>()
        .unwrap()
        .0;
    let agents = Arc::new(Mutex::new(Vec::new()));
    let host = Host::new(answers(base, agents.clone(), false));
    let addr = host.serve().await.unwrap();
    let mut owner = app.sign_in(&unique("boot")).await;
    pro_team(app, &mut owner).await;
    let id = server(&mut owner, name).await;
    let mut body = json!({ "host": addr.ip().to_string(), "port": addr.port(), "user": user });
    if let Some(key) = key {
        body["private_key"] = Value::String(key.to_owned());
    }
    let (status, set) = owner
        .call(
            Method::PUT,
            &format!("/v1/compute/servers/{id}/ssh"),
            Some(body),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{set}");
    assert_eq!(set["generated"], key.is_none());
    install_key(&host, set["public_key"].as_str().unwrap());
    let (status, started) = owner
        .call(
            Method::POST,
            &format!("/v1/compute/servers/{id}/bootstrap"),
            None,
        )
        .await;
    assert_eq!(status, StatusCode::ACCEPTED, "{started}");
    let program = started["program"].as_str().unwrap().to_owned();
    let view = finish(app, &mut owner, &program).await;
    for agent in agents.lock().unwrap().iter() {
        agent.cancel();
    }
    (
        Run {
            ran: host.ran(),
            view,
            server: id,
            owner,
        },
        host,
    )
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_server_is_bootstrapped_over_ssh_and_the_generated_key_is_removed() {
    let scratch = std::env::temp_dir().join(format!("one-boot-{}", ulid::Ulid::new()));
    let Some(app) = served_app(&scratch, json!({})).await else {
        return;
    };
    let (mut run, host) = bootstrap(&app, "web-1", "root", None).await;
    assert_eq!(run.view["status"], "succeeded", "{}", run.view);

    // The steps ran in order, each a frozen literal; connecting runs nothing, validating
    // reads only.
    let commands: Vec<&str> = run.ran.iter().map(|r| r.command.as_str()).collect();
    assert_eq!(commands[0], standin::SH, "validate");
    assert_eq!(run.ran[0].stdin, standin::VALIDATE.as_bytes(), "validate");
    assert!(commands.contains(&standin::WRITE_AGENT_ENV));
    // No binary is published in this installation: the container packaging.
    assert!(
        run.ran
            .iter()
            .any(|r| r.stdin == standin::INSTALL_AGENT.as_bytes())
    );
    assert!(commands.contains(&standin::REMOVE_KEY));
    let installs = run
        .ran
        .iter()
        .position(|r| r.stdin == standin::INSTALL_ENGINE.as_bytes())
        .expect("the engine install ran");
    assert!(installs > 0, "nothing was installed before validation");
    // No secret in any command: the enrolment token travelled on stdin only.
    let env = run
        .ran
        .iter()
        .find(|r| r.command == standin::WRITE_AGENT_ENV)
        .unwrap();
    let env = String::from_utf8_lossy(&env.stdin).into_owned();
    let enroll = env
        .lines()
        .find_map(|l| l.strip_prefix("ONE_AGENT_ENROLL="))
        .expect("an enrolment token");
    assert!(run.ran.iter().all(|r| !r.command.contains(enroll)));

    // The agent enrolled and linked; the server knows its pinned host key and its report.
    let (_, ssh) = run
        .owner
        .call(
            Method::GET,
            &format!("/v1/compute/servers/{}/ssh", run.server),
            None,
        )
        .await;
    assert_eq!(ssh["ssh"]["host_key"], host.fingerprint(), "{ssh}");
    assert!(
        ssh["report"]["findings"]
            .as_array()
            .is_some_and(|f| !f.is_empty())
    );
    // Each baseline item ran (the firewall with the SSH port on its input).
    for script in standin::BASELINE {
        assert!(
            run.ran.iter().any(|r| r.stdin == script.as_bytes()),
            "a baseline item ran"
        );
    }
    let firewall = run
        .ran
        .iter()
        .find(|r| r.command == standin::BASELINE_FIREWALL)
        .expect("the firewall baseline ran");
    assert!(
        String::from_utf8_lossy(&firewall.stdin)
            .trim()
            .parse::<u16>()
            .is_ok()
    );
    // A-H04-19: the generated key is gone from the host and from One.
    assert!(
        host.authorized.lock().unwrap().is_empty(),
        "removed from authorized_keys"
    );
    assert_eq!(ssh["has_key"], false, "{ssh}");
    assert_eq!(ssh["public_key"], Value::Null);
    let _ = std::fs::remove_dir_all(&scratch);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn hostile_values_leave_the_command_list_byte_identical() {
    // A-H04-14: what a person types never reaches a command. The host and user fields refuse
    // anything that is not a host or a login name, and a server's name is a slug; the free text
    // left is an uploaded key, whose comment here is hostile.
    let scratch = std::env::temp_dir().join(format!("one-boot-h-{}", ulid::Ulid::new()));
    let Some(app) = served_app(&scratch, json!({})).await else {
        return;
    };
    let (control, _) = bootstrap(&app, "plain", "root", Some(&uploaded("ops key"))).await;
    let (hostile, _) = bootstrap(
        &app,
        "plain",
        "root",
        Some(&uploaded("q'\"; reboot; $(id) `id` | x\nsecond line")),
    )
    .await;
    let commands =
        |run: &Run| -> Vec<String> { run.ran.iter().map(|r| r.command.clone()).collect() };
    assert_eq!(control.view["status"], "succeeded");
    assert_eq!(hostile.view["status"], "succeeded");
    assert_eq!(commands(&control), commands(&hostile));

    // Hostile host and user values are refused before anything is stored.
    let mut owner = app.sign_in(&unique("bootbad")).await;
    pro_team(&app, &mut owner).await;
    let id = server(&mut owner, "box").await;
    for body in [
        json!({ "host": "203.0.113.10; reboot" }),
        json!({ "host": "$(id).example.com" }),
        json!({ "host": "`id`" }),
        json!({ "host": "a\nb" }),
        json!({ "host": "-oProxyCommand=sh" }),
        json!({ "host": "203.0.113.10", "user": "root;reboot" }),
        json!({ "host": "203.0.113.10", "user": "'root'" }),
        json!({ "host": "203.0.113.10", "host_key": "SHA256:$(x)" }),
    ] {
        let (status, refused) = owner
            .call(
                Method::PUT,
                &format!("/v1/compute/servers/{id}/ssh"),
                Some(body.clone()),
            )
            .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{body} → {refused}");
    }
    let (_, ssh) = owner
        .call(Method::GET, &format!("/v1/compute/servers/{id}/ssh"), None)
        .await;
    assert_eq!(ssh["ssh"], Value::Null, "nothing was stored");
    let _ = std::fs::remove_dir_all(&scratch);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_failing_host_stops_before_anything_changes_and_a_changed_host_key_aborts() {
    let scratch = std::env::temp_dir().join(format!("one-boot-f-{}", ulid::Ulid::new()));
    let Some(app) = served_app(&scratch, json!({})).await else {
        return;
    };
    let base = app
        .assembled
        .composition
        .host
        .resources()
        .get::<ever_one_http_api::PublicUrl>()
        .unwrap()
        .0;
    let mut owner = app.sign_in(&unique("bootf")).await;
    pro_team(&app, &mut owner).await;

    // A-H04-3: cgroups v1 and 1 GiB free.
    let host = Host::new(answers(base.clone(), Arc::default(), true));
    let addr = host.serve().await.unwrap();
    let id = server(&mut owner, "old-box").await;
    let (_, set) = owner
        .call(
            Method::PUT,
            &format!("/v1/compute/servers/{id}/ssh"),
            Some(json!({ "host": addr.ip().to_string(), "port": addr.port() })),
        )
        .await;
    install_key(&host, set["public_key"].as_str().unwrap());
    let (_, started) = owner
        .call(
            Method::POST,
            &format!("/v1/compute/servers/{id}/bootstrap"),
            None,
        )
        .await;
    let view = finish(&app, &mut owner, started["program"].as_str().unwrap()).await;
    assert_eq!(view["status"], "failed", "{view}");
    let ran = host.ran();
    assert_eq!(ran.len(), 1, "validation only: nothing was installed");
    assert_eq!(ran[0].stdin, standin::VALIDATE.as_bytes());
    let (_, ssh) = owner
        .call(Method::GET, &format!("/v1/compute/servers/{id}/ssh"), None)
        .await;
    let failed: Vec<&str> = ssh["report"]["findings"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|f| f["status"] == "fail")
        .map(|f| f["check"].as_str().unwrap())
        .collect();
    assert_eq!(failed, vec!["cgroup", "disk"], "{ssh}");

    // A-H04-4: the server's pinned key is not the one the host presents.
    let other = Host::new(answers(base, Arc::default(), false));
    let addr = other.serve().await.unwrap();
    let id = server(&mut owner, "moved-box").await;
    let (_, set) = owner
        .call(
            Method::PUT,
            &format!("/v1/compute/servers/{id}/ssh"),
            Some(json!({ "host": addr.ip().to_string(), "port": addr.port(),
                          "host_key": "SHA256:nThbg6kXUpJWGl7E1IGOCspRomTxdCARLviKw6E5SY8" })),
        )
        .await;
    install_key(&other, set["public_key"].as_str().unwrap());
    let (_, started) = owner
        .call(
            Method::POST,
            &format!("/v1/compute/servers/{id}/bootstrap"),
            None,
        )
        .await;
    let view = finish(&app, &mut owner, started["program"].as_str().unwrap()).await;
    assert_eq!(view["status"], "failed", "{view}");
    assert!(view.to_string().contains("host key changed"), "{view}");
    assert!(
        other.ran().is_empty(),
        "nothing ran on a host whose key changed"
    );
    let _ = std::fs::remove_dir_all(&scratch);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_key_rotation_swaps_slots_and_a_failed_test_login_keeps_the_old_key() {
    // A-H04-19: two slots; the old key goes only after the new one logged in.
    let scratch = std::env::temp_dir().join(format!("one-boot-r-{}", ulid::Ulid::new()));
    let Some(app) = served_app(&scratch, json!({})).await else {
        return;
    };
    // An uploaded key is kept after the bootstrap (only a generated key is removed).
    let (mut run, host) = bootstrap(&app, "keep-1", "root", Some(&uploaded("ops key"))).await;
    assert_eq!(run.view["status"], "succeeded", "{}", run.view);
    let path = format!("/v1/compute/servers/{}/ssh", run.server);
    let (_, before) = run.owner.call(Method::GET, &path, None).await;
    let old = before["public_key"].as_str().unwrap().to_owned();
    assert_eq!(host.authorized.lock().unwrap().len(), 1);

    let (status, started) = run
        .owner
        .call(Method::POST, &format!("{path}/rotate"), None)
        .await;
    assert_eq!(status, StatusCode::ACCEPTED, "{started}");
    let view = finish(&app, &mut run.owner, started["program"].as_str().unwrap()).await;
    assert_eq!(view["status"], "succeeded", "{view}");
    let (_, after) = run.owner.call(Method::GET, &path, None).await;
    let new = after["public_key"].as_str().unwrap().to_owned();
    assert_ne!(new, old, "a new key is active");
    let keys = host.authorized.lock().unwrap().clone();
    assert_eq!(keys.len(), 1, "the old key left authorized_keys");
    assert_eq!(keys[0].to_openssh().unwrap(), new.trim());
    let _ = std::fs::remove_dir_all(&scratch);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_rotation_whose_new_key_cannot_log_in_keeps_the_old_key() {
    let scratch = std::env::temp_dir().join(format!("one-boot-rf-{}", ulid::Ulid::new()));
    let Some(app) = served_app(&scratch, json!({})).await else {
        return;
    };
    let (mut run, host) = bootstrap(&app, "keep-2", "root", Some(&uploaded("ops key"))).await;
    assert_eq!(run.view["status"], "succeeded", "{}", run.view);
    let path = format!("/v1/compute/servers/{}/ssh", run.server);
    let (_, before) = run.owner.call(Method::GET, &path, None).await;
    // The host takes the new key's line but refuses it at login (a broken `authorized_keys`).
    host.refuses_new_keys
        .store(true, std::sync::atomic::Ordering::SeqCst);
    let (_, started) = run
        .owner
        .call(Method::POST, &format!("{path}/rotate"), None)
        .await;
    let view = finish(&app, &mut run.owner, started["program"].as_str().unwrap()).await;
    host.refuses_new_keys
        .store(false, std::sync::atomic::Ordering::SeqCst);
    assert_eq!(view["status"], "failed", "{view}");
    let (_, after) = run.owner.call(Method::GET, &path, None).await;
    assert_eq!(
        after["public_key"], before["public_key"],
        "the old key is still the active one"
    );
    assert_eq!(after["has_key"], true);
    // Known-good control: the old key still logs in (a validation run reaches the host).
    let (_, again) = run
        .owner
        .call(
            Method::POST,
            &format!("/v1/compute/servers/{}/bootstrap", run.server),
            None,
        )
        .await;
    let view = finish(&app, &mut run.owner, again["program"].as_str().unwrap()).await;
    assert_eq!(view["status"], "succeeded", "{view}");
    let _ = std::fs::remove_dir_all(&scratch);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn with_a_published_binary_the_agent_is_installed_as_a_host_service() {
    // Amendment R: on a person's own server the default is the static binary as a host
    // service; the container packaging is used only when no binary is published.
    let scratch = std::env::temp_dir().join(format!("one-boot-b-{}", ulid::Ulid::new()));
    let Some(app) = served_app(
        &scratch,
        json!({ "compute": {
            "agent_binary_url": "https://downloads.example.invalid/ever-node-x86_64",
            "agent_binary_sha256": "0b2a5c0d6e41f2c4b4b1b9e1f1d2a3c4b5a6978877665544332211ffeeddccbb"
        } }),
    )
    .await
    else {
        return;
    };
    let (run, _) = bootstrap(&app, "svc-1", "root", None).await;
    assert_eq!(run.view["status"], "succeeded", "{}", run.view);
    assert!(
        run.ran
            .iter()
            .any(|r| r.stdin == standin::INSTALL_AGENT_BINARY.as_bytes()),
        "the host-service install ran"
    );
    assert!(
        !run.ran
            .iter()
            .any(|r| r.stdin == standin::INSTALL_AGENT.as_bytes()),
        "the container install did not"
    );
    let env = run
        .ran
        .iter()
        .find(|r| r.command == standin::WRITE_AGENT_ENV)
        .map(|r| String::from_utf8_lossy(&r.stdin).into_owned())
        .unwrap();
    assert!(
        env.contains("ONE_AGENT_BINARY_URL=https://downloads.example.invalid/ever-node-x86_64")
    );
    assert!(env.contains("ONE_AGENT_BINARY_SHA256=0b2a5c0d"));
    let _ = std::fs::remove_dir_all(&scratch);
}

/// The assistant is offered `compute.servers.ssh.set` without its `private_key` (constitution IX:
/// only the credential leaves the assistant, not the action), and sets a server's SSH access with a
/// generated key. A model that sends a private key anyway has its call kept with the key redacted,
/// and the call is refused: nothing is stored. Controls: the other inputs are shown, and the
/// generated key's public line is the server's.
#[cfg(all(feature = "plugin-assistant", feature = "plugin-model-fake"))]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_assistant_sets_ssh_with_a_generated_key_and_never_takes_a_private_one() {
    use super::{ask, assistant_rows_holding, kept_tool_calls, shown_schema};

    let Some(app) = super::app().await else {
        return;
    };
    let mut owner = app.sign_in(&unique("boots2")).await;
    pro_team(&app, &mut owner).await;
    let id = server(&mut owner, "chat-box").await;

    let shown = shown_schema(&app, &mut owner, "compute.servers.ssh.set").await;
    let offered: Value = serde_json::from_str(
        shown
            .strip_prefix("offered: ")
            .unwrap_or_else(|| panic!("{shown}")),
    )
    .unwrap();
    assert!(
        offered["properties"].get("private_key").is_none(),
        "{shown}"
    );
    for kept in ["server", "host", "port", "user", "host_key", "keep_key"] {
        assert!(offered["properties"].get(kept).is_some(), "{kept}: {shown}");
    }

    // A private key sent anyway: redacted in what is kept, refused, nothing stored.
    let sentinel = format!("SENTINEL-S2-KEY-{}", ulid::Ulid::new());
    let body = json!({ "server": id, "host": "203.0.113.10", "private_key": sentinel });
    let convo = ask(
        &app,
        &mut owner,
        &format!("call compute.servers.ssh.set {body}"),
    )
    .await;
    let kept = kept_tool_calls(&app, &convo).await;
    assert_eq!(kept.len(), 1, "{convo}");
    assert_eq!(
        kept[0]["arguments"]["private_key"], "[redacted]",
        "{kept:?}"
    );
    assert_eq!(kept[0]["arguments"]["host"], "203.0.113.10", "{kept:?}");
    assert_eq!(assistant_rows_holding(&app, &convo, &sentinel).await, 0);
    assert!(
        convo
            .to_string()
            .contains("was given a credential, which the assistant never takes"),
        "{convo}"
    );
    let (_, ssh) = owner
        .call(Method::GET, &format!("/v1/compute/servers/{id}/ssh"), None)
        .await;
    assert_eq!(ssh["ssh"], Value::Null, "nothing was stored: {ssh}");

    // Without one: the key is generated, and the model is told its public line.
    let convo = ask(
        &app,
        &mut owner,
        &format!(r#"call compute.servers.ssh.set {{"server":"{id}","host":"203.0.113.10"}}"#),
    )
    .await;
    assert_eq!(convo["state"], "idle", "{convo}");
    let answered: String = sqlx::query_scalar(
        "SELECT content FROM p_assistant.messages
          WHERE conversation_id = $1 AND role = 'tool' ORDER BY created_at DESC LIMIT 1",
    )
    .bind(convo["id"].as_str().unwrap())
    .fetch_one(app.inspect())
    .await
    .unwrap();
    let answered: Value = serde_json::from_str(&answered).unwrap_or_else(|_| panic!("{answered}"));
    assert_eq!(answered["generated"], true, "{answered}");
    let (_, ssh) = owner
        .call(Method::GET, &format!("/v1/compute/servers/{id}/ssh"), None)
        .await;
    assert_eq!(ssh["ssh"]["host"], "203.0.113.10", "{ssh}");
    assert_eq!(ssh["public_key"], answered["public_key"], "{ssh}");
}

/// One keeps a server's key while a bootstrap of the server runs, however that bootstrap was
/// started (here by hand, as after an adoption stopped part way), since its later steps connect
/// with it: forgetting the key then is `409`, worth asking again, and the key stays; once the
/// bootstrap ended (canceled here), the key is forgotten (control).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_key_is_kept_while_a_bootstrap_of_its_server_runs() {
    let Some(app) = super::app().await else {
        return;
    };
    let mut owner = app.sign_in(&unique("bootkeep")).await;
    pro_team(&app, &mut owner).await;
    let id = server(&mut owner, "kept-key").await;
    let (status, set) = owner
        .call(
            Method::PUT,
            &format!("/v1/compute/servers/{id}/ssh"),
            Some(json!({ "host": "203.0.113.10", "private_key": uploaded("kept-key") })),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{set}");
    let (status, started) = owner
        .call(
            Method::POST,
            &format!("/v1/compute/servers/{id}/bootstrap"),
            None,
        )
        .await;
    assert_eq!(status, StatusCode::ACCEPTED, "{started}");
    let program = started["program"].as_str().unwrap().to_owned();
    // Never driven: the bootstrap stays running.
    let (status, refused) = owner
        .call(
            Method::DELETE,
            &format!("/v1/compute/servers/{id}/ssh/key"),
            None,
        )
        .await;
    assert_eq!(status, StatusCode::CONFLICT, "{refused}");
    // `OneError::Conflict`, which the platform counts as worth retrying (`is_retryable`).
    assert_eq!(
        refused["type"], "urn:ever-one:conflict",
        "worth asking again: {refused}"
    );
    assert!(
        refused["detail"].as_str().unwrap().contains(&program),
        "{refused}"
    );
    // It says how to end that program.
    assert!(
        refused["detail"]
            .as_str()
            .unwrap()
            .contains("programs.cancel"),
        "{refused}"
    );
    let (_, ssh) = owner
        .call(Method::GET, &format!("/v1/compute/servers/{id}/ssh"), None)
        .await;
    assert_eq!(ssh["has_key"], true, "the key stays: {ssh}");

    // Control: once the bootstrap ended, the key is forgotten.
    let (status, body) = owner
        .call(
            Method::POST,
            &format!("/v1/programs/{program}/signal/cancel"),
            None,
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    app.drive_program(&program).await;
    let (_, view) = owner
        .call(Method::GET, &format!("/v1/programs/{program}"), None)
        .await;
    assert_eq!(view["status"], "canceled", "{view}");
    let (status, forgot) = owner
        .call(
            Method::DELETE,
            &format!("/v1/compute/servers/{id}/ssh/key"),
            None,
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{forgot}");
    let (_, ssh) = owner
        .call(Method::GET, &format!("/v1/compute/servers/{id}/ssh"), None)
        .await;
    assert_eq!(ssh["has_key"], false, "{ssh}");
}

/// A key rotation opens the stored key too, so One keeps a server's key while a rotation of the
/// server runs as it does for a bootstrap: forgetting it then is `409`, naming the rotation and how
/// to end it, and the key stays; once the rotation ended (canceled here), the key is forgotten
/// (control).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_key_is_kept_while_a_rotation_of_its_server_runs() {
    let Some(app) = super::app().await else {
        return;
    };
    let mut owner = app.sign_in(&unique("rotkeep")).await;
    pro_team(&app, &mut owner).await;
    let id = server(&mut owner, "rotated-key").await;
    let path = format!("/v1/compute/servers/{id}/ssh");
    let (status, set) = owner
        .call(
            Method::PUT,
            &path,
            Some(
                json!({ "host": "203.0.113.10", "private_key": uploaded("rotated-key"),
                          "host_key": "SHA256:nThbg6kXUpJWGl7E1IGOCspRomTxdCARLviKw6E5SY8" }),
            ),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{set}");
    let (status, started) = owner
        .call(Method::POST, &format!("{path}/rotate"), None)
        .await;
    assert_eq!(status, StatusCode::ACCEPTED, "{started}");
    let program = started["program"].as_str().unwrap().to_owned();
    // Never driven: the rotation stays running.
    let (status, refused) = owner
        .call(Method::DELETE, &format!("{path}/key"), None)
        .await;
    assert_eq!(status, StatusCode::CONFLICT, "{refused}");
    assert_eq!(refused["type"], "urn:ever-one:conflict", "{refused}");
    let detail = refused["detail"].as_str().unwrap();
    assert!(
        detail.contains(&program) && detail.contains("programs.cancel"),
        "{refused}"
    );
    let (_, ssh) = owner.call(Method::GET, &path, None).await;
    assert_eq!(ssh["has_key"], true, "the key stays: {ssh}");

    let (status, body) = owner
        .call(
            Method::POST,
            &format!("/v1/programs/{program}/signal/cancel"),
            None,
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    app.drive_program(&program).await;
    let (_, view) = owner
        .call(Method::GET, &format!("/v1/programs/{program}"), None)
        .await;
    assert_eq!(view["status"], "canceled", "{view}");
    let (status, forgot) = owner
        .call(Method::DELETE, &format!("{path}/key"), None)
        .await;
    assert_eq!(status, StatusCode::OK, "{forgot}");
    let (_, ssh) = owner.call(Method::GET, &path, None).await;
    assert_eq!(ssh["has_key"], false, "{ssh}");
}
