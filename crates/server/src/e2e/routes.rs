//! A-H02-10 (spec 023 decision 10a): a request handler never acts on a target — it writes desired
//! state, or starts or signals a program, and the program's steps call the target. Every route the
//! sources declare (each plugin's and the core's `.route(...)`, at its plugin mount and at the
//! root) and every registered action is called as a signed-in owner of a team, and the fake deploy
//! target counts what it is asked to do in that team. A known-good control route that calls the
//! target directly is caught.
//!
//! **Scope.** Each route is called once with an empty body (a parameter that names a project is
//! the team's real project), so a handler that acts on a target before it reads its input, or on
//! any input, is caught. The routes that act on a target from the request on valid input today are
//! listed with the spec that moves them onto programs (decision 17); one of them is driven with a
//! valid body to prove the count sees a real route. The targets are `deploy-fake`'s: the deploy
//! target (a deploy, a repoint) and spec 024's workload fake (an apply, a destroy). Reading a
//! target is not acting on it: the plan dry run (`POST /v1/resources/{id}/plan`) observes and
//! plans from the request, and a rollout's applies happen in its program's steps.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use axum::http::{Method, StatusCode};
use serde_json::{Value, json};

use super::{App, Client, app, unique};

/// Routes that may act on a target from the request, by design: the read-only paths of decision
/// 10a. None of them reaches the deploy target today.
const READ_ONLY: &[(&str, &str)] = &[];

/// Routes that act on a target from the request today, each until the spec that moves it onto a
/// program (decision 17). One not here that does fails the check.
const LEGACY: &[(&str, &str, &str)] = &[
    ("POST", "/v1/deployments", "H10"),
    ("POST", "/v1/deployments/x0/promote", "H10"),
    ("POST", "/v1/deployments/rollback", "H10"),
    ("POST", "/v1/deployments/x0/cancel", "H10"),
];

/// Routes not called: they end the caller's own account or session, which no target is behind.
const NOT_CALLED: &[(&str, &str)] = &[
    ("DELETE", "/v1/account"),
    ("POST", "/v1/account/delete"),
    ("POST", "/v1/auth/sign-out"),
    ("POST", "/v1/auth/signout"),
    ("DELETE", "/v1/teams/current"),
];

/// One declared route: where it is mounted, its path as written, and its methods.
#[derive(Debug, Clone)]
struct Declared {
    mount: String,
    path: String,
    methods: Vec<Method>,
}

/// The `.route("path", get(…).post(…))` declarations of one source file.
fn scan(text: &str, mount: &str, out: &mut Vec<Declared>) {
    let mut rest = text;
    while let Some(at) = rest.find(".route(") {
        rest = &rest[at + ".route(".len()..];
        let Some(body) = rest.trim_start().strip_prefix('"') else {
            continue;
        };
        let Some(end) = body.find('"') else { break };
        let path = body[..end].to_owned();
        // The method router: up to the `)` that closes `.route(`.
        let mut depth = 1;
        let mut close = body.len();
        for (i, c) in body[end + 1..].char_indices() {
            match c {
                '(' => depth += 1,
                ')' => {
                    depth -= 1;
                    if depth == 0 {
                        close = end + 1 + i;
                        break;
                    }
                }
                _ => {}
            }
        }
        let router = &body[end + 1..close];
        let mut methods = Vec::new();
        for (word, method) in [
            ("get(", Method::GET),
            ("post(", Method::POST),
            ("put(", Method::PUT),
            ("patch(", Method::PATCH),
            ("delete(", Method::DELETE),
            ("any(", Method::POST),
        ] {
            let found = router
                .match_indices(word)
                .any(|(i, _)| i == 0 || !router.as_bytes()[i - 1].is_ascii_alphanumeric());
            if found && !methods.contains(&method) {
                methods.push(method);
            }
        }
        if methods.is_empty() {
            // A handler or service passed by name: try the usual two.
            methods = vec![Method::GET, Method::POST];
        }
        out.push(Declared {
            mount: mount.to_owned(),
            path,
            methods,
        });
    }
}

