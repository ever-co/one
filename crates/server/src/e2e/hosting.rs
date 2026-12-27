//! The hosting plugin's cluster path (`hosting`, deploy target `ever`) against a stand-in for the
//! Kubernetes API: what it applies for a site, and how a deleted project's sites come down (the
//! `hosting.removed` consumer and the reaper's sweep). Nothing else drives this path without a
//! cluster; the live tier (R144) runs `runner-k8s` against a real one.
//!
//! Needs `node` (the build) and `ONE_E2E_HOSTING_URL_KEY` (32+ chars), which this app's hosting
//! reads as its URL key (`url_key_env`). Only this app: the usual `ONE_HOSTING_URL_KEY` would wake
//! hosting in every test app on a machine with a Kubernetes service account (a CI runner pod).
//! CI and `just verify` set it; elsewhere the test is skipped with a message.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use axum::http::{Method, StatusCode};
use ever_one_k8s_apply::testing::FakeApiServer;
use serde_json::{Value, json};

use super::{
    App, BUILD_SCRIPT, Client, HOSTING_LOCAL, ago, base_config, bearer_call, database, slot,
    unique, wait_for_the_horizon,
};
use crate::app::assemble;
use crate::worker::{Jobs, WhenBusy, consume_once};

/// A call the stand-in API received.
#[derive(Clone, Debug)]
struct Call {
    method: Method,
    path: String,
    body: Value,
}

/// A stand-in for the Kubernetes API (`ever-one-k8s-apply`'s recording server): it accepts every
/// apply and delete and records each call, and with `fail_deletes` set it refuses deletes (an
/// unreachable cluster).
#[derive(Clone, Default)]
struct FakeKube {
    server: FakeApiServer,
    fail_deletes: Arc<AtomicBool>,
}

impl FakeKube {
    /// Serves it on a loopback port; returns its base URL.
    async fn serve(&self) -> String {
        let refuse = Arc::clone(&self.fail_deletes);
        self.server.answer_with(move |call| {
            (call.method == Method::DELETE && refuse.load(Ordering::SeqCst))
                .then(|| (StatusCode::SERVICE_UNAVAILABLE, json!({})))
        });
        self.server.serve().await
    }

    /// The calls since the last `take`. Every one is checked against the request shapes hosting
    /// has always sent (spec 028 A-H07-2): an apply is a forced server-side apply by the field
    /// manager `ever-one` whose body is the object's compact JSON, a delete carries nothing.
    fn take(&self) -> Vec<Call> {
        self.server
            .take()
            .into_iter()
            .map(|call| {
                if call.method == Method::PATCH {
                    assert_eq!(
                        call.query.as_deref(),
                        Some("fieldManager=ever-one&force=true"),
                        "{}",
                        call.path
                    );
                    assert_eq!(
                        call.content_type.as_deref(),
                        Some("application/apply-patch+yaml"),
                        "{}",
                        call.path
                    );
                    assert_eq!(
                        call.body,
                        call.json().to_string().into_bytes(),
                        "{}: the body is the object's compact JSON",
                        call.path
                    );
                } else {
                    assert_eq!(call.method, Method::DELETE, "{}", call.path);
                    assert_eq!(call.query, None, "{}", call.path);
                    assert!(call.body.is_empty(), "{}", call.path);
                }
                Call {
                    body: call.json(),
                    method: call.method,
                    path: call.path,
                }
            })
            .collect()
    }
}

/// The five objects of a site, in the order hosting applies them.
const KINDS: [&str; 5] = [
    "secrets",
    "deployments",
    "services",
    "networkpolicies",
    "ingresses",
];

