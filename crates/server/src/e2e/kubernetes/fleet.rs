//! On the fake host: a `GitOps` target with the `fleet-v1` layout proposes spec 021's render of a
//! registered app, the committed Acme Shop fixture byte for byte (A-H07-3's fixture through the
//! adapter), under `ever-one apps render`'s ownership rule.

use std::collections::BTreeMap;

use axum::http::{Method, StatusCode};
use ever_one_deploy_api::workload::{ATTACH_ANNOTATION, SECRET_REFS_ANNOTATION, Workload};
use ever_one_deploy_api::workload_target::{
    IdempotencyKey, Subject, TargetCx, TargetDirectory, TargetError, TargetKind, TargetRow,
    WorkloadTargets,
};
use ever_one_secrets_api::{
    KvLocation, SecretMeta, SecretTarget, SecretValue, SecretsBackend, SecretsBackends,
    SecretsError,
};
use serde_json::json;

use super::super::{Client, app_with, unique};
use super::enterprise_team;

/// The deployment repository the committed `examples/apps/rendered` name.
const EXAMPLE_REPO: &str = "https://git.example.com/acme/deploy.git";

fn repo(path: &str) -> std::path::PathBuf {
    std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../..")
        .join(path)
}

/// The committed render of one environment of Acme Shop (its namespace): path from the
/// repository's root → contents.
fn shop_fixture(ns: &str) -> BTreeMap<String, String> {
    fn walk(root: &std::path::Path, dir: &std::path::Path, out: &mut BTreeMap<String, String>) {
        for entry in std::fs::read_dir(dir).expect("read the fixture").flatten() {
            let path = entry.path();
            if path.is_dir() {
                walk(root, &path, out);
            } else {
                let rel = path
                    .strip_prefix(root)
                    .expect("under the root")
                    .to_string_lossy()
                    .replace('\\', "/");
                let text = std::fs::read_to_string(&path).expect("a fixture file");
                out.insert(rel, text.replace("\r\n", "\n"));
            }
        }
    }
    let root = repo("examples/apps/rendered/acme-shop");
    let mut out = BTreeMap::new();
    walk(&root, &root, &mut out);
    out.retain(|path, _| path.contains(ns));
    out
}