fn rust_files(dir: &Path, out: &mut Vec<PathBuf>) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_dir() {
            rust_files(&path, out);
        } else if path.extension().is_some_and(|e| e == "rs") {
            out.push(path);
        }
    }
}

/// Each plugin's source directory, by the id its manifest declares (`flags` lives in
/// `crates/plugins/flags-db`).
fn plugin_dirs(root: &Path) -> BTreeMap<String, PathBuf> {
    let mut dirs = BTreeMap::new();
    for entry in std::fs::read_dir(root.join("crates/plugins"))
        .expect("the plugins")
        .flatten()
    {
        let lib = std::fs::read_to_string(entry.path().join("src/lib.rs")).unwrap_or_default();
        if let Some(id) = declared_id(&lib) {
            dirs.insert(id, entry.path());
        }
    }
    dirs
}

/// The id a plugin's `lib.rs` declares in its manifest: a literal (`id: PluginId::new("…")`) or a
/// constant of the same file (`id: PluginId::new(PLUGIN)` with `const PLUGIN: &str = "…"`).
fn declared_id(lib: &str) -> Option<String> {
    const ID: &str = "id: PluginId::new(";
    let rest = &lib[lib.find(ID)? + ID.len()..];
    let arg = rest[..rest.find(')')?].trim();
    if let Some(literal) = arg.strip_prefix('"') {
        return literal.strip_suffix('"').map(str::to_owned);
    }
    let decl = format!("const {arg}: &str = \"");
    let value = &lib[lib.find(&decl)? + decl.len()..];
    Some(value[..value.find('"')?].to_owned())
}

#[test]
fn a_plugin_id_is_read_literally_or_through_its_constant() {
    let literal = "PluginManifest {\n    id: PluginId::new(\"apps\"),\n";
    assert_eq!(declared_id(literal).as_deref(), Some("apps"));
    let constant = "pub(crate) const PLUGIN: &str = \"discovery\";\n\
                    PluginManifest {\n    id: PluginId::new(PLUGIN),\n";
    assert_eq!(declared_id(constant).as_deref(), Some("discovery"));
    // A constant the file does not define, and a file that declares no plugin, name nothing.
    assert_eq!(declared_id("id: PluginId::new(ELSEWHERE),"), None);
    assert_eq!(declared_id("pub fn helper() {}"), None);
}

/// Every route the sources declare: each plugin's (mounted at `/v1/<id>`, or at the root for its
/// root router), the core's own, and the programs' core surface.
fn declared() -> Vec<Declared> {
    let root = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../..");
    let mut out = Vec::new();
    let dirs = plugin_dirs(&root);
    for listing in crate::composition::describe() {
        let dir = dirs
            .get(listing.id_str())
            .unwrap_or_else(|| panic!("no source for plugin `{}`", listing.id_str()));
        let mut files = Vec::new();
        rust_files(&dir.join("src"), &mut files);
        for file in files {
            let text = std::fs::read_to_string(&file).unwrap_or_default();
            scan(&text, &format!("/v1/{}", listing.id_str()), &mut out);
        }
    }
    let app = std::fs::read_to_string(root.join("crates/server/src/app.rs")).unwrap_or_default();
    scan(&app, "/v1", &mut out);
    let programs =
        std::fs::read_to_string(root.join("crates/programs/src/surface.rs")).unwrap_or_default();
    scan(&programs, "/v1/programs", &mut out);
    out
}

/// A concrete URL for a declared path: a parameter that names a project is the team's project,
/// every other one is `x0`.
fn concrete(path: &str, project: &str) -> String {
    path.split('/')
        .map(|segment| {
            if segment.starts_with('{') || segment.starts_with(':') || segment.starts_with('*') {
                if segment.to_ascii_lowercase().contains("project") {
                    project.to_owned()
                } else {
                    "x0".to_owned()
                }
            } else {
                segment.to_owned()
            }
        })
        .collect::<Vec<_>>()
        .join("/")
}