/// The site an apply wrote (its object name and its environment), checked against [`KINDS`].
fn applied(calls: &[Call]) -> (String, serde_json::Map<String, Value>) {
    let patches: Vec<&Call> = calls.iter().filter(|c| c.method == Method::PATCH).collect();
    assert_eq!(
        patches.len(),
        KINDS.len(),
        "one apply per object: {calls:?}"
    );
    let name = patches[0].body["metadata"]["name"]
        .as_str()
        .unwrap()
        .to_owned();
    for (call, kind) in patches.iter().zip(KINDS) {
        assert!(
            call.path
                .ends_with(&format!("/namespaces/sites/{kind}/{name}")),
            "{} is not the {kind} of {name}",
            call.path
        );
    }
    let env = patches[0].body["stringData"].as_object().unwrap().clone();
    (name, env)
}

/// The objects a teardown removed: every kind of `name`'s site, and nothing else.
fn removed(calls: &[Call], name: &str) {
    let mut deleted: Vec<String> = calls
        .iter()
        .filter(|c| c.method == Method::DELETE)
        .map(|c| c.path.clone())
        .collect();
    deleted.sort();
    deleted.dedup();
    let mut expected: Vec<String> = KINDS
        .iter()
        .map(|kind| {
            let group = match *kind {
                "deployments" => "/apis/apps/v1",
                "networkpolicies" | "ingresses" => "/apis/networking.k8s.io/v1",
                _ => "/api/v1",
            };
            format!("{group}/namespaces/sites/{kind}/{name}")
        })
        .collect();
    expected.sort();
    assert_eq!(deleted, expected);
}

/// A runtime's log record, posted with `token`: the status Ever One answers.
async fn ingest(app: &App, token: &str) -> StatusCode {
    let body = json!({ "entries": [{ "timestamp": ago(1), "level": "info", "source": "runtime",
                                     "message": "hello" }] });
    bearer_call(app, Method::POST, "/v1/logs/ingest", token, Some(body))
        .await
        .0
}