/// A resource named as the app it is, a release onto a `fleet-v1` target: the change request holds
/// exactly the committed Acme Shop render of `dev`; a resource that is no registered app, a preview,
/// a removal and a folder written by hand are each refused by name before anything is written.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[allow(
    clippy::too_many_lines,
    reason = "one scenario: the render proposed, then each refusal"
)]
async fn a_fleet_target_proposes_the_registered_apps_render() {
    let dir = repo("examples/apps").to_string_lossy().into_owned();
    let Some(app) = app_with(
        "http://localhost:8970",
        json!({ "kubernetes": { "allow_private_api_servers": true }, "apps": { "dir": dir, "gitops_repo": EXAMPLE_REPO } }),
    )
    .await
    else {
        return;
    };
    let mut alice = app.sign_in(&unique("fleet")).await;
    let team = enterprise_team(&app, &mut alice).await;
    let ws: ever_one_core::WorkspaceId = team.parse().unwrap();
    let (status, con) = alice
        .call(
            Method::POST,
            "/v1/sources/connections",
            Some(json!({ "host": "fake", "kind": "installation", "installation": "fake-installation" })),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{con}");
    let tag = ulid::Ulid::new().to_string().to_lowercase()[20..].to_owned();
    let fake = ever_one_plugin_vcs_fake::scripted::FakeHost::new();
    let fleet_repo = format!("fleet-{tag}");
    let repo_ref = fake
        .fake()
        .create_with("fake-org", &fleet_repo, &[("README.md", "# fleet\n")])
        .expect("a fresh repository");
    let row = attach(&mut alice, &con["id"], &fleet_repo).await;

    let (status, project) = alice
        .call(
            Method::POST,
            "/v1/projects",
            Some(json!({ "name": format!("shop-{tag}"), "kind": "app" })),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{project}");
    let slug = project["slug"].as_str().unwrap().to_owned();
    let shop = resource(&mut alice, ws, &slug, "acme-shop").await;
    let stranger = resource(&mut alice, ws, &slug, "not-an-app").await;

    let adapter = app
        .assembled
        .composition
        .host
        .resources()
        .get::<WorkloadTargets>()
        .and_then(|t| t.get(TargetKind::Gitops))
        .expect("the gitops adapter is registered");
    // The release's workload: spec 021's render takes nothing from it.
    let workload: Workload = serde_json::from_value(json!({ "processes": [{
        "name": "server", "replicas": 1,
        "image": { "registry": "ghcr.io", "repository": "acme/shop",
                   "digest": format!("sha256:{}", "a".repeat(64)) } }] }))
    .unwrap();
    let propose = |row: TargetRow, subject: Subject, key: &'static str| {
        let (adapter, workload) = (adapter.clone(), workload.clone());
        async move {
            let observed = adapter.observe(&TargetCx::new(), &row, &subject).await?;
            let plan = adapter
                .plan(&TargetCx::new(), &row, &workload, &observed)
                .await?;
            adapter
                .apply(&TargetCx::new(), &row, &plan, IdempotencyKey::derived(key))
                .await
        }
    };

    // ── the render, proposed: the change request is the committed fixture, file for file ──
    let applied = propose(row.clone(), shop.clone(), "fleet:1").await.unwrap();
    assert!(!applied.replayed, "{applied:?}");
    let requests = fake.fake().change_requests(&repo_ref);
    assert_eq!(requests.len(), 1, "one change request");
    let on_branch = fake.fake().files_at(&repo_ref, &requests[0].head_ref);
    let proposed: BTreeMap<String, String> = on_branch
        .iter()
        .filter(|(path, _)| path.as_str() != "README.md")
        .map(|(path, text)| (path.clone(), text.clone()))
        .collect();
    let fixture = shop_fixture("acme-shop-dev");
    assert_eq!(
        proposed.keys().collect::<Vec<_>>(),
        fixture.keys().collect::<Vec<_>>(),
        "the proposal's files are the fixture's"
    );
    for (path, text) in &fixture {
        assert_eq!(
            &proposed[path], text,
            "{path} is the fixture's, byte for byte"
        );
    }
    assert_eq!(
        fake.fake().files_at(&repo_ref, "main").len(),
        1,
        "main is untouched until the merge"
    );

    // ── merged, the same release again opens nothing ──
    fake.fake()
        .merge_change_request(&repo_ref, requests[0].number)
        .unwrap();
    propose(row.clone(), shop.clone(), "fleet:2").await.unwrap();
    assert_eq!(
        fake.fake().change_requests(&repo_ref).len(),
        1,
        "the render on main already: no change request"
    );

    // ── refusals, each before anything is written ──
    refused(
        propose(row.clone(), stranger.clone(), "fleet:3").await,
        "`not-an-app` is no registered app",
    );
    let preview = shop.clone().with_instance("pr-7");
    refused(
        propose(row.clone(), preview, "fleet:4").await,
        "never a preview",
    );
    // Spec 035 / H14: a workload an operator runs is refused at plan on the fleet, whose databases
    // join its shared cluster, never proposed as the app's render in its place.
    let refs = json!({ "password": { "name": "DB_ACME_SHOP_APP_PASSWORD" } }).to_string();
    let operator: Workload = serde_json::from_value(json!({ "cluster_objects": [
        { "apiVersion": "postgresql.cnpg.io/v1", "kind": "Cluster",
          "metadata": { "name": "acme-shop" }, "spec": { "instances": 1 } },
        { "apiVersion": "v1", "kind": "Secret",
          "metadata": { "name": "acme-shop-app",
                        "annotations": { SECRET_REFS_ANNOTATION: refs } } }] }))
    .unwrap();
    let observed = adapter
        .observe(&TargetCx::new(), &row, &shop)
        .await
        .unwrap();
    let Err(TargetError::Invalid(why)) = adapter
        .plan(&TargetCx::new(), &row, &operator, &observed)
        .await
    else {
        panic!("an operator's workload is refused on a `fleet-v1` target");
    };
    assert!(
        why.starts_with("operator_on_fleet:") && why.contains("mode: attach"),
        "{why}"
    );
    refused(
        adapter
            .destroy(
                &TargetCx::new(),
                &row,
                &shop,
                IdempotencyKey::derived("fleet:5"),
            )
            .await,
        "never proposes a removal",
    );
    assert_eq!(fake.fake().change_requests(&repo_ref).len(), 1);

    // A repository where the fleet keeps `acme-shop-dev` by hand: refused, as the command refuses.
    let kept = format!("kept-{tag}");
    let kept_ref = fake
        .fake()
        .create_with(
            "fake-org",
            &kept,
            &[(
                "apps/acme-shop-dev/kustomization.yaml",
                "apiVersion: kustomize.config.k8s.io/v1beta1\nkind: Kustomization\nresources:\n  - deployment.yaml\n",
            )],
        )
        .expect("a fresh repository");
    let kept_row = attach(&mut alice, &con["id"], &kept).await;
    refused(
        propose(kept_row, shop.clone(), "fleet:6").await,
        "apps/acme-shop-dev: exists",
    );
    assert_eq!(
        fake.fake().change_requests(&kept_ref),
        [] as [ever_one_vcs_api::PullRequestInfo; 0]
    );
}

/// Production is pinned by digest (spec 021): a release onto a `fleet-v1` target keeps the digest
/// the repository has, whatever the release's workload runs, and takes the Image Updater's
/// annotations off an Application that still has them; a repository that pins none is refused.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_production_release_keeps_the_digest_the_fleet_pins() {
    let dir = repo("examples/apps").to_string_lossy().into_owned();
    let Some(app) = app_with(
        "http://localhost:8970",
        json!({ "kubernetes": { "allow_private_api_servers": true }, "apps": { "dir": dir, "gitops_repo": EXAMPLE_REPO } }),
    )
    .await
    else {
        return;
    };
    let mut alice = app.sign_in(&unique("fleetpin")).await;
    let team = enterprise_team(&app, &mut alice).await;
    let ws: ever_one_core::WorkspaceId = team.parse().unwrap();
    let con = json!(connection(&mut alice).await);
    let slug = project(&mut alice).await;
    let shop = resource_in(&mut alice, ws, &slug, "production", "acme-shop").await;
    let tag = ulid::Ulid::new().to_string().to_lowercase()[20..].to_owned();
    let fake = ever_one_plugin_vcs_fake::scripted::FakeHost::new();

    // The production folder as it runs: its own digest, and an Application rendered before
    // production was pinned.
    let (deploy, application) = (
        "apps/acme-shop-prod/deploy-server.json",
        "argocd/applications/acme-shop-prod.json",
    );
    let fixture = shop_fixture("acme-shop-prod");
    let mut running = fixture.clone();
    let pinned = fixture[deploy].replace(
        ever_one_plugin_apps::pins::EXAMPLE_DIGEST,
        &format!("sha256:{}", "b".repeat(64)),
    );
    assert_ne!(pinned, fixture[deploy]);
    running.insert(deploy.into(), pinned.clone());
    running.insert(
        application.into(),
        fixture[application].replace(
            "\"metadata\": {",
            "\"metadata\": {\n    \"annotations\": { \"argocd-image-updater.argoproj.io/image-list\": \"a=b\" },",
        ),
    );
    assert_ne!(running[application], fixture[application]);
    let files: Vec<(&str, &str)> = running
        .iter()
        .map(|(path, text)| (path.as_str(), text.as_str()))
        .collect();
    let (kept, bare) = (format!("pinned-{tag}"), format!("unpinned-{tag}"));
    let kept_ref = fake
        .fake()
        .create_with("fake-org", &kept, &files)
        .expect("a fresh repository");
    let bare_ref = fake
        .fake()
        .create_with("fake-org", &bare, &[("README.md", "# fleet\n")])
        .expect("a fresh repository");
    let kept_row = attach(&mut alice, &con, &kept).await;
    let bare_row = attach(&mut alice, &con, &bare).await;

    let adapter = app
        .assembled
        .composition
        .host
        .resources()
        .get::<WorkloadTargets>()
        .and_then(|t| t.get(TargetKind::Gitops))
        .expect("the gitops adapter is registered");
    let workload: Workload = serde_json::from_value(json!({ "processes": [{
        "name": "server", "replicas": 1,
        "image": { "registry": "ghcr.io", "repository": "ever-co/shop-server",
                   "digest": format!("sha256:{}", "a".repeat(64)) } }] }))
    .unwrap();
    let cx = TargetCx::new();

    let observed = adapter.observe(&cx, &bare_row, &shop).await.unwrap();
    refused(
        adapter.plan(&cx, &bare_row, &workload, &observed).await,
        "production images are pinned by digest",
    );
    assert_eq!(
        fake.fake().change_requests(&bare_ref),
        [] as [ever_one_vcs_api::PullRequestInfo; 0]
    );

    let observed = adapter.observe(&cx, &kept_row, &shop).await.unwrap();
    let plan = adapter
        .plan(&cx, &kept_row, &workload, &observed)
        .await
        .unwrap();
    adapter
        .apply(&cx, &kept_row, &plan, IdempotencyKey::derived("fleetpin:1"))
        .await
        .unwrap();
    let requests = fake.fake().change_requests(&kept_ref);
    assert_eq!(requests.len(), 1, "one change request");
    let proposed = fake.fake().files_at(&kept_ref, &requests[0].head_ref);
    assert_eq!(proposed[deploy], pinned, "the digest is kept");
    assert_eq!(
        proposed[application], fixture[application],
        "no updater annotation"
    );
    let changed: Vec<&String> = proposed
        .iter()
        .filter(|(path, text)| running.get(*path) != Some(*text))
        .map(|(path, _)| path)
        .collect();
    assert_eq!(changed, [application], "nothing else changes");
}