/// Where a declared route may be served: under its mount, and at the root (root routers and the
/// core's own root routes).
fn urls(route: &Declared, project: &str) -> Vec<String> {
    let path = concrete(&route.path, project);
    if path == "/" {
        return vec![route.mount.clone()];
    }
    let mut out = vec![format!("{}{path}", route.mount), path];
    out.dedup();
    out
}

/// A signed-in owner of a fresh team, and the team's id.
async fn owner(app: &App) -> (Client, String) {
    let mut client = app.sign_in(&unique("routes")).await;
    let (status, team) = client
        .call(Method::POST, "/v1/teams", Some(json!({ "name": "Routes" })))
        .await;
    assert_eq!(status, StatusCode::CREATED, "{team}");
    (client, team["id"].as_str().unwrap().to_owned())
}

/// A new project of the client's team on the fake provider; its slug (routes name a project by
/// it).
async fn site(client: &mut Client) -> String {
    let (status, project) = client
        .call(
            Method::POST,
            "/v1/projects",
            Some(json!({ "name": unique("routes-site"), "provider": "fake" })),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{project}");
    project["slug"]
        .as_str()
        .or_else(|| project["name"].as_str())
        .unwrap()
        .to_owned()
}

/// What one call did: the target calls it caused, and whether a route answered (not the API's
/// fallback).
struct Called {
    calls: u64,
    matched: bool,
}

/// Calls `url` as the client and returns what the fake target was asked to do meanwhile.
async fn call(
    client: &mut Client,
    team: &str,
    method: Method,
    url: &str,
    body: Option<Value>,
) -> Called {
    let before = ever_one_plugin_deploy_fake::calls_in(team);
    let answer = tokio::time::timeout(
        std::time::Duration::from_secs(10),
        client.call(method, url, body),
    )
    .await;
    // A target is asked from a spawned task at the latest a moment later.
    tokio::time::sleep(std::time::Duration::from_millis(5)).await;
    let matched = match &answer {
        Ok((status, body)) => {
            !(*status == StatusCode::NOT_FOUND && body["detail"] == "no such route")
                && *status != StatusCode::METHOD_NOT_ALLOWED
        }
        Err(_) => true,
    };
    Called {
        calls: ever_one_plugin_deploy_fake::calls_in(team) - before,
        matched,
    }
}

/// Whether `(method, url)` is listed (`x0` standing for the team's project too).
fn listed(list: &[(&str, &str)], method: &Method, url: &str, project: &str) -> bool {
    let generic = url.replace(project, "x0");
    list.iter()
        .any(|(m, p)| *m == method.as_str() && (*p == url || *p == generic))
}

/// The control's route: it repoints the fake target for the team, from the request.
fn control(app: &App, team: &str) -> axum::Router {
    let targets = app
        .assembled
        .composition
        .host
        .resources()
        .get::<ever_one_deploy_api::DeployTargets>()
        .expect("the deploy targets");
    let team = team.to_owned();
    axum::Router::new().route(
        "/v1/zz-control/act",
        axum::routing::post(move || {
            let (targets, team) = (targets.clone(), team.clone());
            async move {
                let target = targets.get("fake").expect("the fake target");
                let project = ever_one_project_registry_api::ProjectRef {
                    id: "prj_control".into(),
                    workspace: team.parse().expect("a workspace id"),
                    slug: "control".into(),
                    name: "Control".into(),
                    provider: "fake".into(),
                    owner: "o".into(),
                    repo: "r".into(),
                    branch: "main".into(),
                    status: "active".into(),
                    created_by: None,
                    kind: "zero".into(),
                    labels: std::collections::BTreeMap::new(),
                };
                let alias = ever_one_deploy_api::SiteAlias {
                    environment: "production".into(),
                    preview: None,
                };
                let _ = target.repoint(&project, &alias, "rnd_control").await;
                StatusCode::NO_CONTENT
            }
        }),
    )
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn no_route_acts_on_a_target() {
    let Some(app) = app().await else { return };
    let routes = declared();
    assert!(
        routes.len() >= 200,
        "the scan reads the sources' routes ({} found)",
        routes.len()
    );
    for (mount, path) in [
        ("/v1/programs", "/{id}/signal/{name}"),
        ("/v1/hello", "/waves"),
        ("/v1/flags", "/"),
    ] {
        assert!(
            routes
                .iter()
                .any(|r| r.mount == mount && r.path.starts_with(path)),
            "{mount}{path} is enumerated"
        );
    }
    let (mut client, team) = owner(&app).await;
    let project = site(&mut client).await;

    // ── the known-good controls: the count sees a route that acts on the target ────────────────
    let mut controlled =
        client.clone_with_router(app.assembled.router.clone().merge(control(&app, &team)));
    let acted = call(
        &mut controlled,
        &team,
        Method::POST,
        "/v1/zz-control/act",
        Some(json!({})),
    )
    .await;
    assert_eq!(
        acted.calls, 1,
        "a control route that calls the target is caught"
    );
    // …and a real legacy route on valid input (it is on the list, until H10), in a team of its
    // own: what the deploy does later (the fake reports ready, production is re-pointed, as late
    // as the consumers get to it) is charged to that team, never to the enumeration's.
    let (mut other, elsewhere) = owner(&app).await;
    let other_site = site(&mut other).await;
    let before = ever_one_plugin_deploy_fake::calls_in(&elsewhere);
    let (status, answer) = other
        .call(
            Method::POST,
            "/v1/deployments",
            Some(json!({ "project": other_site })),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{answer}");
    let waited = std::time::Instant::now();
    while ever_one_plugin_deploy_fake::calls_in(&elsewhere) == before
        && waited.elapsed() < super::GIVE_UP
    {
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
    assert!(
        ever_one_plugin_deploy_fake::calls_in(&elsewhere) > before,
        "a deploy reaches the fake target: {answer}"
    );

    // ── every declared route, reads first ──────────────────────────────────────────────────────
    let legacy: Vec<(&str, &str)> = LEGACY.iter().map(|(m, p, _)| (*m, *p)).collect();
    let mut offenders = Vec::new();
    let (mut called, mut matched, mut tried) = (0, 0, 0);
    for pass in [true, false] {
        for route in &routes {
            for method in &route.methods {
                if (*method == Method::GET) != pass {
                    continue;
                }
                tried += 1;
                let mut hit = false;
                for url in urls(route, &project) {
                    if listed(NOT_CALLED, method, &url, &project) {
                        hit = true;
                        continue;
                    }
                    let body = (*method != Method::GET).then(|| json!({}));
                    let outcome = call(&mut client, &team, method.clone(), &url, body).await;
                    called += 1;
                    hit |= outcome.matched;
                    let allowed = listed(READ_ONLY, method, &url, &project)
                        || listed(&legacy, method, &url, &project);
                    if outcome.calls > 0 && !allowed {
                        offenders.push(format!("{method} {url}"));
                    }
                }
                matched += usize::from(hit);
            }
        }
    }
    // ── every action, as the assistant, MCP and `ever-one call` reach it ───────────────────────
    for name in app.assembled.state.actions.names() {
        let outcome = call(
            &mut client,
            &team,
            Method::POST,
            &format!("/v1/actions/{name}"),
            Some(json!({ "input": {} })),
        )
        .await;
        called += 1;
        if outcome.calls > 0 {
            offenders.push(format!("action {name}"));
        }
    }
    assert!(called >= 300, "{called} calls");
    assert!(
        matched * 10 >= tried * 7,
        "most declared routes answered, not the fallback: {matched} of {tried}"
    );
    assert!(
        offenders.is_empty(),
        "request handlers that act on a target (start a program instead): {offenders:?}"
    );
}

impl Client {
    /// The same session against another router (the control route, merged in by the test).
    fn clone_with_router(&self, router: axum::Router) -> Self {
        Self {
            router,
            cookies: self.cookies.clone(),
            ip: self.ip.clone(),
            csrf: self.csrf,
            bearer: self.bearer.clone(),
        }
    }
}