/// A new project of `alice`'s called `name`; returns its id.
async fn new_project(alice: &mut Client, name: &str) -> String {
    let (status, p) = alice
        .call(
            Method::POST,
            "/v1/projects",
            Some(json!({ "name": name, "provider": "fake" })),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{p}");
    p["id"].as_str().unwrap().to_owned()
}

/// [`App::drain_consumers`], but a consumer's failed pass is retried (a few times) instead of
/// failing the test, as the worker retries a failed event: a teardown that meets a passing error
/// (a dropped connection to the stand-in API under load) finishes on the next pass.
async fn drain(app: &App) {
    let pool = &app.assembled.state.pool;
    for consumer in app.jobs.consumers.iter() {
        let mut failures = 0;
        loop {
            wait_for_the_horizon(pool).await;
            match consume_once(pool, consumer.as_ref(), WhenBusy::Wait).await {
                Ok(0) => break,
                Ok(_) => {}
                Err(e) => {
                    failures += 1;
                    assert!(failures < 4, "{} kept failing: {e:#}", consumer.name());
                    eprintln!(
                        "hosting e2e: {} failed a pass ({e:#}); retrying",
                        consumer.name()
                    );
                    tokio::time::sleep(std::time::Duration::from_millis(200)).await;
                }
            }
        }
    }
}

/// A new team of `alice`'s (her active workspace from now on); returns its id.
async fn new_team(alice: &mut Client, name: &str) -> String {
    let (status, team) = alice
        .call(Method::POST, "/v1/teams", Some(json!({ "name": name })))
        .await;
    assert!(status.is_success(), "{status} {team}");
    team["id"].as_str().unwrap().to_owned()
}

/// Deploys a project to its production environment on the cluster and waits for it to settle.
async fn deploy(app: &App, alice: &mut Client, name: &str) -> Value {
    let (status, d) = alice
        .call(
            Method::POST,
            "/v1/deployments",
            Some(json!({ "project": name })),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{d}");
    assert_eq!(d["target"], "ever");
    let id = d["id"].as_str().unwrap().to_owned();
    for _ in 0..super::looks(100) {
        drain(app).await;
        let (_, d) = alice
            .call(Method::GET, &format!("/v1/deployments/{id}"), None)
            .await;
        if matches!(d["status"].as_str(), Some("ready" | "error" | "canceled")) {
            return d;
        }
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    }
    panic!("deployment {id} never settled")
}

/// How many rows of `table` (`sites` or `hosts`) belong to `project`.
async fn rows(app: &App, table: &str, project: &str) -> i64 {
    let sql = match table {
        "sites" => "SELECT count(*) FROM p_hosting.sites WHERE project_id = $1",
        "hosts" => "SELECT count(*) FROM p_hosting.hosts WHERE project_id = $1",
        other => panic!("no count for {other}"),
    };
    sqlx::query_scalar(sql)
        .bind(project)
        .fetch_one(app.inspect())
        .await
        .unwrap()
}

/// A deploy applies the site's five objects (with its log-ingest token, which works); deleting the
/// project removes them, then its row and its host, and revokes the token; while the cluster
/// refuses, the site is marked and kept and the event fails (the consumer retries it), and the next
/// try finishes; the reaper's sweep frees the host of a project that no longer exists while leaving
/// a live project's site alone; deleting a team takes its sites down; and the sweep takes down the
/// site of a workspace marked deleted with no event heard.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn hosting_applies_sites_and_takes_a_deleted_projects_down() {
    // The hosting tests' builds and consumers share the database: one at a time.
    let _one_at_a_time = HOSTING_LOCAL.lock().await;
    let Some((database_url, db_roles)) = database().await else {
        eprintln!("DATABASE_URL not set; skipping");
        return;
    };
    if std::env::var("ONE_E2E_HOSTING_URL_KEY").map_or(true, |k| k.len() < 32) {
        assert!(
            std::env::var_os("CI").is_none(),
            "CI sets ONE_E2E_HOSTING_URL_KEY (32+ chars), so the hosting e2e runs there"
        );
        eprintln!("ONE_E2E_HOSTING_URL_KEY (32+ chars) not set; skipping (`just verify` sets it)");
        return;
    }
    if std::process::Command::new("node")
        .arg("--version")
        .output()
        .is_err()
    {
        eprintln!("node not found; skipping");
        return;
    }
    let kube = FakeKube::default();
    let api = kube.serve().await;
    let scratch = std::env::temp_dir().join(format!("one-hosting-{}", ulid::Ulid::new()));
    std::fs::create_dir_all(&scratch).unwrap();
    let script = scratch.join("build.mjs");
    std::fs::write(&script, BUILD_SCRIPT).unwrap();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://127.0.0.1:{}", listener.local_addr().unwrap().port());
    let config = base_config(
        database_url,
        db_roles,
        &base,
        &json!({
            "storage-fs": { "root": scratch.join("storage").to_string_lossy() },
            "tasks": { "default_runner": "local" },
            "deployments": { "default_target": "ever" },
            "hosting": {
                "api_server": api,
                "namespace": "sites",
                "zone": "ever.test",
                "install_deps": false,
                "build_command": format!("node {}", script.to_string_lossy()),
                "url_key_env": "ONE_E2E_HOSTING_URL_KEY",
            },
        }),
    );
    let slot = slot().await;
    let assembled = assemble(&config).await.expect("assemble");
    let jobs = Jobs::from_host(&assembled.composition.host);
    let router = assembled.router.clone();
    tokio::spawn(async move {
        let _ = axum::serve(listener, router).await;
    });
    let app = App::new(&config, assembled, jobs, slot);
    app.drain_consumers().await;

    let tag = ulid::Ulid::new().to_string().to_lowercase()[20..].to_owned();
    let mut alice = app.sign_in(&unique("hoster")).await;
    new_team(&mut alice, &format!("Hosting {tag}")).await;
    let (gone, kept, stuck) = (
        format!("k8s-gone-{tag}"),
        format!("k8s-kept-{tag}"),
        format!("k8s-stuck-{tag}"),
    );
    let gone_id = new_project(&mut alice, &gone).await;
    let kept_id = new_project(&mut alice, &kept).await;
    let stuck_id = new_project(&mut alice, &stuck).await;

    // A deploy applies the site's five objects; its runtime gets a log-ingest token that works.
    let mut sites = std::collections::BTreeMap::new();
    for name in [&gone, &kept, &stuck] {
        let d = deploy(&app, &mut alice, name).await;
        assert_eq!(d["status"], "ready", "{d}");
        assert_eq!(d["url"], format!("https://{name}.ever.test"));
        let (site, env) = applied(&kube.take());
        assert!(
            env["EVER_LOGS_URL"]
                .as_str()
                .unwrap()
                .ends_with("/v1/logs/ingest"),
            "{env:?}"
        );
        let token = env["EVER_LOGS_TOKEN"].as_str().unwrap().to_owned();
        assert_eq!(ingest(&app, &token).await, StatusCode::ACCEPTED);
        sites.insert(name.clone(), (site, token));
    }

    // Deleting a project takes its site down: the objects, then the row, the host and the token.
    // The deploy recorded its release on the project's `zero-site` resource, so the project holds
    // a live resource and is not deleted until that resource is (spec 022 / H01, Q-H01-9).
    let delete = format!("/v1/projects/{gone}?confirm={gone}");
    let (status, body) = alice.call(Method::DELETE, &delete, None).await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    assert!(
        body.to_string().contains("not-empty: `k8s-gone-")
            && body.to_string().contains("1 resource (1 zero-site)"),
        "{body}"
    );
    let (status, held) = alice
        .call(Method::GET, &format!("/v1/resources?project={gone}"), None)
        .await;
    assert_eq!(status, StatusCode::OK, "{held}");
    for resource in held.as_array().unwrap() {
        let (status, body) = alice
            .call(
                Method::DELETE,
                &format!("/v1/resources/{}", resource["id"].as_str().unwrap()),
                None,
            )
            .await;
        assert_eq!(status, StatusCode::OK, "{body}");
    }
    let (status, body) = alice.call(Method::DELETE, &delete, None).await;
    assert!(status.is_success(), "{status} {body}");
    drain(&app).await;
    removed(&kube.take(), &sites[&gone].0);
    assert_eq!(rows(&app, "sites", &gone_id).await, 0);
    assert_eq!(rows(&app, "hosts", &gone_id).await, 0);
    assert_eq!(
        ingest(&app, &sites[&gone].1).await,
        StatusCode::UNAUTHORIZED
    );

    // While the cluster refuses, the site is marked and kept (an apply that meets the mark writes
    // nothing), its host stays reserved, and the event fails so the consumer retries it.
    let deleted = ever_one_core::Event::new(
        ulid::Ulid::new(),
        0,
        format!("project:{stuck_id}"),
        "project.deleted",
        time::OffsetDateTime::now_utc(),
        json!({ "id": stuck_id, "slug": stuck }),
    );
    kube.fail_deletes.store(true, Ordering::SeqCst);
    let error = app
        .consumer("hosting.removed")
        .handle(&deleted)
        .await
        .unwrap_err();
    assert!(error.to_string().contains("not removed yet"), "{error}");
    let removing: Option<time::OffsetDateTime> = sqlx::query_scalar(
        "SELECT removing_at FROM p_hosting.sites WHERE project_id = $1 AND env = 'production'",
    )
    .bind(&stuck_id)
    .fetch_one(app.inspect())
    .await
    .unwrap();
    assert!(
        removing.is_some(),
        "the site is marked before its objects go"
    );
    assert_eq!(rows(&app, "hosts", &stuck_id).await, 1);
    assert_eq!(
        ingest(&app, &sites[&stuck].1).await,
        StatusCode::ACCEPTED,
        "the token goes with the row, not before"
    );
    kube.take();
    // The retry finishes. The project still exists here, so the 401 is the revoked token's.
    kube.fail_deletes.store(false, Ordering::SeqCst);
    app.consumer("hosting.removed")
        .handle(&deleted)
        .await
        .unwrap();
    removed(&kube.take(), &sites[&stuck].0);
    assert_eq!(rows(&app, "sites", &stuck_id).await, 0);
    assert_eq!(rows(&app, "hosts", &stuck_id).await, 0);
    assert_eq!(
        ingest(&app, &sites[&stuck].1).await,
        StatusCode::UNAUTHORIZED
    );

    // The sweep (in the hourly reaper) frees what the events missed: the host of a project that
    // no longer exists, with no site left to remove. A live project's site is left alone.
    let orphan = format!("prj_gone_{tag}");
    sqlx::query("INSERT INTO p_hosting.hosts (project_id, env, ref_key, host) VALUES ($1, 'production', '', $2)")
        .bind(&orphan)
        .bind(format!("orphan-{tag}.ever.test"))
        .execute(app.inspect())
        .await
        .unwrap();
    {
        let mut conn = app.inspect().acquire().await.unwrap();
        ever_one_db::outbox::enqueue_job(
            &mut conn,
            &ever_one_core::JobSpec::now("hosting.previews_reap", json!({})),
        )
        .await
        .unwrap();
    }
    app.drain_jobs().await;
    assert_eq!(rows(&app, "hosts", &orphan).await, 0);
    assert_eq!(rows(&app, "sites", &kept_id).await, 1);
    assert_eq!(rows(&app, "hosts", &kept_id).await, 1);
    // Only the live project's own objects are checked: on a reused database the sweep may also
    // finish what an earlier, failed run of this test left behind.
    let kept_site = &sites[&kept].0;
    assert!(
        kube.take()
            .iter()
            .all(|c| c.method != Method::DELETE || !c.path.ends_with(&format!("/{kept_site}"))),
        "a live project's objects stay"
    );
    assert_eq!(ingest(&app, &sites[&kept].1).await, StatusCode::ACCEPTED);

    // Deleting a team takes its projects' sites down (`team.deleted`: its projects stay in the
    // registry, the workspace is only marked).
    let team = new_team(&mut alice, &format!("Hosting team {tag}")).await;
    let teamed = format!("k8s-team-{tag}");
    let teamed_id = new_project(&mut alice, &teamed).await;
    assert_eq!(deploy(&app, &mut alice, &teamed).await["status"], "ready");
    let (teamed_site, _) = applied(&kube.take());
    let (status, body) = alice
        .call(Method::DELETE, &format!("/v1/teams/{team}"), None)
        .await;
    assert!(status.is_success(), "{status} {body}");
    drain(&app).await;
    removed(&kube.take(), &teamed_site);
    assert_eq!(rows(&app, "sites", &teamed_id).await, 0);
    assert_eq!(rows(&app, "hosts", &teamed_id).await, 0);

    // A workspace marked deleted with no event heard (a team deleted while hosting was down, an
    // account's personal workspace): the sweep finds its site and takes it down too.
    let marked = new_team(&mut alice, &format!("Hosting marked {tag}")).await;
    let quiet = format!("k8s-quiet-{tag}");
    let quiet_id = new_project(&mut alice, &quiet).await;
    assert_eq!(deploy(&app, &mut alice, &quiet).await["status"], "ready");
    let (quiet_site, _) = applied(&kube.take());
    sqlx::query("UPDATE one_workspaces SET deleted_at = now() WHERE id = $1")
        .bind(&marked)
        .execute(app.inspect())
        .await
        .unwrap();
    {
        let mut conn = app.inspect().acquire().await.unwrap();
        ever_one_db::outbox::enqueue_job(
            &mut conn,
            &ever_one_core::JobSpec::now("hosting.previews_reap", json!({})),
        )
        .await
        .unwrap();
    }
    app.drain_jobs().await;
    removed(&kube.take(), &quiet_site);
    assert_eq!(rows(&app, "sites", &quiet_id).await, 0);
    assert_eq!(rows(&app, "hosts", &quiet_id).await, 0);
    assert_eq!(
        rows(&app, "sites", &kept_id).await,
        1,
        "a live team's site stays"
    );
    let _ = std::fs::remove_dir_all(&scratch);
}
