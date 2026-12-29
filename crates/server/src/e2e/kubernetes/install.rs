//! Opt-in signed install from the real router and CLI into the assembled server.
//! The Git host and registry grants are fixtures. The API serves either
//! synthetic objects or a snapshot of the exact proposal applied in an offline guest.

use std::{
    env, fs,
    net::SocketAddr,
    path::{Path, PathBuf},
    time::Duration,
};
use tokio::{
    net::TcpListener,
    process::Command,
    time::{sleep, timeout},
};
use tokio_util::sync::CancellationToken;

use super::super::full_key;
use super::{
    App, Client, FakeApiServer, Method, StatusCode, Value, app_with, enterprise_team, json,
    observer, unique,
};

pub(in crate::e2e) mod executor;

pub(in crate::e2e) async fn create(alice: &mut Client, path: &str, body: Value) -> Value {
    let (status, result) = alice.call(Method::POST, path, Some(body)).await;
    assert_eq!(status, StatusCode::CREATED, "{path}");
    result
}

async fn destination(alice: &mut Client, observer: &str, name: &str) -> (String, String) {
    let connection = create(
        alice,
        "/v1/sources/connections",
        json!({
            "host":"fake", "kind":"installation", "installation":"fake-installation"
        }),
    )
    .await;
    let target = create(
        alice,
        "/v1/kubernetes/gitops",
        json!({
            "name":name, "host":"fake", "connection":connection["id"],
            "repository":format!("fake-org/{name}"), "path":"apps", "observer":observer,
        }),
    )
    .await;
    assert_eq!(target["auto_merge"], false);
    let project = create(alice, "/v1/projects", json!({"name":name,"kind":"app"})).await;
    create(
        alice,
        "/v1/registry/registries",
        json!({
            "name":"Main", "provider":"fake", "flavour":"generic",
            "endpoint":"registry.builds.test", "namespace":"acme", "default_push":true
        }),
    )
    .await;
    (
        project["slug"].as_str().unwrap().into(),
        target["id"].as_str().unwrap().into(),
    )
}

fn serve(api: &FakeApiServer, ns: &str, objects: &[Value]) {
    let apps = format!("/apis/apps/v1/namespaces/{ns}/");
    let pods = format!("/api/v1/namespaces/{ns}/pods");
    let items = |kind: &str| {
        objects
            .iter()
            .filter(|o| o["kind"] == kind)
            .cloned()
            .collect::<Vec<_>>()
    };
    let deployments = items("Deployment");
    let sets = items("ReplicaSet");
    let running = items("Pod");
    let discover = super::cluster(super::published(&[]));
    api.answer_with(move |call| {
        let found = match call.path.strip_prefix(&apps) {
            Some("deployments") => &deployments,
            Some("replicasets") => &sets,
            _ if call.path == pods => &running,
            _ => return discover(call),
        };
        Some((StatusCode::OK, json!({"items":found,"metadata":{}})))
    });
}

async fn observe(api: &FakeApiServer, files: &Value, proposed: &Value) {
    let ns = proposed["metadata"]["namespace"].as_str().unwrap();
    if let Some(exchange) = env::var_os("ONE_TEST_EXCHANGE") {
        let dir = PathBuf::from(exchange);
        let output = dir.join("result.json");
        assert!(!output.exists());
        serve(api, ns, &[]);
        fs::write(dir.join("proposal.tmp"), serde_json::to_vec(files).unwrap()).unwrap();
        fs::rename(dir.join("proposal.tmp"), dir.join("proposal.json")).unwrap();
        eprintln!("Merged the proposal. Waiting for the offline cluster.");
        while !output.is_file() {
            sleep(Duration::from_millis(500)).await;
        }
        let items: Vec<Value> = serde_json::from_slice(&fs::read(output).unwrap()).unwrap();
        for kind in ["Deployment", "ReplicaSet", "Pod"] {
            let item = items.iter().find(|o| o["kind"] == kind).unwrap();
            assert_eq!(item["metadata"]["namespace"], ns);
            assert!(item["metadata"]["uid"].is_string());
        }
        eprintln!("Serving the cluster snapshot over the observer's TLS API.");
        serve(api, ns, &items);
    } else {
        let (live, set) = observer::observed(proposed);
        serve(api, ns, &[live, set]);
    }
}

