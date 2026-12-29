//! `GitOps` with a workspace observer. The repository and Kubernetes API are local fixtures.
//! Approval is explicit. The observer sees the files proposed by the real rollout.

use super::{
    Client, FakeApiServer, Method, PLANTED, StatusCode, Value, attach_app, cluster, due,
    enterprise_team, json, kubeconfig, published, row, start, unique,
};
use ever_one_vcs_api::{Credential, SourceCx, VcsProvider};

const RELEASE: &str = "one.ever.co/release";

/// Simulate a missing branch, then a readable branch again. Updating the settings
/// rechecks the branch without requiring it to exist to turn off auto-merge.
pub(super) async fn check_branch_health(app: &super::App, alice: &mut Client, id: &str) {
    for (branch, update, expected) in [
        ("gone", json!({"auto_merge":false}), "degraded"),
        ("main", json!({}), "healthy"),
    ] {
        sqlx::query("UPDATE p_kubernetes.gitops_targets SET branch=$2 WHERE target_id=$1")
            .bind(id)
            .bind(branch)
            .execute(app.inspect())
            .await
            .unwrap();
        let (status, settings) = alice
            .call(
                Method::PATCH,
                &format!("/v1/kubernetes/gitops/{id}"),
                Some(update),
            )
            .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(settings["auto_merge"], false);
        let (status, current) = alice
            .call(Method::GET, &format!("/v1/compute/targets/{id}"), None)
            .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(current["health"], expected);
        assert!(current["health_at"].is_string());
    }
}

pub(super) async fn observer(alice: &mut Client, app: &super::App, api: &FakeApiServer) -> String {
    api.answer_with(cluster(published(&[])));
    let (server, ca) = api.serve_tls().await;
    let (status, attached) = alice
        .call(
            Method::POST,
            "/v1/kubernetes/clusters",
            Some(json!({
                "name": "observer", "kubeconfig": kubeconfig(&server, &ca, PLANTED)
            })),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED);
    app.drive_program(attached["program"].as_str().unwrap())
        .await;
    let _ = api.take();
    attached["id"].as_str().unwrap().to_owned()
}

/// Return the proposed Deployment with a controller's status and a settled current replica set.
pub(super) fn observed(deployment: &Value) -> (Value, Value) {
    let mut live = deployment.clone();
    live["metadata"]["uid"] = json!("deployment-uid");
    live["metadata"]["generation"] = json!(3);
    live["status"] = json!({"observedGeneration": 3});
    let replicas = &live["spec"]["replicas"];
    let set = json!({
        "kind": "ReplicaSet",
        "metadata": {
            "labels": live["spec"]["template"]["metadata"]["labels"], "generation": 2,
            "ownerReferences": [{"controller": true, "uid": live["metadata"]["uid"]}]
        },
        "spec": {"template": live["spec"]["template"]},
        "status": {"observedGeneration": 2, "replicas": replicas, "readyReplicas": replicas}
    });
    (live, set)
}

