//! Opt-in install on a fresh node. The guest links to this server's actual node
//! endpoints through a private byte relay; no node command is simulated.

use std::{env, path::Path, time::Duration};
use tokio::{
    process::Command,
    time::{sleep, timeout},
};
use tokio_util::sync::CancellationToken;

use super::super::{
    full_key,
    kubernetes::install::{create, executor},
};
use super::{Client, Method, StatusCode, base, json, served_app, server, server_view, unique};

async fn group(owner: &mut Client, server_id: &str) {
    let (status, _) = owner
        .call(
            Method::PUT,
            &format!("/v1/compute/servers/{server_id}/labels"),
            Some(json!({"labels":{"tier":"guest"}})),
        )
        .await;
    assert_eq!(status, StatusCode::OK);
    let (status, group) = owner
        .call(
            Method::PUT,
            "/v1/compute/server-groups/guests",
            Some(json!({"selector":"tier=guest"})),
        )
        .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(group["servers"], json!([server_id]));
}

async fn install(root: &Path, exchange: &Path) {
    let app = served_app(
        root,
        json!({
            "builder-fake":{"enabled":true},
            "deploy-fake":{"enabled":true,"fake_builder":false,"delay_ms":20},
            "registry-fake":{"enabled":true}
        }),
    )
    .await
    .unwrap();
    let mut owner = app.sign_in(&unique("install")).await;
    let (server_id, token) = server(&app, &mut owner).await;
    let origin = base(&app);
    let helper = |name| {
        let mut cmd = Command::new("python3");
        cmd.arg(env::var_os(name).unwrap())
            .env_clear()
            .env("PATH", env::var_os("PATH").unwrap())
            .env("HOME", root)
            .env("TMPDIR", root)
            .env("ONE_URL", &origin)
            .current_dir(root)
            .kill_on_drop(true);
        cmd
    };
    let mut relay = helper("ONE_TEST_NODE_RELAY")
        .env("ONE_TEST_EXCHANGE", exchange)
        .env("ONE_AGENT_TOKEN", token)
        .spawn()
        .unwrap();

    timeout(Duration::from_secs(90), async {
        while server_view(&mut owner, &server_id).await["link"]["mode"] != "ws" {
            assert!(relay.try_wait().unwrap().is_none(), "guest link exited");
            sleep(Duration::from_millis(250)).await;
        }
    })
    .await
    .expect("agent links over WebSocket");
    let target: String =
        sqlx::query_scalar("SELECT id FROM p_compute.targets WHERE server_id = $1")
            .bind(&server_id)
            .fetch_one(app.inspect())
            .await
            .unwrap();
    let (status, view) = owner
        .call(Method::GET, &format!("/v1/compute/targets/{target}"), None)
        .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(view["health"], "healthy");
    assert_eq!(view["kind"], "node");
    eprintln!("The guest agent linked over WebSocket and the node is healthy.");
    let via_group = env::var("ONE_TEST_NODE_GROUP").is_ok_and(|v| v == "1");
    if via_group {
        group(&mut owner, &server_id).await;
    }
    let project = create(
        &mut owner,
        "/v1/projects",
        json!({"name":"custom","kind":"app"}),
    )
    .await;
    create(
        &mut owner,
        "/v1/registry/registries",
        json!({
            "name":"Main", "provider":"fake", "flavour":"generic",
            "endpoint":"registry.builds.test", "namespace":"acme", "default_push":true
        }),
    )
    .await;
    let key = full_key(&mut owner).await;
    executor::attach(&app, &origin, root);
    let cancel = CancellationToken::new();
    let worker = tokio::spawn(crate::worker::run(
        app.assembled.state.pool.clone(),
        app.assembled.projection.clone(),
        app.jobs.clone(),
        cancel.clone(),
    ));
    let mut client = helper("ONE_TEST_CLIENT")
        .arg("--client")
        .env("ONE_API_KEY", key)
        .env("ONE_TEST_PROJECT", project["slug"].as_str().unwrap())
        .env("ONE_TEST_TARGET", &target)
        .env("ONE_TEST_NODE", if via_group { "group" } else { "direct" })
        .spawn()
        .unwrap();
    assert!(client.wait().await.unwrap().success());
    assert!(root.join("checkout/public/index.html").is_file());
    timeout(Duration::from_secs(60), async {
        while !exchange.join("node-result.json").is_file() {
            assert!(
                relay.try_wait().unwrap().is_none(),
                "agent link exited before HTTP proof"
            );
            sleep(Duration::from_millis(500)).await;
        }
    })
    .await
    .expect("node serving the installed app");
    assert_eq!(
        server_view(&mut owner, &server_id).await["link"]["mode"],
        "ws"
    );
    cancel.cancel();
    worker.await.unwrap();
    relay.kill().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "scripts/test-app-gitops.py --node creates a fresh socket-only database and launchers"]
async fn signed_release_install() {
    let root = env::var("ONE_TEST_ROOT").unwrap();
    assert!(root.starts_with("/tmp/one-gitops-"));
    let socket = format!(
        "postgres://onesmoke@localhost/postgres?host={}",
        root.replace('/', "%2F")
    );
    assert!(env::var("DATABASE_URL").is_ok_and(|url| url == socket));
    let exchange = env::var("ONE_TEST_EXCHANGE").unwrap();
    assert!(env::var("ONE_TEST_GUEST_BUILD").is_ok_and(|dir| dir == exchange));
    assert!(!Path::new(&exchange).join("node-result.json").exists());
    timeout(
        Duration::from_secs(510),
        install(Path::new(&root), Path::new(&exchange)),
    )
    .await
    .unwrap();
}