async fn install(root: &Path, app: &App, origin: &str) {
    let mut alice = app.sign_in(&unique("install")).await;
    enterprise_team(app, &mut alice).await;
    let api = FakeApiServer::new();
    let cluster = observer::observer(&mut alice, app, &api).await;
    let host = ever_one_plugin_vcs_fake::scripted::FakeHost::new();
    let name = "custom";
    let repo = host
        .fake()
        .create_with("fake-org", name, &[("README.md", "test\n")])
        .unwrap();
    let (project, target) = destination(&mut alice, &cluster, name).await;
    let key = full_key(&mut alice).await;
    executor::attach(app, origin, root);
    let cancel = CancellationToken::new();
    let worker = tokio::spawn(crate::worker::run(
        app.assembled.state.pool.clone(),
        app.assembled.projection.clone(),
        app.jobs.clone(),
        cancel.clone(),
    ));
    let mut client = Command::new("python3")
        .arg(env::var_os("ONE_TEST_CLIENT").unwrap())
        .arg("--client")
        .env_clear()
        .env("PATH", env::var_os("PATH").unwrap())
        .env("HOME", root)
        .env("TMPDIR", root)
        .env("ONE_URL", origin)
        .env("ONE_API_KEY", key)
        .env("ONE_TEST_PROJECT", project)
        .env("ONE_TEST_TARGET", target)
        .current_dir(root)
        .kill_on_drop(true)
        .spawn()
        .unwrap();
    let proposal = loop {
        if let Some(exit) = client.try_wait().unwrap() {
            panic!("client exited before proposing: {exit}");
        }
        if let Some(proposal) = host.fake().change_requests(&repo).pop() {
            break proposal;
        }
        sleep(Duration::from_millis(200)).await;
    };
    assert!(root.join("checkout/public/index.html").is_file());
    assert_eq!(host.fake().files_at(&repo, "main").len(), 1);
    let files = host.fake().files_at(&repo, &proposal.head_ref);
    let object = |prefix: &str| -> Value {
        let text = files
            .iter()
            .find(|(path, _)| path.contains(prefix))
            .unwrap()
            .1;
        serde_json::from_str(text).unwrap()
    };
    let proposed = object("/deployment-");
    let release = &proposed["metadata"]["labels"]["one.ever.co/release"];
    assert!(release.as_str().unwrap().starts_with("rel_"));
    assert!(files.keys().all(|p| !p.contains("/ingress-")));
    let service = object("/service-");
    assert_eq!(service["spec"]["type"], "ClusterIP");
    assert_eq!(service["spec"]["ports"][0]["port"], 8080);
    // The real worker also refreshes cluster health and access reviews. Neither
    // may inspect or modify this workload before its repository approval.
    let scope = format!(
        "/namespaces/{}/",
        proposed["metadata"]["namespace"].as_str().unwrap()
    );
    assert!(api.take().iter().all(|c| !c.path.contains(&scope)));
    host.fake()
        .merge_change_request(&repo, proposal.number)
        .unwrap();
    assert_eq!(host.fake().files_at(&repo, "main"), files);
    observe(&api, &json!(files), &proposed).await;
    assert!(client.wait().await.unwrap().success());
    let result: Value =
        serde_json::from_slice(&fs::read(root.join("report.json")).unwrap()).unwrap();
    assert_eq!(&result["release"], release);
    assert_eq!(host.fake().change_requests(&repo).len(), 1);
    let calls: Vec<_> = api
        .take()
        .into_iter()
        .filter(|c| c.path.contains(&scope))
        .collect();
    assert!(calls.iter().all(|c| c.method == Method::GET));
    assert!(calls.iter().any(|c| c.path.ends_with("/deployments")));
    assert!(calls.iter().any(|c| c.path.ends_with("/replicasets")));
    cancel.cancel();
    worker.await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "scripts/test-app-gitops.py creates a fresh socket-only database and launchers"]
async fn signed_release_install() {
    let root = env::var("ONE_TEST_ROOT").unwrap();
    assert!(root.starts_with("/tmp/one-gitops-"));
    // Keep an unrelated database URL out of assertion failures.
    let socket = format!(
        "postgres://onesmoke@localhost/postgres?host={}",
        root.replace('/', "%2F")
    );
    assert!(env::var("DATABASE_URL").is_ok_and(|url| url == socket));
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let origin = format!("http://{}", listener.local_addr().unwrap());
    let root = Path::new(&root);
    let app = app_with(
        &origin,
        json!({
            "kubernetes":{"allow_private_api_servers":true},
            "storage-fs":{"root":root.join("storage")},
            "builder-fake":{"enabled":true},
            "deploy-fake":{"enabled":true,"fake_builder":false,"delay_ms":20},
            "registry-fake":{"enabled":true}
        }),
    )
    .await
    .unwrap();
    let router = app.assembled.router.clone();
    let server = tokio::spawn(async move {
        axum::serve(
            listener,
            router.into_make_service_with_connect_info::<SocketAddr>(),
        )
        .await
        .unwrap();
    });
    timeout(Duration::from_secs(390), install(root, &app, &origin))
        .await
        .unwrap();
    server.abort();
}