/// Spec 035 / H14 (A-H14-3) on the fake host: a database attached into the fleet's shared cluster
/// is refused at plan while the installation has no `openbao` backend, or one in another KV mount
/// than the target's store reads; with it, the change request is the database's `Database` file and
/// its login's `ExternalSecret`, the plan and the description naming the roles `cluster-pg.yaml`
/// lacks as the hand step; once merged and the roles added by hand, nothing more. A database name
/// the folder declares is never taken over.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[allow(
    clippy::too_many_lines,
    reason = "one scenario: refused, proposed with the hand step, merged, roles added"
)]
async fn an_attached_database_is_its_files_and_the_roles_its_hand_step() {
    let Some(app) = app_with(
        "http://localhost:8970",
        json!({ "kubernetes": { "allow_private_api_servers": true } }),
    )
    .await
    else {
        return;
    };
    let mut alice = app.sign_in(&unique("fleetdb")).await;
    let team = enterprise_team(&app, &mut alice).await;
    let ws: ever_one_core::WorkspaceId = team.parse().unwrap();
    let (status, con) = alice
        .call(
            Method::POST,
            "/v1/sources/connections",
            Some(json!({ "host": "fake", "kind": "installation", "installation": "fake-installation" })),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{con}");
    let tag = ulid::Ulid::new().to_string().to_lowercase()[20..].to_owned();
    let cluster = |roles: &str| {
        format!(
            "apiVersion: postgresql.cnpg.io/v1\nkind: Cluster\nmetadata:\n  name: pg\n  namespace: databases\nspec:\n  instances: 3\n  bootstrap:\n    initdb:\n      database: gauzy\n      owner: gauzy\n  managed:\n    roles:{roles}\n"
        )
    };
    let fake = ever_one_plugin_vcs_fake::scripted::FakeHost::new();
    let fleet_repo = format!("fleetdb-{tag}");
    let repo_ref = fake
        .fake()
        .create_with(
            "fake-org",
            &fleet_repo,
            &[
                ("apps/databases/cluster-pg.yaml", cluster(" []").as_str()),
                (
                    "apps/databases/database-teams.yaml",
                    "apiVersion: postgresql.cnpg.io/v1\nkind: Database\nmetadata:\n  name: teams\n  namespace: databases\nspec:\n  name: teams\n  owner: teams\n  cluster:\n    name: pg\n",
                ),
            ],
        )
        .expect("a fresh repository");
    let row = attach(&mut alice, &con["id"], &fleet_repo).await;
    let (status, project) = alice
        .call(
            Method::POST,
            "/v1/projects",
            Some(json!({ "name": format!("paydb-{tag}"), "kind": "app" })),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{project}");
    let shop = resource(&mut alice, ws, project["slug"].as_str().unwrap(), "shop-db").await;

    let adapter = app
        .assembled
        .composition
        .host
        .resources()
        .get::<WorkloadTargets>()
        .and_then(|t| t.get(TargetKind::Gitops))
        .expect("the gitops adapter is registered");
    // What `Postgres` renders for `shop-db` attached into `pg`: its login's password Secret by
    // reference to the `openbao` backend, the roles to add, and a retained `Database`, each naming
    // the cluster.
    let address = format!("{ws}/db_prj.production.shop-db/_/SHOP_APP_A");
    let attached = |database: &str| -> Workload {
        let refs = json!({ "password": { "name": "DB_SHOP_DB_SHOP_APP_A", "pinned": [{ "secret": {
            "backend": "openbao", "address": address } }] } })
        .to_string();
        let mut objects = vec![
            json!({ "apiVersion": "v1", "kind": "Secret",
                    "metadata": { "name": "shop-db-app", "annotations": { SECRET_REFS_ANNOTATION: refs } },
                    "type": "kubernetes.io/basic-auth", "stringData": { "username": "shop_app_a" } }),
            json!({ "apiVersion": "postgresql.cnpg.io/v1", "kind": "Cluster",
                    "metadata": { "name": "pg" }, "spec": { "managed": { "roles": [
                { "name": "shop_app", "ensure": "present", "login": false },
                { "name": "shop_app_a", "ensure": "present", "login": true, "inRoles": ["shop_app"],
                  "connectionLimit": 20, "passwordSecret": { "name": "shop-db-app" } },
                { "name": "shop_app_b", "ensure": "present", "login": false,
                  "inRoles": ["shop_app"], "connectionLimit": 20 } ] } } }),
            json!({ "apiVersion": "postgresql.cnpg.io/v1", "kind": "Database",
                    "metadata": { "name": "shop-db-shop" },
                    "spec": { "name": database, "owner": "shop_app", "cluster": { "name": "pg" },
                              "ensure": "present", "databaseReclaimPolicy": "retain" } }),
        ];
        for object in &mut objects {
            object["metadata"]["annotations"][ATTACH_ANNOTATION] = json!("pg");
        }
        Workload {
            cluster_objects: objects,
            ..Workload::default()
        }
    };
    let plan = |row: TargetRow, workload: Workload| {
        let (adapter, subject) = (adapter.clone(), shop.clone());
        async move {
            let observed = adapter.observe(&TargetCx::new(), &row, &subject).await?;
            adapter
                .plan(&TargetCx::new(), &row, &workload, &observed)
                .await
        }
    };
    let propose = |workload: Workload, key: &'static str| {
        let (adapter, row) = (adapter.clone(), row.clone());
        let planned = plan(row.clone(), workload);
        async move {
            adapter
                .apply(
                    &TargetCx::new(),
                    &row,
                    &planned.await?,
                    IdempotencyKey::derived(key),
                )
                .await
        }
    };

    // ── no `openbao` backend here: refused at plan, naming the fix ──
    refused(
        plan(row.clone(), attached("shop")).await,
        "attach_secret_store: this installation has no `openbao` secrets backend",
    );
    // The installation's `openbao` backend, keeping its values in the mount `kv` (the app's
    // `ever` underneath).
    let backends = app
        .assembled
        .composition
        .host
        .resources()
        .get::<SecretsBackends>()
        .unwrap();
    let ever = backends.get("ever").unwrap();
    backends
        .register(std::sync::Arc::new(FleetBao(ever)))
        .unwrap();
    // A target whose store reads another mount: refused.
    let (status, other) = alice
        .call(
            Method::POST,
            "/v1/kubernetes/gitops",
            Some(
                json!({ "name": format!("{fleet_repo}-b"), "connection": con["id"], "host": "fake",
                         "repository": format!("fake-org/{fleet_repo}"), "layout": "fleet-v1",
                         "controller": "argocd", "external_store_mount": "secret" }),
            ),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{other}");
    // The directory's row, with the settings the attach stored (the store's mount among them).
    let other = app
        .assembled
        .composition
        .host
        .resources()
        .get::<TargetDirectory>()
        .unwrap()
        .resolve(other["id"].as_str().unwrap())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(other.config["external_store_mount"], "secret");
    assert_eq!(other.config["external_store"], "openbao");
    refused(
        plan(other, attached("shop")).await,
        "keeps its values in the KV mount `kv`, and the store reads `secret`",
    );

    // ── another app's database is never taken over ──
    for (database, file) in [
        ("gauzy", "cluster-pg.yaml"),
        ("teams", "database-teams.yaml"),
    ] {
        refused(
            plan(row.clone(), attached(database)).await,
            &format!("`apps/databases/{file}` already declares `{database}`"),
        );
    }

    // ── the roles are the hand step the plan and the change request name ──
    let planned = plan(row.clone(), attached("shop")).await.unwrap();
    let step = planned
        .warnings
        .iter()
        .find(|w| w.starts_with("attach_roles_to_add:"))
        .expect("the hand step");
    for part in [
        "`apps/databases/cluster-pg.yaml`",
        "name: shop_app_a",
        "manual sync",
    ] {
        assert!(step.contains(part), "{part}: {step}");
    }
    let applied = propose(attached("shop"), "fleetdb:1").await.unwrap();
    assert!(!applied.replayed, "{applied:?}");
    let requests = fake.fake().change_requests(&repo_ref);
    assert_eq!(requests.len(), 1, "one change request");
    let body = fake
        .fake()
        .change_request_body(&repo_ref, requests[0].number)
        .unwrap_or_default();
    assert!(body.contains("attach_roles_to_add:"), "{body}");
    let main = fake.fake().files_at(&repo_ref, "main");
    let on_branch = fake.fake().files_at(&repo_ref, &requests[0].head_ref);
    let changed: Vec<&String> = on_branch
        .iter()
        .filter(|(path, text)| main.get(*path) != Some(*text))
        .map(|(path, _)| path)
        .collect();
    assert_eq!(
        changed,
        [
            "apps/databases/database-shop-db-shop.yaml",
            "apps/databases/externalsecret-shop-db-app.yaml"
        ]
    );
    assert_eq!(on_branch.len(), main.len() + 2, "nothing else is touched");
    let external = &on_branch["apps/databases/externalsecret-shop-db-app.yaml"];
    for part in [
        &format!("key: ever-one/{address}\n"),
        "property: value\n",
        "name: openbao\n",
        "username: shop_app_a\n",
        "cnpg.io/reload: 'true'\n",
    ] {
        assert!(external.contains(part), "{part}: {external}");
    }

    // ── merged, and the roles added by hand: nothing more, no hand step ──
    fake.fake()
        .merge_change_request(&repo_ref, requests[0].number)
        .unwrap();
    let roles = "\n    - name: shop_app\n      ensure: present\n      login: false\n    - name: shop_app_a\n      ensure: present\n      login: true\n      inRoles: [shop_app]\n      connectionLimit: 20\n      passwordSecret:\n        name: shop-db-app\n    - name: shop_app_b\n      ensure: present\n      login: false\n      inRoles: [shop_app]\n      connectionLimit: 20";
    fake.fake()
        .commit_to(
            &repo_ref,
            "main",
            &BTreeMap::from([(
                "apps/databases/cluster-pg.yaml".to_owned(),
                Some(cluster(roles)),
            )]),
            "the roles, by hand",
        )
        .unwrap();
    let planned = plan(row.clone(), attached("shop")).await.unwrap();
    assert!(
        planned
            .warnings
            .iter()
            .all(|w| !w.starts_with("attach_roles_to_add:")),
        "{:?}",
        planned.warnings
    );
    propose(attached("shop"), "fleetdb:2").await.unwrap();
    assert_eq!(fake.fake().change_requests(&repo_ref).len(), 1);
}

/// The installation's `openbao` backend as the fleet's store reads it (the app's `ever`
/// underneath): its values in the KV mount `kv`, under `ever-one`.
struct FleetBao(std::sync::Arc<dyn SecretsBackend>);

#[async_trait::async_trait]
impl SecretsBackend for FleetBao {
    fn id(&self) -> &'static str {
        "openbao"
    }

    fn readable(&self) -> bool {
        true
    }

    fn addresses_slots(&self) -> bool {
        true
    }

    fn kv_location(&self) -> Option<KvLocation> {
        Some(KvLocation {
            mount: "kv".into(),
            prefix: "ever-one".into(),
        })
    }

    async fn list(
        &self,
        target: &SecretTarget,
        environment: Option<&str>,
    ) -> Result<Vec<SecretMeta>, SecretsError> {
        self.0.list(target, environment).await
    }

    async fn set(
        &self,
        target: &SecretTarget,
        environment: &str,
        name: &str,
        value: &SecretValue,
    ) -> Result<(), SecretsError> {
        self.0.set(target, environment, name, value).await
    }

    async fn delete(
        &self,
        target: &SecretTarget,
        environment: &str,
        name: &str,
    ) -> Result<bool, SecretsError> {
        self.0.delete(target, environment, name).await
    }

    async fn resolve(
        &self,
        target: &SecretTarget,
        environment: &str,
        names: &[String],
    ) -> Result<BTreeMap<String, SecretValue>, SecretsError> {
        self.0.resolve(target, environment, names).await
    }
}

/// A `fleet-v1` `GitOps` target on the fake repository `fake-org/<name>`.
async fn attach(alice: &mut Client, connection: &serde_json::Value, name: &str) -> TargetRow {
    let body = json!({ "name": name, "connection": connection, "host": "fake",
                       "repository": format!("fake-org/{name}"), "layout": "fleet-v1",
                       "controller": "argocd" });
    let (status, target) = alice
        .call(Method::POST, "/v1/kubernetes/gitops", Some(body))
        .await;
    assert_eq!(status, StatusCode::CREATED, "{target}");
    assert_eq!(target["layout"], "fleet-v1");
    TargetRow::new(target["id"].as_str().unwrap(), TargetKind::Gitops, name)
}

/// An `app` resource named `name` in the project's `development` environment.
async fn resource(
    alice: &mut Client,
    ws: ever_one_core::WorkspaceId,
    project: &str,
    name: &str,
) -> Subject {
    resource_in(alice, ws, project, "development", name).await
}

/// An `app` resource named `name` in an environment of the project.
async fn resource_in(
    alice: &mut Client,
    ws: ever_one_core::WorkspaceId,
    project: &str,
    environment: &str,
    name: &str,
) -> Subject {
    let body = json!({ "project": project, "environment": environment, "kind": "app",
                       "name": name, "spec": { "image": "ghcr.io/ever-co/shop:dev" } });
    let (status, made) = alice.call(Method::POST, "/v1/resources", Some(body)).await;
    assert_eq!(status, StatusCode::CREATED, "{made}");
    Subject::new(
        ws,
        made["project_id"].as_str().unwrap(),
        made["environment_id"].as_str().unwrap(),
        made["id"].as_str().unwrap(),
    )
}

/// `result` is refused before anything is written, saying `says`.
fn refused<T: std::fmt::Debug>(result: Result<T, TargetError>, says: &str) {
    match result {
        Err(TargetError::Invalid(why)) => assert!(why.contains(says), "{why}"),
        other => panic!("refused with `{says}`: {other:?}"),
    }
}

/// Decision 30: staff with the `compute` scope attach the fleet target at platform scope through
/// their own workspace's connection; it is offered like any platform target, yet a workspace it is
/// offered to may place onto it only through staff with `admin:apps`; it never merges its own
/// change requests; and a release onto it writes through the attaching workspace's connection,
/// whatever workspace the resource is in.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[allow(
    clippy::too_many_lines,
    reason = "one scenario: attach, see, offer, place, propose"
)]
async fn the_fleet_target_is_the_platforms_and_takes_placements_from_admin_apps_staff_only() {
    let dir = repo("examples/apps").to_string_lossy().into_owned();
    let Some(app) = app_with(
        "http://localhost:8970",
        json!({ "kubernetes": { "allow_private_api_servers": true }, "apps": { "dir": dir, "gitops_repo": EXAMPLE_REPO } }),
    )
    .await
    else {
        return;
    };
    let mut sam = super::super::targets::staff(&app).await;
    let (_, me) = sam.call(Method::GET, "/v1/auth/me", None).await;
    let ws_sam = me["workspace"]["id"].as_str().unwrap().to_owned();
    let sam_account = me["account"]["id"].as_str().unwrap().to_owned();
    let mut alice = app.sign_in(&unique("fleetp")).await;
    let team = enterprise_team(&app, &mut alice).await;
    let ws_alice: ever_one_core::WorkspaceId = team.parse().unwrap();
    let con_sam = connection(&mut sam).await;
    let con_alice = connection(&mut alice).await;
    let tag = ulid::Ulid::new().to_string().to_lowercase()[20..].to_owned();
    let fake = ever_one_plugin_vcs_fake::scripted::FakeHost::new();
    let name = format!("fleet-{tag}");
    let repo_ref = fake
        .fake()
        .create_with("fake-org", &name, &[("README.md", "# fleet\n")])
        .expect("a fresh repository");
    let fleet = |connection: &str, auto_merge: bool| {
        json!({ "name": name, "connection": connection, "host": "fake",
                "repository": format!("fake-org/{name}"), "layout": "fleet-v1",
                "controller": "argocd", "scope": "platform", "auto_merge": auto_merge })
    };

    // ── platform scope is staff's; the fleet never merges its own change requests ──
    let (status, refused) = alice
        .call(
            Method::POST,
            "/v1/kubernetes/gitops",
            Some(fleet(&con_alice, false)),
        )
        .await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{refused}");
    let (status, refused) = sam
        .call(
            Method::POST,
            "/v1/kubernetes/gitops",
            Some(fleet(&con_sam, true)),
        )
        .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{refused}");
    assert!(
        refused.to_string().contains("auto-merge-refused"),
        "{refused}"
    );
    let (status, target) = sam
        .call(
            Method::POST,
            "/v1/kubernetes/gitops",
            Some(fleet(&con_sam, false)),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{target}");
    assert_eq!(target["scope"], "platform");
    let id = target["id"].as_str().unwrap().to_owned();
    let path = format!("/v1/kubernetes/gitops/{id}");
    let (status, refused) = sam
        .call(Method::PATCH, &path, Some(json!({ "auto_merge": true })))
        .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{refused}");
    assert!(
        refused.to_string().contains("auto-merge-refused"),
        "{refused}"
    );

    // Staff list the platform's targets; a workspace sees none of them as its own.
    let (status, listed) = sam
        .call(Method::GET, "/v1/kubernetes/gitops?scope=platform", None)
        .await;
    assert_eq!(status, StatusCode::OK, "{listed}");
    assert!(
        listed["targets"]
            .as_array()
            .unwrap()
            .iter()
            .any(|t| t["id"] == id.as_str()),
        "{listed}"
    );
    let (_, own) = alice.call(Method::GET, "/v1/kubernetes/gitops", None).await;
    assert!(
        own["targets"]
            .as_array()
            .unwrap()
            .iter()
            .all(|t| t["id"] != id.as_str()),
        "{own}"
    );
    let (status, _) = alice.call(Method::GET, &path, None).await;
    assert_eq!(
        status,
        StatusCode::NOT_FOUND,
        "another's target does not exist"
    );
    let (status, _) = alice
        .call(Method::GET, "/v1/kubernetes/gitops?scope=platform", None)
        .await;
    assert_eq!(
        status,
        StatusCode::NOT_FOUND,
        "nor does the platform's list"
    );

    // ── offered to both workspaces; placement still needs `admin:apps` staff ──
    let offers = format!("/v1/compute/targets/{id}/offers");
    for ws in [ws_alice.to_string(), ws_sam.clone()] {
        let (status, offered) = sam
            .call(Method::POST, &offers, Some(json!({ "workspace": ws })))
            .await;
        assert_eq!(status, StatusCode::OK, "{offered}");
    }
    let alice_project = project(&mut alice).await;
    let (status, refused) = place(&mut alice, &alice_project, &id).await;
    assert_eq!(
        status,
        StatusCode::BAD_REQUEST,
        "an offer is not enough: {refused}"
    );
    assert!(refused.to_string().contains("admin:apps"), "{refused}");
    let sam_project = project(&mut sam).await;
    let (status, refused) = place(&mut sam, &sam_project, &id).await;
    assert_eq!(
        status,
        StatusCode::BAD_REQUEST,
        "`compute` staff without `admin:apps`: {refused}"
    );
    sqlx::query(
        "UPDATE p_admin.staff SET scopes = array_append(scopes, 'admin:apps') WHERE account_id = $1",
    )
    .bind(&sam_account)
    .execute(app.inspect())
    .await
    .unwrap();
    let (status, placed) = place(&mut sam, &sam_project, &id).await;
    assert_eq!(status, StatusCode::CREATED, "{placed}");
    assert_eq!(placed["placement"]["target"], id.as_str());

    // ── spec 035 / H14 (A-H14-3): `attach` joins the fleet's shared `pg` ──────
    // From the staff workspace that attached the target, onto it, into `pg`: placed. Into
    // another cluster, onto another target, or from a workspace without `admin:apps` staff:
    // refused with the reason. (Another workspace of staff's: the unit matrix.)
    let attach = |cluster: &str| json!({ "engine": "postgres", "mode": "attach", "attach_cluster": cluster });
    let (status, db) = database(&mut sam, &sam_project, "shop-db", attach("pg"), &id).await;
    assert_eq!(status, StatusCode::CREATED, "{db}");
    assert_eq!(db["placement"]["target"], id.as_str());
    let (status, refused) = database(&mut sam, &sam_project, "apps-db", attach("apps"), &id).await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{refused}");
    assert!(
        refused.to_string().contains("attach_refused")
            && refused.to_string().contains("not `apps`"),
        "{refused}"
    );
    let (status, own) = sam
        .call(
            Method::POST,
            "/v1/compute/targets",
            Some(json!({ "kind": "fake", "name": format!("own-{tag}"), "config": {} })),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{own}");
    let (status, refused) = database(
        &mut sam,
        &sam_project,
        "own-db",
        attach("pg"),
        own["id"].as_str().unwrap(),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{refused}");
    assert!(
        refused.to_string().contains("attach_refused")
            && refused.to_string().contains("fleet target"),
        "{refused}"
    );
    let (status, refused) =
        database(&mut alice, &alice_project, "shop-db", attach("pg"), &id).await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{refused}");
    assert!(refused.to_string().contains("admin:apps"), "{refused}");

    // ── a release writes through the attaching workspace's connection ──
    // Alice's `acme-shop`, in a workspace that holds no connection of Sam's, proposed through the
    // adapter: the change request is opened with the connection of Sam's workspace.
    let subject = resource(&mut alice, ws_alice, &alice_project, "acme-shop").await;
    let adapter = app
        .assembled
        .composition
        .host
        .resources()
        .get::<WorkloadTargets>()
        .and_then(|t| t.get(TargetKind::Gitops))
        .expect("the gitops adapter is registered");
    let row = TargetRow::new(&id, TargetKind::Gitops, &name);
    let workload: Workload = serde_json::from_value(json!({ "processes": [{
        "name": "server", "replicas": 1,
        "image": { "registry": "ghcr.io", "repository": "acme/shop",
                   "digest": format!("sha256:{}", "a".repeat(64)) } }] }))
    .unwrap();
    let cx = TargetCx::new();
    let observed = adapter.observe(&cx, &row, &subject).await.unwrap();
    let plan = adapter.plan(&cx, &row, &workload, &observed).await.unwrap();
    adapter
        .apply(
            &cx,
            &row,
            &plan,
            IdempotencyKey::derived("platform-fleet:1"),
        )
        .await
        .unwrap();
    let requests = fake.fake().change_requests(&repo_ref);
    assert_eq!(requests.len(), 1, "{requests:?}");
    assert_eq!(
        requests[0].state, "open",
        "a person merges it: {requests:?}"
    );
}

/// A repository connection to the fake host in the client's workspace: its id.
async fn connection(client: &mut Client) -> String {
    let body =
        json!({ "host": "fake", "kind": "installation", "installation": "fake-installation" });
    let (status, con) = client
        .call(Method::POST, "/v1/sources/connections", Some(body))
        .await;
    assert_eq!(status, StatusCode::CREATED, "{con}");
    con["id"].as_str().unwrap().to_owned()
}

/// A fresh `app` project in the client's workspace: its slug.
async fn project(client: &mut Client) -> String {
    let tag = ulid::Ulid::new().to_string().to_lowercase()[20..].to_owned();
    let (status, project) = client
        .call(
            Method::POST,
            "/v1/projects",
            Some(json!({ "name": format!("shop-{tag}"), "kind": "app" })),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{project}");
    project["slug"].as_str().unwrap().to_owned()
}

/// Creates the database `name` of `spec` in the project's `production` environment, placed on
/// `target`.
async fn database(
    client: &mut Client,
    project: &str,
    name: &str,
    spec: serde_json::Value,
    target: &str,
) -> (StatusCode, serde_json::Value) {
    let body = json!({ "project": project, "environment": "production", "kind": "database",
                       "name": name, "spec": spec, "placement": { "target": target } });
    client.call(Method::POST, "/v1/resources", Some(body)).await
}

/// Creates `acme-shop` in the project's `development` environment, placed on `target`.
async fn place(
    client: &mut Client,
    project: &str,
    target: &str,
) -> (StatusCode, serde_json::Value) {
    let body = json!({ "project": project, "environment": "development", "kind": "app",
                       "name": "acme-shop", "spec": { "image": "ghcr.io/ever-co/shop:dev" },
                       "placement": { "target": target } });
    client.call(Method::POST, "/v1/resources", Some(body)).await
}