fn publish(api: &FakeApiServer, deployment: Value, set: Value, routes: Value) {
    let ns = deployment["metadata"]["namespace"].as_str().unwrap();
    let prefix = format!("/apis/apps/v1/namespaces/{ns}/");
    let ingress = format!("/apis/networking.k8s.io/v1/namespaces/{ns}/ingresses");
    api.answer_with(move |call| {
        let items = match call.path.strip_prefix(&prefix) {
            Some("deployments") => json!([deployment]),
            Some("replicasets") => json!([set]),
            _ if call.path == ingress => routes.clone(),
            _ => json!([]),
        };
        Some((StatusCode::OK, json!({"items":items, "metadata":{}})))
    });
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn gitops_waits_for_the_approved_release_and_its_live_image() {
    rollout(false).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn gitops_checks_the_release_on_a_host_scoped_ingress() {
    rollout(true).await;
}

#[allow(
    clippy::too_many_lines,
    reason = "one rollout from proposal through live observation"
)]
async fn rollout(public: bool) {
    let Some(app) = attach_app().await else {
        return;
    };
    let mut alice = app.sign_in(&unique("observer")).await;
    let team = enterprise_team(&app, &mut alice).await;
    let api = FakeApiServer::new();
    let observer = observer(&mut alice, &app, &api).await;

    let tag = ulid::Ulid::new().to_string().to_lowercase()[20..].to_owned();
    let name = format!("custom-{tag}");
    let host = ever_one_plugin_vcs_fake::scripted::FakeHost::new();
    let repo = host
        .fake()
        .create_with("fake-org", &name, &[("README.md", "owned by the team\n")])
        .unwrap();
    let (status, connection) = alice
        .call(
            Method::POST,
            "/v1/sources/connections",
            Some(json!({"host":"fake", "kind":"installation", "installation":"fake-installation"})),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED);
    let (status, target) = alice
        .call(
            Method::POST,
            "/v1/kubernetes/gitops",
            Some(json!({
                "name": name, "host":"fake", "connection":connection["id"],
                "repository":format!("fake-org/{name}"), "path":"apps", "observer":observer,
            })),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{target}");
    assert_eq!(target["auto_merge"], false);
    assert_eq!(target["layout"], "flat");
    let (status, project) = alice
        .call(
            Method::POST,
            "/v1/projects",
            Some(json!({"name":name, "kind":"app"})),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED);
    let image = format!("registry.test/static@sha256:{}", "a".repeat(64));
    let expose = if public { "public" } else { "internal" };
    let mut spec = json!({
        "image":image,
        "processes":[{"name":"web","ports":[{"name":"http","port":8080,"expose":expose}]}]
    });
    if public {
        spec["routes"] = json!([{
            "name":"web","process":"web","port":"http","hosts":["paper.example.test"]
        }]);
    }
    let (status, web) = alice.call(
        Method::POST, "/v1/resources", Some(json!({
            "project":project["slug"], "environment":"development", "kind":"app", "name":"paper",
            "spec":spec,
            "placement":{"target":target["id"]}
        })),
    ).await;
    assert_eq!(status, StatusCode::CREATED, "{web}");
    let id = web["id"].as_str().unwrap();
    let (deployment, program) = start(&mut alice, id).await;
    app.drive_program(&program).await;
    assert_eq!(row(&mut alice, &deployment).await["status"], "building");
    let requests = host.fake().change_requests(&repo);
    assert_eq!(requests.len(), 1);
    let proposal = &requests[0];
    assert_eq!(host.fake().files_at(&repo, "main").len(), 1);
    let files = host.fake().files_at(&repo, &proposal.head_ref);
    let object = |prefix: &str| -> Value {
        let (_, text) = files
            .iter()
            .find(|(path, _)| path.contains(prefix))
            .unwrap();
        serde_json::from_str(text).unwrap()
    };
    let proposed = object("/deployment-");
    let service = object("/service-");
    assert_eq!(service["spec"]["type"], "ClusterIP");
    assert_eq!(service["spec"]["ports"][0]["port"], 8080);
    assert_eq!(service["spec"]["ports"][0]["protocol"], "TCP");
    let release = &proposed["metadata"]["labels"][RELEASE];
    assert!(release.as_str().unwrap().starts_with("rel_"));
    let routes = if public {
        let route = object("/ingress-");
        assert_eq!(route["spec"]["rules"][0]["host"], "paper.example.test");
        assert_eq!(&route["metadata"]["labels"][RELEASE], release);
        json!([route])
    } else {
        assert!(files.keys().all(|path| !path.contains("/ingress-")));
        json!([])
    };
    assert_eq!(
        proposed["spec"]["template"]["spec"]["containers"][0]["image"],
        image
    );
    assert!(
        proposed["spec"]["template"]["metadata"]["labels"]
            .get(RELEASE)
            .is_none()
    );
    let pool = &app.assembled.state.pool;
    // Even an apparently ready observer cannot skip the human merge.
    let (live, set) = observed(&proposed);
    publish(&api, live.clone(), set.clone(), routes.clone());
    due(pool, &program).await;
    app.drive_program(&program).await;
    assert_eq!(row(&mut alice, &deployment).await["status"], "building");
    assert!(api.take().is_empty());
    host.fake()
        .merge_change_request(&repo, proposal.number)
        .unwrap();

    // A previous release, a stale generation and a modified image cannot each claim readiness.
    let mut stale = live.clone();
    stale["metadata"]["labels"][RELEASE] = json!("rel_previous");
    let mut old = live.clone();
    old["status"]["observedGeneration"] = json!(2);
    let mut wrong = live.clone();
    wrong["spec"]["template"]["spec"]["containers"][0]["image"] =
        json!("registry.test/other:latest");
    let mut old_set = set.clone();
    let mut foreign = set.clone();
    foreign["metadata"]["ownerReferences"][0]["uid"] = json!("unrelated");
    old_set["spec"]["template"]["spec"]["containers"][0]["image"] =
        json!("registry.test/other:latest");
    for (reason, d, rs) in [
        ("previous release", stale, set.clone()),
        ("unseen generation", old, set.clone()),
        ("different deployment image", wrong, set.clone()),
        ("different replica set image", live.clone(), old_set),
        ("unrelated replica set", live.clone(), foreign),
    ] {
        publish(&api, d, rs, routes.clone());
        due(pool, &program).await;
        app.drive_program(&program).await;
        assert_eq!(
            row(&mut alice, &deployment).await["status"],
            "building",
            "{reason}"
        );
        let calls = api.take();
        assert!(calls.iter().any(|c| c.path.ends_with("/deployments")));
        assert!(calls.iter().all(|c| c.method == Method::GET));
    }
    if public {
        let mut stale = routes.clone();
        stale[0]["metadata"]["labels"][RELEASE] = json!("rel_previous");
        publish(&api, live.clone(), set.clone(), stale);
        due(pool, &program).await;
        app.drive_program(&program).await;
        assert_eq!(row(&mut alice, &deployment).await["status"], "building");
    }
    publish(&api, live, set, routes);
    due(pool, &program).await;
    app.drive_program(&program).await;
    let ready = row(&mut alice, &deployment).await;
    assert_eq!(ready["status"], "ready", "{ready}");
    assert_eq!(&ready["releaseId"], release);
    let (_, current) = alice
        .call(Method::GET, &format!("/v1/resources/{id}"), None)
        .await;
    assert_eq!(&current["current_release_id"], release);
    assert_eq!(current["observed_generation"], current["generation"]);
    assert_eq!(host.fake().change_requests(&repo).len(), 1);
    assert!(api.take().iter().all(|c| c.method == Method::GET));

    // Same exact inputs, new platform release. A reviewer's refusal must not accidentally
    // poll the previous, still-healthy release and switch the resource to this one.
    let (second, program) = start(&mut alice, id).await;
    app.drive_program(&program).await;
    let requests = host.fake().change_requests(&repo);
    assert_eq!(requests.len(), 2);
    let next = requests
        .iter()
        .find(|r| r.number != proposal.number)
        .unwrap();
    let reviewer = SourceCx::new(
        team.parse().unwrap(),
        connection["id"].as_str().unwrap(),
        Credential::Installation {
            id: "fake-installation".to_owned(),
        },
    );
    host.fake()
        .close_change_request(&reviewer, &repo, next.number, "declined")
        .await
        .unwrap();
    due(pool, &program).await;
    app.drive_program(&program).await;
    let refused = row(&mut alice, &second).await;
    assert_eq!(refused["status"], "error", "{refused}");
    assert!(refused["message"].as_str().unwrap().contains("not merged"));
    assert_eq!(host.fake().change_requests(&repo).len(), 2);
    let (_, current) = alice
        .call(Method::GET, &format!("/v1/resources/{id}"), None)
        .await;
    assert_eq!(&current["current_release_id"], release);
}
