//! Spec 044 / H23 on real Postgres: bindings load through groups and custom roles, the scoped check
//! answers from them at once, the list filter compiled to SQL selects exactly the rows the
//! evaluator allows, and builders count bindings (A-H23-1, 2, 5, 13). The resources plugin's routes
//! and actions answer from bindings (A-H23-3), and projects carry labels.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;
use std::time::Instant;

use axum::http::{Method, StatusCode};
use ever_one_core::{AccessScope, AccountId, Authorizer as _, OneError, Principal, WorkspaceId};
use ever_one_tenancy::bindings::{self, Grant, NewBinding, ScopeRef, Subject};
use ever_one_tenancy::conditions::{Clause, Columns, Condition, Op, SqlValue};
use ever_one_tenancy::levels::{Level, Preset};
use ever_one_tenancy::roles::{Catalog, HostingRights};
use ever_one_tenancy::{Decision, TenancyAuthorizer};
use serde_json::json;
use sqlx::Row as _;

use super::{App, Client, app, join, unique};

fn catalog() -> Catalog {
    Catalog::new(["billing:manage"]).with_hosting([
        HostingRights {
            tokens: &[
                "apps:read",
                "apps:deploy",
                "apps:write",
                "apps:delete",
                "apps:manage",
            ],
            sensitive_reads: &[],
            extra_verbs: &[],
        },
        HostingRights {
            tokens: &["logs:read"],
            sensitive_reads: &["logs:read"],
            extra_verbs: &[],
        },
    ])
}

async fn team(owner: &mut Client) -> WorkspaceId {
    let (status, team) = owner
        .call(
            Method::POST,
            "/v1/teams",
            Some(json!({ "name": format!("Access {}", ulid::Ulid::new()) })),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{team}");
    team["id"].as_str().unwrap().parse().unwrap()
}

/// The signed-in person behind `email`, as the authorizer sees them.
async fn principal(app: &App, email: &str) -> Principal {
    let pool = app.inspect();
    let row = sqlx::query(
        "SELECT e.account_id, s.id FROM one_emails e
           JOIN one_sessions s ON s.account_id = e.account_id
          WHERE e.email = $1 ORDER BY s.created_at DESC LIMIT 1",
    )
    .bind(email)
    .fetch_one(pool)
    .await
    .unwrap();
    let account: String = row.get(0);
    let session: String = row.get(1);
    Principal::Account {
        account: account.parse().unwrap(),
        session: session.parse().unwrap(),
    }
}

fn env(project: &str, slug: &str, id: &str, name: &str, protected: bool) -> AccessScope {
    AccessScope {
        project: Some(project.into()),
        project_slug: Some(slug.into()),
        environment: Some(id.into()),
        env_name: Some(name.into()),
        env_kind: Some(name.into()),
        env_protected: Some(protected),
        ..AccessScope::default()
    }
}

async fn bind(
    app: &App,
    workspace: WorkspaceId,
    subject: Subject,
    grant: Grant,
    scope: ScopeRef,
    expires_at: Option<time::OffsetDateTime>,
) -> String {
    let mut conn = app.inspect().acquire().await.unwrap();
    bindings::create(
        &mut conn,
        workspace,
        &NewBinding {
            subject,
            grant,
            scope,
            condition: None,
            expires_at,
            source: "manual",
            support_grant_id: None,
            created_by: "acc_test".into(),
        },
    )
    .await
    .unwrap()
}

fn account_of(p: &Principal) -> AccountId {
    p.account().unwrap()
}

/// Scenario 1 and decision 2 on the database: a guest's project binding, a group's, a custom
/// role's tokens, an expired binding, and a removed one, each answered by the next check.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn bindings_from_people_groups_and_roles_answer_at_once() {
    let Some(app) = app().await else { return };
    let owner_email = unique("access-owner");
    let mut owner = app.sign_in(&owner_email).await;
    let workspace = team(&mut owner).await;
    let dana_email = unique("dana");
    let _dana_client = join(&app, &mut owner, &dana_email, "guest").await;
    let lee_email = unique("lee");
    let _lee_client = join(&app, &mut owner, &lee_email, "guest").await;
    let (dana, lee) = (
        principal(&app, &dana_email).await,
        principal(&app, &lee_email).await,
    );
    let authorizer = TenancyAuthorizer::new(app.inspect().clone(), Arc::new(catalog()));

    let staging = env("prj_shop", "shop", "env_staging", "staging", false);
    let production = env("prj_shop", "shop", "env_production", "production", true);
    let elsewhere = env("prj_other", "other", "env_x", "staging", false);
    let check = |who: &Principal, permission: &'static str, scope: &AccessScope| {
        let (authorizer, who, scope) = (authorizer.clone(), who.clone(), scope.clone());
        async move {
            authorizer
                .authorize_scoped(&who, workspace, permission, &scope)
                .await
        }
    };

    // A guest reaches nothing (control).
    assert!(matches!(
        check(&dana, "apps:read", &staging).await,
        Err(OneError::NotFound(_))
    ));

    let developer = bind(
        &app,
        workspace,
        Subject::Account(account_of(&dana).to_string()),
        Grant::Preset(Preset::Developer),
        ScopeRef::Project("prj_shop".into()),
        None,
    )
    .await;
    check(&dana, "apps:deploy", &staging).await.unwrap();
    match check(&dana, "apps:deploy", &production).await {
        Err(OneError::Forbidden(why)) => assert_eq!(
            why,
            "needs `apps:deploy` on environment `production` of `shop`"
        ),
        other => panic!("{other:?}"),
    }
    check(&dana, "logs:read", &production).await.unwrap();
    assert!(matches!(
        check(&dana, "apps:read", &elsewhere).await,
        Err(OneError::NotFound(_))
    ));
    // Plain `authorize` is the workspace role's alone: unchanged (A-H23-1).
    assert!(
        authorizer
            .authorize(&dana, workspace, "apps:read")
            .await
            .is_err()
    );
    authorizer
        .authorize(&dana, workspace, "teams:read")
        .await
        .unwrap();

    // Through a group, and through a custom role whose tokens are read when checked.
    let mut conn = app.inspect().acquire().await.unwrap();
    let leads = bindings::create_group(&mut conn, workspace, "leads", "acc_test")
        .await
        .unwrap();
    bindings::add_member(&mut conn, &leads, &account_of(&lee).to_string(), "manual")
        .await
        .unwrap();
    sqlx::query(
        "INSERT INTO one_roles (workspace_id, name, permissions) VALUES ($1, 'releaser', $2)",
    )
    .bind(workspace.to_string())
    .bind(vec!["apps:deploy".to_owned(), "teams:manage".to_owned()])
    .execute(&mut *conn)
    .await
    .unwrap();
    drop(conn);
    bind(
        &app,
        workspace,
        Subject::Group(leads.clone()),
        Grant::CustomRole {
            name: "releaser".into(),
            tokens: BTreeSet::new(),
        },
        ScopeRef::Environment {
            id: "env_production".into(),
            project: "prj_shop".into(),
        },
        None,
    )
    .await;
    check(&lee, "apps:deploy", &production).await.unwrap();
    assert!(
        check(&lee, "apps:deploy", &staging).await.is_err(),
        "only inside its environment"
    );
    check(&lee, "apps:read", &AccessScope::project("prj_shop"))
        .await
        .expect("an environment binding shows its project");
    assert!(
        authorizer
            .authorize(&lee, workspace, "teams:manage")
            .await
            .is_err(),
        "a custom role inside a scope grants no workspace-level token"
    );

    // An expired binding grants nothing; a removed one stops at the next check.
    bind(
        &app,
        workspace,
        Subject::Account(account_of(&lee).to_string()),
        Grant::Level(Level::Admin),
        ScopeRef::Workspace,
        Some(time::OffsetDateTime::now_utc() - time::Duration::minutes(1)),
    )
    .await;
    assert!(check(&lee, "apps:delete", &staging).await.is_err());
    let mut conn = app.inspect().acquire().await.unwrap();
    assert!(
        bindings::delete(&mut conn, workspace, &developer)
            .await
            .unwrap()
    );
    drop(conn);
    assert!(matches!(
        check(&dana, "apps:deploy", &staging).await,
        Err(OneError::NotFound(_))
    ));

    // Decision 11: a guest with a binding beyond reads is a builder; one without is not.
    bind(
        &app,
        workspace,
        Subject::Account(account_of(&dana).to_string()),
        Grant::Preset(Preset::Viewer),
        ScopeRef::Project("prj_shop".into()),
        None,
    )
    .await;
    assert!(
        !authorizer
            .builds_through_bindings(workspace, account_of(&dana))
            .await
            .unwrap()
    );
    assert!(
        authorizer
            .builds_through_bindings(workspace, account_of(&lee))
            .await
            .unwrap()
    );
    assert_eq!(
        authorizer.builder_count(workspace).await.unwrap(),
        2,
        "the owner and lee (through the group's role); dana views only"
    );
}

// ── the list filter in SQL ──────────────────────────────────────────────────

/// A small deterministic generator (the test needs no seed library).
struct Dice(u64);

impl Dice {
    fn next(&mut self, n: usize) -> usize {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        usize::try_from(self.0 % u64::try_from(n).unwrap()).unwrap()
    }
    fn chance(&mut self, percent: usize) -> bool {
        self.next(100) < percent
    }
}

fn random_condition(dice: &mut Dice) -> Option<Condition> {
    if dice.chance(50) {
        return None;
    }
    let all = (0..=dice.next(2))
        .map(|_| {
            let (attr, values): (&str, &[&str]) = match dice.next(5) {
                0 => ("labels.team", &["payments", "web"]),
                1 => ("project.labels.tier", &["prod"]),
                2 => ("env.name", &["production", "staging"]),
                3 => ("env.protected", &["true", "false"]),
                _ => ("kind", &["app", "database"]),
            };
            let op = [Op::In, Op::NotIn, Op::Exists][dice.next(3)];
            Clause {
                attr: attr.into(),
                op,
                values: if op == Op::Exists {
                    Vec::new()
                } else {
                    vec![values[dice.next(values.len())].into()]
                },
            }
        })
        .collect();
    Some(Condition { all })
}

/// Decision 9 / plan §5: `ScopeFilter::sql_clause` selects exactly the rows `decide` allows, for
/// resources, environments and projects, over random bindings and objects (and the empty and
/// full filters as controls).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_list_filter_in_sql_selects_what_the_evaluator_allows() {
    let Some(app) = app().await else { return };
    let mut conn = app.inspect().acquire().await.unwrap();
    sqlx::query(
        "CREATE TEMP TABLE access_rows (n int, project_id text, environment_id text,
            resource_id text, kind text, labels jsonb, project_labels jsonb, env_name text,
            env_protected boolean)",
    )
    .execute(&mut *conn)
    .await
    .unwrap();
    let mut dice = Dice(0x0123_4567_89ab_cdef);
    let labels = |dice: &mut Dice| {
        let mut m = BTreeMap::new();
        if dice.chance(60) {
            m.insert(
                "team".to_owned(),
                ["payments", "web"][dice.next(2)].to_owned(),
            );
        }
        if dice.chance(30) {
            m.insert("tier".to_owned(), "prod".to_owned());
        }
        m
    };
    // Resources in three environments of two projects.
    let envs = [
        ("p1", "e1", "production", true),
        ("p1", "e2", "staging", false),
        ("p2", "e3", "staging", false),
    ];
    let mut rows: Vec<AccessScope> = Vec::new();
    for n in 0..60 {
        let (project, environment, name, protected) = envs[n % 3];
        rows.push(AccessScope {
            project: Some(project.into()),
            environment: Some(environment.into()),
            resource: Some(format!("r{n}")),
            kind: Some(["app", "database"][dice.next(2)].into()),
            labels: labels(&mut dice),
            project_labels: if project == "p1" {
                BTreeMap::from([("tier".to_owned(), "prod".to_owned())])
            } else {
                BTreeMap::new()
            },
            env_name: Some(name.into()),
            env_kind: Some(name.into()),
            env_protected: Some(protected),
            ..AccessScope::default()
        });
    }
    for (n, r) in rows.iter().enumerate() {
        sqlx::query("INSERT INTO access_rows VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9)")
            .bind(i32::try_from(n).unwrap())
            .bind(&r.project)
            .bind(&r.environment)
            .bind(&r.resource)
            .bind(&r.kind)
            .bind(serde_json::to_value(&r.labels).unwrap())
            .bind(serde_json::to_value(&r.project_labels).unwrap())
            .bind(&r.env_name)
            .bind(r.env_protected)
            .execute(&mut *conn)
            .await
            .unwrap();
    }
    let columns = Columns {
        project: "project_id",
        environment: Some("environment_id"),
        resource: Some("resource_id"),
        kind: Some("kind"),
        labels: Some("labels"),
        project_labels: Some("project_labels"),
        env_kind: Some("env_name"),
        env_name: Some("env_name"),
        env_protected: Some("env_protected"),
        ..Columns::default()
    };
    let catalog = catalog();
    let scopes = [
        ScopeRef::Workspace,
        ScopeRef::Project("p1".into()),
        ScopeRef::Project("p2".into()),
        ScopeRef::Environment {
            id: "e1".into(),
            project: "p1".into(),
        },
        ScopeRef::Environment {
            id: "e2".into(),
            project: "p1".into(),
        },
        ScopeRef::Resource {
            id: "r4".into(),
            environment: "e2".into(),
            project: "p1".into(),
        },
    ];
    let role = catalog.grants_of("guest");
    let (mut some, mut none) = (0, 0);
    for case in 0..300 {
        let held: Vec<bindings::Binding> = (0..=dice.next(3))
            .map(|i| bindings::Binding {
                id: format!("rb_{i}"),
                subject: Subject::Account("acc".into()),
                grant: match dice.next(3) {
                    0 => Grant::Preset(Preset::ALL[dice.next(Preset::ALL.len())]),
                    1 => Grant::Level(Level::ALL[dice.next(Level::ALL.len())]),
                    _ => Grant::CustomRole {
                        name: "c".into(),
                        tokens: ["apps:deploy", "apps:read"]
                            .into_iter()
                            .filter(|_| dice.chance(50))
                            .map(str::to_owned)
                            .collect(),
                    },
                },
                scope: scopes[dice.next(scopes.len())].clone(),
                condition: random_condition(&mut dice),
            })
            .collect();
        let holder = bindings::Holder {
            role: &role,
            bindings: &held,
            key_scopes: &[],
        };
        for permission in ["apps:read", "apps:deploy", "apps:write", "logs:read"] {
            let filter = bindings::reach(&catalog, &holder, permission);
            let (clause, binds) = filter.sql_clause(&columns, 1);
            let mut query = sqlx::query_scalar::<_, i32>(sqlx::AssertSqlSafe(format!(
                "SELECT n FROM access_rows WHERE {clause} ORDER BY n"
            )));
            for value in binds {
                query = match value {
                    SqlValue::Text(t) => query.bind(t),
                    SqlValue::Texts(t) => query.bind(t),
                };
            }
            let selected: Vec<i32> = query.fetch_all(&mut *conn).await.unwrap();
            let expected: Vec<i32> = rows
                .iter()
                .enumerate()
                .filter(|(_, r)| {
                    bindings::decide(&catalog, &holder, permission, r) == Decision::Allow
                })
                .map(|(n, _)| i32::try_from(n).unwrap())
                .collect();
            assert_eq!(
                selected, expected,
                "case {case} `{permission}`: {clause}\n{held:#?}"
            );
            if expected.is_empty() {
                none += 1;
            } else {
                some += 1;
            }
        }
    }
    assert!(
        some > 100 && none > 100,
        "both outcomes exercised ({some}, {none})"
    );

    // The lists of the levels above: projects and environments, a binding inside each shows it.
    let held = [bindings::Binding {
        id: "rb_r".into(),
        subject: Subject::Account("acc".into()),
        grant: Grant::Preset(Preset::Viewer),
        scope: ScopeRef::Resource {
            id: "r4".into(),
            environment: "e2".into(),
            project: "p1".into(),
        },
        condition: None,
    }];
    let holder = bindings::Holder {
        role: &role,
        bindings: &held,
        key_scopes: &[],
    };
    let filter = bindings::reach(&catalog, &holder, "apps:read");
    for (columns, table, expect) in [
        (
            Columns {
                project: "id",
                ..Columns::default()
            },
            "(VALUES ('p1'), ('p2')) AS t(id)",
            vec!["p1"],
        ),
        (
            Columns {
                project: "p",
                environment: Some("id"),
                ..Columns::default()
            },
            "(VALUES ('p1', 'e1'), ('p1', 'e2'), ('p2', 'e3')) AS t(p, id)",
            vec!["e2"],
        ),
    ] {
        let (clause, binds) = filter.sql_clause(&columns, 1);
        let mut query = sqlx::query_scalar::<_, String>(sqlx::AssertSqlSafe(format!(
            "SELECT id FROM {table} WHERE {clause} ORDER BY id"
        )));
        for value in binds {
            query = match value {
                SqlValue::Text(t) => query.bind(t),
                SqlValue::Texts(t) => query.bind(t),
            };
        }
        assert_eq!(
            query.fetch_all(&mut *conn).await.unwrap(),
            expect,
            "{clause}"
        );
    }
}

/// A-H23-13: with 5,000 bindings in the workspace, one account's bindings load through the subject
/// index and touch a few pages, whatever the workspace's size. That is what keeps the database's
/// own time far under 1 ms; the time itself is reported, and held only loosely, because on a shared
/// machine it follows the other work there (a primary-key lookup takes 5 to 10 times longer under a
/// build than on a quiet host).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn scoped_checks_stay_cheap_with_five_thousand_bindings() {
    let Some(app) = app().await else { return };
    let mut owner = app.sign_in(&unique("access-budget")).await;
    let workspace = team(&mut owner).await;
    let pool = app.inspect();
    sqlx::query(
        "INSERT INTO one_role_bindings (id, workspace_id, subject_kind, subject_id, grant_kind,
                grant_name, scope_kind, scope_id, created_by)
         SELECT 'rb_budget_' || g || '_' || $2, $1, 'account', 'acc_other_' || (g % 500), 'preset',
                'developer', 'project', 'prj_' || (g % 50), 'acc_test'
           FROM generate_series(1, 5000) g",
    )
    .bind(workspace.to_string())
    .bind(ulid::Ulid::new().to_string().to_lowercase())
    .execute(pool)
    .await
    .unwrap();
    sqlx::query("ANALYZE one_role_bindings")
        .execute(pool)
        .await
        .unwrap();
    // Without per-node timing: its clock reads would be most of what is measured.
    let explain = |analyze: bool| {
        format!(
            "EXPLAIN ({}FORMAT JSON) {}",
            if analyze {
                "ANALYZE, BUFFERS, TIMING OFF, "
            } else {
                ""
            },
            bindings::LOAD_SQL
        )
    };
    let plan: serde_json::Value = sqlx::query_scalar(sqlx::AssertSqlSafe(explain(false)))
        .bind(workspace.to_string())
        .bind("acc_other_7")
        .fetch_one(pool)
        .await
        .unwrap();
    assert!(
        !scans(&plan, "one_role_bindings"),
        "a sequential scan of the bindings: {plan}"
    );
    let mut times: Vec<f64> = Vec::new();
    let mut pages = 0;
    let started = Instant::now();
    for i in 0..100 {
        let plan: serde_json::Value = sqlx::query_scalar(sqlx::AssertSqlSafe(explain(true)))
            .bind(workspace.to_string())
            .bind(format!("acc_other_{}", i % 500))
            .fetch_one(pool)
            .await
            .unwrap();
        times.push(plan[0]["Execution Time"].as_f64().unwrap());
        // A node's buffers count its children's: the top node's are the whole query's.
        let top = &plan[0]["Plan"];
        let touched = top["Shared Hit Blocks"].as_u64().unwrap_or_default()
            + top["Shared Read Blocks"].as_u64().unwrap_or_default();
        pages = pages.max(touched);
    }
    times.sort_by(f64::total_cmp);
    let (p50, p99) = (times[49], times[98]);
    eprintln!(
        "bindings load: at most {pages} pages; p50 {p50:.3} ms, p99 {p99:.3} ms (database time; \
         100 runs in {:?})",
        started.elapsed()
    );
    // Ten bindings of 5,000: an index descent and their rows, not a scan (18 pages today).
    assert!(pages <= 40, "{pages} pages for ten bindings");
    // Loose: only a plan gone wrong is this slow, even on a busy machine.
    assert!(p50 < 10.0, "p50 {p50} ms");
}

/// Whether a plan reads `table` by a sequential scan anywhere.
fn scans(plan: &serde_json::Value, table: &str) -> bool {
    match plan {
        serde_json::Value::Object(node) => {
            (node.get("Node Type").and_then(serde_json::Value::as_str) == Some("Seq Scan")
                && node
                    .get("Relation Name")
                    .and_then(serde_json::Value::as_str)
                    == Some(table))
                || node.values().any(|v| scans(v, table))
        }
        serde_json::Value::Array(items) => items.iter().any(|v| scans(v, table)),
        _ => false,
    }
}

/// The ids in a list answer, by name.
fn ids_by_name(list: &serde_json::Value) -> BTreeMap<String, String> {
    list.as_array()
        .into_iter()
        .flatten()
        .map(|row| {
            (
                row["name"].as_str().unwrap_or_default().to_owned(),
                row["id"].as_str().unwrap_or_default().to_owned(),
            )
        })
        .collect()
}

/// A-H23-3 through REST, on the resources plugin. A guest with a `developer` binding on one
/// environment of a project reaches only that environment:
/// - its lists show only that environment and its resources;
/// - the other environment's resources are not found;
/// - it writes in the bound environment;
/// - creating in an environment it cannot see is not found; deleting, beyond `developer`, is
///   forbidden.
///
/// A guest without a binding finds nothing, and the owner sees everything (controls).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[allow(
    clippy::too_many_lines,
    reason = "one scenario, end to end, reads best in one place"
)]
async fn a_guest_reaches_through_rest_only_what_a_binding_names() {
    let Some(app) = app().await else { return };
    let tag = ulid::Ulid::new().to_string().to_lowercase()[20..].to_owned();
    let mut owner = app.sign_in(&unique("scoped-owner")).await;
    let workspace = team(&mut owner).await;
    let (status, shop) = owner
        .call(
            Method::POST,
            "/v1/projects",
            Some(json!({ "name": format!("shop-{tag}"), "kind": "app" })),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{shop}");
    let slug = shop["slug"].as_str().unwrap().to_owned();
    let project_id = shop["id"].as_str().unwrap().to_owned();
    let new = |environment: &str, name: &str| {
        json!({ "project": slug, "environment": environment, "kind": "app", "name": name,
                "spec": { "image": "ghcr.io/acme/shop:1.4" } })
    };
    for (environment, name) in [("production", "web"), ("development", "api")] {
        let (status, body) = owner
            .call(Method::POST, "/v1/resources", Some(new(environment, name)))
            .await;
        assert_eq!(status, StatusCode::CREATED, "{body}");
    }
    let list_path = format!("/v1/resources?project={slug}");
    let envs_path = format!("/v1/resources/environments?project={slug}");
    let (_, all) = owner.call(Method::GET, &list_path, None).await;
    let resources = ids_by_name(&all);
    let (_, envs) = owner.call(Method::GET, &envs_path, None).await;
    let environments = ids_by_name(&envs);
    let development = environments["development"].clone();
    assert!(
        envs.as_array()
            .unwrap()
            .iter()
            .any(|e| e["name"] == "development" && e["protected"] == false),
        "{envs}"
    );

    let guest_email = unique("scoped-guest");
    let mut guest = join(&app, &mut owner, &guest_email, "guest").await;
    // A guest without a binding finds nothing (control).
    let (status, body) = guest.call(Method::GET, &list_path, None).await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
    let (status, body) = guest
        .call(
            Method::GET,
            &format!("/v1/resources/{}", resources["api"]),
            None,
        )
        .await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
    let offered = |list: &serde_json::Value| {
        list.as_array()
            .into_iter()
            .flatten()
            .any(|a| a["name"] == "resources.get")
    };
    let (_, actions) = guest.call(Method::GET, "/v1/actions", None).await;
    assert!(!offered(&actions), "{actions}");

    let guest_account = principal(&app, &guest_email).await.account().unwrap();
    bind(
        &app,
        workspace,
        Subject::Account(guest_account.to_string()),
        Grant::Preset(Preset::Developer),
        ScopeRef::Environment {
            id: development.clone(),
            project: project_id.clone(),
        },
        None,
    )
    .await;

    // The action listing offers what a binding grants somewhere.
    let (_, actions) = guest.call(Method::GET, "/v1/actions", None).await;
    assert!(offered(&actions), "{actions}");

    // Lists: the bound environment and what is in it, nothing else.
    let (status, mine) = guest.call(Method::GET, &list_path, None).await;
    assert_eq!(status, StatusCode::OK, "{mine}");
    assert_eq!(
        ids_by_name(&mine).keys().collect::<Vec<_>>(),
        ["api"],
        "{mine}"
    );
    let (status, mine) = guest.call(Method::GET, &envs_path, None).await;
    assert_eq!(status, StatusCode::OK, "{mine}");
    assert_eq!(
        ids_by_name(&mine).keys().collect::<Vec<_>>(),
        ["development"],
        "{mine}"
    );

    // Objects: the bound environment's answer, the other's are not found.
    let (status, body) = guest
        .call(
            Method::GET,
            &format!("/v1/resources/{}", resources["api"]),
            None,
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let (status, body) = guest
        .call(
            Method::GET,
            &format!("/v1/resources/{}", resources["web"]),
            None,
        )
        .await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
    let (status, body) = guest
        .call(
            Method::GET,
            &format!("/v1/resources/environments/{}", environments["production"]),
            None,
        )
        .await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{body}");

    // Writes: in the bound environment, yes; where the guest sees nothing, not found; beyond
    // the preset's level, forbidden (naming the token).
    let (status, body) = guest
        .call(
            Method::PATCH,
            &format!("/v1/resources/{}", resources["api"]),
            Some(json!({ "labels": { "team": "api" } })),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let (status, body) = guest
        .call(
            Method::POST,
            "/v1/resources",
            Some(new("development", "worker")),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    let (status, body) = guest
        .call(
            Method::POST,
            "/v1/resources",
            Some(new("production", "cron")),
        )
        .await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
    let (status, body) = guest
        .call(
            Method::DELETE,
            &format!("/v1/resources/{}", resources["api"]),
            None,
        )
        .await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
    assert!(body.to_string().contains("resources:delete"), "{body}");

    // The same actions through `/v1/actions` answer the same (one check for every surface).
    let (status, body) = guest
        .call(
            Method::POST,
            "/v1/actions/resources.get",
            Some(json!({ "input": { "resource": resources["web"] } })),
        )
        .await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
    let (status, body) = guest
        .call(
            Method::POST,
            "/v1/actions/resources.get",
            Some(json!({ "input": { "resource": resources["api"] } })),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");

    // The owner sees everything (control).
    let (_, all) = owner.call(Method::GET, &list_path, None).await;
    assert_eq!(
        ids_by_name(&all).keys().collect::<Vec<_>>(),
        ["api", "web", "worker"],
        "{all}"
    );
}

/// A project's labels are set through `projects.labels.set` (REST and `/v1/actions`); the
/// platform's `ever.*` keys are refused; the directory hands them to other plugins.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_projects_labels_are_set_and_read_by_conditions() {
    let Some(app) = app().await else { return };
    let tag = ulid::Ulid::new().to_string().to_lowercase()[20..].to_owned();
    let mut owner = app.sign_in(&unique("labels-owner")).await;
    let _ = team(&mut owner).await;
    let (status, shop) = owner
        .call(
            Method::POST,
            "/v1/projects",
            Some(json!({ "name": format!("labels-{tag}"), "kind": "app" })),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{shop}");
    let slug = shop["slug"].as_str().unwrap().to_owned();

    let (status, body) = owner
        .call(
            Method::PUT,
            &format!("/v1/projects/{slug}/labels"),
            Some(json!({ "labels": { "team": "payments", "tier": "1" } })),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["labels"], json!({ "team": "payments", "tier": "1" }));
    let (status, body) = owner
        .call(
            Method::PUT,
            &format!("/v1/projects/{slug}/labels"),
            Some(json!({ "labels": { "ever.managed": "yes" } })),
        )
        .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    let (status, body) = owner
        .call(
            Method::POST,
            "/v1/actions/projects.labels.set",
            Some(json!({ "input": { "slug": slug, "labels": { "team": "core" } } })),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["labels"], json!({ "team": "core" }));
    let (status, body) = owner
        .call(Method::GET, &format!("/v1/projects/{slug}"), None)
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["labels"], json!({ "team": "core" }), "{body}");
}

/// A-H23-3, and the start of the refusal suite: every action that is checked by scope, whatever its
/// plugin, refuses a guest without a binding with 404, before it reads its input. That is the
/// answer a non-member gets.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn every_scoped_action_refuses_a_guest_outside_its_bindings() {
    let Some(app) = app().await else { return };
    let mut owner = app.sign_in(&unique("refusal-owner")).await;
    let _ = team(&mut owner).await;
    let mut guest = join(&app, &mut owner, &unique("refusal-guest"), "guest").await;
    let scoped: Vec<&'static str> = app
        .assembled
        .state
        .actions
        .all()
        .iter()
        .filter(|a| a.scoping() != ever_one_plugin_api::Scoping::Workspace)
        .map(|a| a.name())
        .collect();
    // Known-good control: the resources plugin's 19 actions are scoped.
    assert!(scoped.len() >= 19, "{scoped:?}");
    for name in scoped {
        let (status, body) = guest
            .call(
                Method::POST,
                &format!("/v1/actions/{name}"),
                Some(json!({ "input": {} })),
            )
            .await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{name}: {body}");
    }
}

/// Deployments, domains and logs answer from bindings too. A guest with a `developer` binding on a
/// project's `development` environment reads:
/// - that environment's deployments and log records, and nothing of `production`;
/// - the domains attached to the project, but not one that is attached nowhere.
///
/// Writing a domain stays with the role. Rows are written straight into the plugins' tables: what
/// is under test is who reads them, not how they are made.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[allow(
    clippy::too_many_lines,
    reason = "one scenario over three plugins reads best in one place"
)]
async fn deployments_domains_and_logs_answer_from_bindings() {
    let Some(app) = app().await else { return };
    let tag = ulid::Ulid::new().to_string().to_lowercase()[20..].to_owned();
    let mut owner = app.sign_in(&unique("reads-owner")).await;
    let workspace = team(&mut owner).await;
    let (status, shop) = owner
        .call(
            Method::POST,
            "/v1/projects",
            Some(json!({ "name": format!("reads-{tag}"), "kind": "app" })),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{shop}");
    let slug = shop["slug"].as_str().unwrap().to_owned();
    let project_id = shop["id"].as_str().unwrap().to_owned();
    let (status, envs) = owner
        .call(
            Method::GET,
            &format!("/v1/resources/environments?project={slug}"),
            None,
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{envs}");
    let environments = ids_by_name(&envs);
    let development = environments["development"].clone();

    let pool = app.inspect();
    let ws = workspace.to_string();
    let (prod, dev) = (
        format!("dpl_reads_prod_{tag}"),
        format!("dpl_reads_dev_{tag}"),
    );
    for (id, env) in [(&prod, "production"), (&dev, "development")] {
        sqlx::query(
            "INSERT INTO p_deployments.deployments (id, workspace_id, project_id, env, target, status)
             VALUES ($1, $2, $3, $4, 'fake', 'ready')",
        )
        .bind(id)
        .bind(&ws)
        .bind(&project_id)
        .bind(env)
        .execute(pool)
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO p_logs.records (id, workspace_id, project_id, env, level, level_rank,
                                         source, message, ts)
             VALUES ($1, $2, $3, $4, 'info', 1, 'system', $5, now())",
        )
        .bind(format!("log_{id}"))
        .bind(&ws)
        .bind(&project_id)
        .bind(env)
        .bind(format!("record of {env}"))
        .execute(pool)
        .await
        .unwrap();
    }
    let (attached, loose) = (
        format!("shop-{tag}.example.test"),
        format!("loose-{tag}.example.test"),
    );
    for (name, project) in [(&attached, Some(&project_id)), (&loose, None)] {
        let id = format!("dom_{}", name.replace(['.', '-'], "_"));
        sqlx::query(
            "INSERT INTO p_domains.domains (id, workspace_id, name, method, record_name, record_value)
             VALUES ($1, $2, $3, 'dns-txt', $4, 'ever-verify')",
        )
        .bind(&id)
        .bind(&ws)
        .bind(name)
        .bind(format!("_ever.{name}"))
        .execute(pool)
        .await
        .unwrap();
        if let Some(project) = project {
            sqlx::query(
                "INSERT INTO p_domains.attachments (domain_id, project_id, workspace_id)
                 VALUES ($1, $2, $3)",
            )
            .bind(&id)
            .bind(project)
            .bind(&ws)
            .execute(pool)
            .await
            .unwrap();
        }
    }

    let guest_email = unique("reads-guest");
    let mut guest = join(&app, &mut owner, &guest_email, "guest").await;
    // Without a binding a guest finds none of it (control).
    for path in [
        format!("/v1/deployments?project={slug}"),
        format!("/v1/logs?project={slug}"),
        "/v1/domains".to_owned(),
    ] {
        let (status, body) = guest.call(Method::GET, &path, None).await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{path}: {body}");
    }

    let guest_account = principal(&app, &guest_email).await.account().unwrap();
    bind(
        &app,
        workspace,
        Subject::Account(guest_account.to_string()),
        Grant::Preset(Preset::Developer),
        ScopeRef::Environment {
            id: development.clone(),
            project: project_id.clone(),
        },
        None,
    )
    .await;

    // Deployments: the list, one object each side, and a write on the other environment.
    let ids = |list: &serde_json::Value| -> Vec<String> {
        list["items"]
            .as_array()
            .unwrap()
            .iter()
            .map(|d| d["id"].as_str().unwrap().to_owned())
            .collect()
    };
    let (status, list) = guest
        .call(
            Method::GET,
            &format!("/v1/deployments?project={slug}"),
            None,
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{list}");
    assert_eq!(ids(&list), std::slice::from_ref(&dev), "{list}");
    let (status, body) = guest
        .call(Method::GET, &format!("/v1/deployments/{dev}"), None)
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let (status, body) = guest
        .call(Method::GET, &format!("/v1/deployments/{prod}"), None)
        .await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
    let (status, body) = guest
        .call(
            Method::POST,
            &format!("/v1/deployments/{prod}/cancel"),
            None,
        )
        .await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
    let (status, body) = guest
        .call(
            Method::POST,
            "/v1/actions/deployments.cancel",
            Some(json!({ "input": { "deployment": prod } })),
        )
        .await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{body}");

    // Logs: a sensitive read, which `developer` grants where it writes.
    let (status, logs) = guest
        .call(Method::GET, &format!("/v1/logs?project={slug}"), None)
        .await;
    assert_eq!(status, StatusCode::OK, "{logs}");
    let envs_seen: BTreeSet<String> = logs["items"]
        .as_array()
        .unwrap()
        .iter()
        .map(|r| r["env"].as_str().unwrap_or_default().to_owned())
        .collect();
    assert_eq!(
        envs_seen,
        BTreeSet::from(["development".to_owned()]),
        "{logs}"
    );

    // Domains: the one attached to the project, not the loose one; writing stays the role's.
    let (status, domains) = guest.call(Method::GET, "/v1/domains", None).await;
    assert_eq!(status, StatusCode::OK, "{domains}");
    let names: Vec<&str> = domains
        .as_array()
        .unwrap()
        .iter()
        .map(|d| d["name"].as_str().unwrap())
        .collect();
    assert_eq!(names, [attached.as_str()], "{domains}");
    let (status, body) = guest
        .call(Method::GET, &format!("/v1/domains/{loose}"), None)
        .await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
    let (status, body) = guest
        .call(Method::GET, &format!("/v1/domains/project/{slug}"), None)
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body.as_array().unwrap().len(), 1, "{body}");
    let (status, body) = guest
        .call(Method::DELETE, &format!("/v1/domains/{attached}"), None)
        .await;
    assert!(
        matches!(status, StatusCode::FORBIDDEN | StatusCode::NOT_FOUND),
        "{status}: {body}"
    );

    // The owner sees everything (control).
    let (_, list) = owner
        .call(
            Method::GET,
            &format!("/v1/deployments?project={slug}"),
            None,
        )
        .await;
    let mut all = ids(&list);
    all.sort();
    let mut want = vec![dev, prod];
    want.sort();
    assert_eq!(all, want, "{list}");
    let (_, domains) = owner.call(Method::GET, "/v1/domains", None).await;
    assert_eq!(domains.as_array().unwrap().len(), 2, "{domains}");
}

/// A role binding on a compute target (spec 044 §3.1, item 1) reads that target, and managing it is
/// beyond `viewer`; the other targets are not found. Sources: what belongs to a resource (its
/// uploads) answers from the resource's bindings, and connections stay with the role.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[allow(
    clippy::too_many_lines,
    reason = "one scenario over two plugins reads best in one place"
)]
async fn targets_and_sources_answer_from_bindings() {
    let Some(app) = app().await else { return };
    let tag = ulid::Ulid::new().to_string().to_lowercase()[20..].to_owned();
    let mut owner = app.sign_in(&unique("targets-owner")).await;
    let workspace = team(&mut owner).await;
    let mut targets = BTreeMap::new();
    for name in ["lab", "edge"] {
        let (status, target) = owner
            .call(
                Method::POST,
                "/v1/compute/targets",
                Some(json!({ "kind": "fake", "name": format!("{name}-{tag}") })),
            )
            .await;
        assert_eq!(status, StatusCode::CREATED, "{target}");
        targets.insert(name, target["id"].as_str().unwrap().to_owned());
    }
    let (status, shop) = owner
        .call(
            Method::POST,
            "/v1/projects",
            Some(json!({ "name": format!("src-{tag}"), "kind": "app" })),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{shop}");
    let slug = shop["slug"].as_str().unwrap().to_owned();
    let project_id = shop["id"].as_str().unwrap().to_owned();
    let mut resources = BTreeMap::new();
    for (environment, name) in [("production", "web"), ("development", "api")] {
        let (status, body) = owner
            .call(
                Method::POST,
                "/v1/resources",
                Some(
                    json!({ "project": slug, "environment": environment, "kind": "app",
                             "name": name, "spec": { "image": "ghcr.io/acme/shop:1.4" } }),
                ),
            )
            .await;
        assert_eq!(status, StatusCode::CREATED, "{body}");
        resources.insert(name, body["id"].as_str().unwrap().to_owned());
    }
    let (_, envs) = owner
        .call(
            Method::GET,
            &format!("/v1/resources/environments?project={slug}"),
            None,
        )
        .await;
    let development = ids_by_name(&envs)["development"].clone();

    let guest_email = unique("targets-guest");
    let mut guest = join(&app, &mut owner, &guest_email, "guest").await;
    let (status, body) = guest.call(Method::GET, "/v1/compute/targets", None).await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{body}");

    let guest_account = principal(&app, &guest_email).await.account().unwrap();
    bind(
        &app,
        workspace,
        Subject::Account(guest_account.to_string()),
        Grant::Preset(Preset::Viewer),
        ScopeRef::Target(targets["lab"].clone()),
        None,
    )
    .await;
    bind(
        &app,
        workspace,
        Subject::Account(guest_account.to_string()),
        Grant::Preset(Preset::Developer),
        ScopeRef::Environment {
            id: development,
            project: project_id,
        },
        None,
    )
    .await;

    // Targets: the bound one only; managing it is beyond `viewer`.
    let (status, list) = guest.call(Method::GET, "/v1/compute/targets", None).await;
    assert_eq!(status, StatusCode::OK, "{list}");
    let ids: Vec<&str> = list
        .as_array()
        .unwrap()
        .iter()
        .map(|t| t["id"].as_str().unwrap())
        .collect();
    assert_eq!(ids, [targets["lab"].as_str()], "{list}");
    let (status, body) = guest
        .call(
            Method::GET,
            &format!("/v1/compute/targets/{}", targets["lab"]),
            None,
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let (status, body) = guest
        .call(
            Method::GET,
            &format!("/v1/compute/targets/{}", targets["edge"]),
            None,
        )
        .await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
    let (status, body) = guest
        .call(
            Method::DELETE,
            &format!("/v1/compute/targets/{}", targets["lab"]),
            None,
        )
        .await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
    assert!(body.to_string().contains("compute:manage"), "{body}");

    // Sources: a resource's uploads answer from the resource's bindings.
    let uploads = |resource: &str| json!({ "input": { "resource": resource } });
    let (status, body) = guest
        .call(
            Method::POST,
            "/v1/actions/sources.uploads",
            Some(uploads(&resources["api"])),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let (status, body) = guest
        .call(
            Method::POST,
            "/v1/actions/sources.uploads",
            Some(uploads(&resources["web"])),
        )
        .await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
    // Connections are the workspace's: a guest with bindings still cannot list them.
    let (status, body) = guest
        .call(Method::GET, "/v1/sources/connections", None)
        .await;
    assert!(
        matches!(status, StatusCode::FORBIDDEN | StatusCode::NOT_FOUND),
        "{status}: {body}"
    );

    // The owner sees both targets (control).
    let (_, list) = owner.call(Method::GET, "/v1/compute/targets", None).await;
    for id in targets.values() {
        assert!(list.to_string().contains(id.as_str()), "{list}");
    }
}

/// Registry-driven: every action of every hosting plugin (its permission a token the tenancy
/// catalog scopes) refuses a guest without a binding, with 404 or 403, before it reads its input
/// (never 400, never a success). A new action of a hosting plugin is covered the day it is
/// registered.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn every_hosting_action_refuses_a_guest_without_bindings() {
    let Some(app) = app().await else { return };
    let mut owner = app.sign_in(&unique("registry-owner")).await;
    let _ = team(&mut owner).await;
    let mut guest = join(&app, &mut owner, &unique("registry-guest"), "guest").await;
    let hosting: BTreeSet<&str> = app
        .assembled
        .state
        .tenancy
        .catalog()
        .scoped()
        .map(|(token, _)| token)
        .collect();
    let actions: Vec<&'static str> = app
        .assembled
        .state
        .actions
        .all()
        .iter()
        .filter(|a| hosting.contains(a.permission()))
        .map(|a| a.name())
        .collect();
    // Known-good control: resources, deployments, domains, compute targets and sources are in.
    for plugin in [
        "resources.",
        "deployments.",
        "domains.",
        "compute.targets.",
        "sources.",
    ] {
        assert!(
            actions.iter().any(|a| a.starts_with(plugin)),
            "no {plugin} action among {actions:?}"
        );
    }
    for name in actions {
        let (status, body) = guest
            .call(
                Method::POST,
                &format!("/v1/actions/{name}"),
                Some(json!({ "input": {} })),
            )
            .await;
        assert!(
            matches!(status, StatusCode::NOT_FOUND | StatusCode::FORBIDDEN),
            "{name}: {status} {body}"
        );
    }
}

/// What a role binding reaches is found by id (the resources plugin's `ObjectResolver`) and its
/// actions are offered in search, as in `/v1/actions` and MCP; what it does not reach is not found.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_bound_guest_finds_by_id_and_in_search_what_its_binding_reaches() {
    let Some(app) = app().await else { return };
    let tag = ulid::Ulid::new().to_string().to_lowercase()[20..].to_owned();
    let mut owner = app.sign_in(&unique("lookup-owner")).await;
    let workspace = team(&mut owner).await;
    let (status, shop) = owner
        .call(
            Method::POST,
            "/v1/projects",
            Some(json!({ "name": format!("lookup-{tag}"), "kind": "app" })),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{shop}");
    let slug = shop["slug"].as_str().unwrap().to_owned();
    let project_id = shop["id"].as_str().unwrap().to_owned();
    let mut resources = BTreeMap::new();
    for (environment, name) in [("production", "web"), ("development", "api")] {
        let (status, body) = owner
            .call(
                Method::POST,
                "/v1/resources",
                Some(
                    json!({ "project": slug, "environment": environment, "kind": "app",
                             "name": name, "spec": { "image": "ghcr.io/acme/shop:1.4" } }),
                ),
            )
            .await;
        assert_eq!(status, StatusCode::CREATED, "{body}");
        resources.insert(name, body["id"].as_str().unwrap().to_owned());
    }
    let (_, envs) = owner
        .call(
            Method::GET,
            &format!("/v1/resources/environments?project={slug}"),
            None,
        )
        .await;
    let development = ids_by_name(&envs)["development"].clone();

    let guest_email = unique("lookup-guest");
    let mut guest = join(&app, &mut owner, &guest_email, "guest").await;
    let offers = |found: &serde_json::Value| {
        found["results"]
            .as_array()
            .unwrap()
            .iter()
            .any(|r| r["kind"] == "action" && r["id"] == "resources.get")
    };
    let (status, found) = guest
        .call(Method::GET, "/v1/search?q=resources.get", None)
        .await;
    assert_eq!(status, StatusCode::OK, "{found}");
    assert!(!offers(&found), "{found}");

    let guest_principal = principal(&app, &guest_email).await;
    bind(
        &app,
        workspace,
        Subject::Account(guest_principal.account().unwrap().to_string()),
        Grant::Preset(Preset::Developer),
        ScopeRef::Environment {
            id: development,
            project: project_id,
        },
        None,
    )
    .await;

    let (status, found) = guest
        .call(Method::GET, "/v1/search?q=resources.get", None)
        .await;
    assert_eq!(status, StatusCode::OK, "{found}");
    assert!(offers(&found), "{found}");

    let resolvers = app
        .assembled
        .composition
        .host
        .resources_for(ever_one_plugin_api::PluginId::new("resources"))
        .get::<ever_one_resources_api::ObjectResolvers>()
        .unwrap();
    let api = resolvers
        .resolve(&guest_principal, workspace, &resources["api"])
        .await
        .unwrap();
    assert!(api.is_some(), "the bound environment's resource is found");
    let web = resolvers
        .resolve(&guest_principal, workspace, &resources["web"])
        .await
        .unwrap();
    assert!(web.is_none(), "the other environment's resource is not");
}

/// A-H23-10: a hosting action's audit row carries the scope of the object it was checked on, on
/// every surface: a resource changed through REST and through `/v1/actions` is recorded with its
/// project, environment and resource. A change outside any object (creating a project) has none.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_hosting_actions_audit_row_carries_its_scope() {
    let Some(app) = app().await else { return };
    let tag = ulid::Ulid::new().to_string().to_lowercase()[20..].to_owned();
    let mut owner = app.sign_in(&unique("audit-owner")).await;
    let workspace = team(&mut owner).await;
    let (status, shop) = owner
        .call(
            Method::POST,
            "/v1/projects",
            Some(json!({ "name": format!("audit-{tag}"), "kind": "app" })),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{shop}");
    let slug = shop["slug"].as_str().unwrap().to_owned();
    let project_id = shop["id"].as_str().unwrap().to_owned();
    let (status, api) = owner
        .call(
            Method::POST,
            "/v1/resources",
            Some(
                json!({ "project": slug, "environment": "development", "kind": "app",
                         "name": "api", "spec": { "image": "ghcr.io/acme/shop:1.4" } }),
            ),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{api}");
    let resource = api["id"].as_str().unwrap().to_owned();
    let environment = api["environment_id"]
        .as_str()
        .or_else(|| api["environmentId"].as_str())
        .unwrap_or_default()
        .to_owned();

    let pool = app.inspect();
    let scope_of_last = |action: &'static str| {
        let ws = workspace.to_string();
        let resource = resource.clone();
        async move {
            sqlx::query(
                "SELECT project_id, environment_id, resource_id FROM one_audit
                  WHERE workspace_id = $1 AND action = $2 AND target LIKE '%' || $3 || '%'
                  ORDER BY at DESC, id DESC LIMIT 1",
            )
            .bind(ws)
            .bind(action)
            .bind(resource)
            .fetch_one(pool)
            .await
            .map(|r| {
                (
                    r.get::<Option<String>, _>(0),
                    r.get::<Option<String>, _>(1),
                    r.get::<Option<String>, _>(2),
                )
            })
            .unwrap()
        }
    };

    // REST: the resource's own route runs `resources.update`, checked on the resource.
    let (status, body) = owner
        .call(
            Method::PATCH,
            &format!("/v1/resources/{resource}"),
            Some(json!({ "labels": { "team": "api" } })),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let (project, env, res) = scope_of_last("resource.updated").await;
    assert_eq!(project.as_deref(), Some(project_id.as_str()));
    assert_eq!(res.as_deref(), Some(resource.as_str()));
    assert!(
        env.as_deref().is_some_and(|e| e.starts_with("env_")),
        "{env:?}"
    );
    if !environment.is_empty() {
        assert_eq!(env.as_deref(), Some(environment.as_str()));
    }

    // `/v1/actions`: the same action, the same scope.
    let (status, body) = owner
        .call(
            Method::POST,
            "/v1/actions/resources.update",
            Some(json!({ "input": { "resource": resource, "labels": { "team": "core" } } })),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let (project, _, res) = scope_of_last("resource.updated").await;
    assert_eq!(project.as_deref(), Some(project_id.as_str()));
    assert_eq!(res.as_deref(), Some(resource.as_str()));

    // Control: creating a project acts on no object; its row has no scope.
    let unscoped: (Option<String>,) = sqlx::query_as(
        "SELECT project_id FROM one_audit WHERE workspace_id = $1 AND action LIKE 'project%'
          ORDER BY at DESC LIMIT 1",
    )
    .bind(workspace.to_string())
    .fetch_one(pool)
    .await
    .unwrap();
    assert_eq!(unscoped.0, None);
}

/// A-H23-4: a paused key answers 401 `key_paused` until resumed; a rolled key's new secret works at
/// once and its old one only for the overlap (none: refused at once; an hour: still accepted). Each
/// change is audited.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_key_pauses_resumes_and_rolls_with_an_overlap() {
    let Some(app) = app().await else { return };
    let mut owner = app.sign_in(&unique("keys-owner")).await;
    let workspace = team(&mut owner).await;
    let (status, issued) = owner
        .call(
            Method::POST,
            "/v1/account/api-keys",
            Some(json!({ "name": "ci", "scopes": ["teams:read"] })),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{issued}");
    let id = issued["id"].as_str().unwrap().to_owned();
    let first = issued["key"].as_str().unwrap().to_owned();
    let members = "/v1/teams/current/members";
    let with = |key: &str| {
        let mut robot = app.client();
        robot.bearer = Some(key.to_owned());
        robot
    };
    let (status, body) = with(&first).call(Method::GET, members, None).await;
    assert_eq!(status, StatusCode::OK, "{body}");

    // Paused: 401 `key_paused`, not an anonymous request; resumed: it works again.
    let (status, body) = owner
        .call(
            Method::POST,
            &format!("/v1/account/api-keys/{id}:pause"),
            None,
        )
        .await;
    assert_eq!(status, StatusCode::NO_CONTENT, "{body}");
    let (status, body) = with(&first).call(Method::GET, members, None).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED, "{body}");
    assert!(body.to_string().contains("key_paused"), "{body}");
    let (_, listed) = owner.call(Method::GET, "/v1/account/api-keys", None).await;
    let row = listed
        .as_array()
        .unwrap()
        .iter()
        .find(|k| k["id"] == id.as_str())
        .unwrap()
        .clone();
    assert!(row["paused_at"].is_string(), "{row}");
    let (status, _) = owner
        .call(
            Method::POST,
            &format!("/v1/account/api-keys/{id}:resume"),
            None,
        )
        .await;
    assert_eq!(status, StatusCode::NO_CONTENT);
    let (status, body) = with(&first).call(Method::GET, members, None).await;
    assert_eq!(status, StatusCode::OK, "{body}");

    // Rolled with an hour's overlap: both secrets work, the prefix stays.
    let (status, rolled) = owner
        .call(
            Method::POST,
            &format!("/v1/account/api-keys/{id}:roll"),
            Some(json!({ "overlap_minutes": 60 })),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{rolled}");
    let second = rolled["key"].as_str().unwrap().to_owned();
    assert_ne!(second, first);
    assert_eq!(rolled["prefix"], issued["prefix"], "{rolled}");
    for key in [&first, &second] {
        let (status, body) = with(key).call(Method::GET, members, None).await;
        assert_eq!(status, StatusCode::OK, "{body}");
    }
    // Rolled again with none: the secret it replaced stops at once.
    let (status, rolled) = owner
        .call(
            Method::POST,
            &format!("/v1/account/api-keys/{id}:roll"),
            Some(json!({ "overlap_minutes": 0 })),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{rolled}");
    let third = rolled["key"].as_str().unwrap().to_owned();
    // A secret that no longer resolves is no credential: this route answers an anonymous
    // caller 403 (`Access::require`), others 401.
    let refused =
        |status: StatusCode| matches!(status, StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN);
    let (status, _) = with(&second).call(Method::GET, members, None).await;
    assert!(refused(status), "{status}");
    let (status, _) = with(&first).call(Method::GET, members, None).await;
    assert!(refused(status), "two rolls back is long gone: {status}");
    let (status, body) = with(&third).call(Method::GET, members, None).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let (status, _) = owner
        .call(
            Method::POST,
            &format!("/v1/account/api-keys/{id}:roll"),
            Some(json!({ "overlap_minutes": 2000 })),
        )
        .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "at most a day");

    let actions: Vec<String> = sqlx::query_scalar(
        "SELECT action FROM one_audit WHERE workspace_id IS NULL AND target = $1 ORDER BY at, id",
    )
    .bind(format!("api_key:{id}"))
    .fetch_all(app.inspect())
    .await
    .unwrap();
    for action in ["api_key.paused", "api_key.resumed", "api_key.rolled"] {
        assert!(actions.iter().any(|a| a == action), "{action}: {actions:?}");
    }
    let _ = workspace;
}

/// Issues a personal key with `body` and answers a client that uses it.
async fn keyed_client(app: &App, owner: &mut Client, body: serde_json::Value) -> Client {
    let (status, issued) = owner
        .call(Method::POST, "/v1/account/api-keys", Some(body))
        .await;
    assert_eq!(status, StatusCode::CREATED, "{issued}");
    let mut robot = app.client();
    robot.bearer = Some(issued["key"].as_str().unwrap().to_owned());
    robot
}

/// A-H23-4: a key's limits narrow what its owner may do.
/// - A key restricted to one environment acts there, gets 403 elsewhere, lists only what is there,
///   and is refused every workspace-wide check.
/// - A key used from outside its networks gets 403 `address_not_allowed`.
/// - A key over its rate limit gets 429.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[allow(
    clippy::too_many_lines,
    reason = "three limits of one key model read best in one place"
)]
async fn a_keys_limits_narrow_what_its_owner_may_do() {
    let Some(app) = app().await else { return };
    let tag = ulid::Ulid::new().to_string().to_lowercase()[20..].to_owned();
    let mut owner = app.sign_in(&unique("limits-owner")).await;
    let _ = team(&mut owner).await;
    let (status, shop) = owner
        .call(
            Method::POST,
            "/v1/projects",
            Some(json!({ "name": format!("limits-{tag}"), "kind": "app" })),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{shop}");
    let slug = shop["slug"].as_str().unwrap().to_owned();
    let project_id = shop["id"].as_str().unwrap().to_owned();
    let mut resources = BTreeMap::new();
    for (environment, name) in [("production", "web"), ("development", "api")] {
        let (status, body) = owner
            .call(
                Method::POST,
                "/v1/resources",
                Some(
                    json!({ "project": slug, "environment": environment, "kind": "app",
                             "name": name, "spec": { "image": "ghcr.io/acme/shop:1.4" } }),
                ),
            )
            .await;
        assert_eq!(status, StatusCode::CREATED, "{body}");
        resources.insert(name, body["id"].as_str().unwrap().to_owned());
    }
    let (_, envs) = owner
        .call(
            Method::GET,
            &format!("/v1/resources/environments?project={slug}"),
            None,
        )
        .await;
    let development = ids_by_name(&envs)["development"].clone();

    // Restricted to the development environment.
    let mut ci = keyed_client(
        &app,
        &mut owner,
        json!({ "name": "ci", "restrict": [
        { "environment": development, "project": project_id }
    ] }),
    )
    .await;
    let (status, body) = ci
        .call(
            Method::GET,
            &format!("/v1/resources/{}", resources["api"]),
            None,
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let (status, body) = ci
        .call(
            Method::GET,
            &format!("/v1/resources/{}", resources["web"]),
            None,
        )
        .await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
    assert!(body.to_string().contains("restricted"), "{body}");
    let (status, listed) = ci
        .call(Method::GET, &format!("/v1/resources?project={slug}"), None)
        .await;
    assert_eq!(status, StatusCode::OK, "{listed}");
    assert_eq!(
        ids_by_name(&listed).keys().collect::<Vec<_>>(),
        ["api"],
        "{listed}"
    );
    let (status, body) = ci
        .call(Method::GET, "/v1/teams/current/members", None)
        .await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{body}");

    // A malformed restriction is refused at issue.
    let (status, body) = owner
        .call(
            Method::POST,
            "/v1/account/api-keys",
            Some(json!({ "name": "bad", "restrict": [{ "environment": development }] })),
        )
        .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");

    // From outside its networks: 403 `address_not_allowed`.
    let mut fenced = keyed_client(
        &app,
        &mut owner,
        json!({ "name": "fenced", "allowed_cidrs": ["10.255.255.0/24"] }),
    )
    .await;
    let (status, body) = fenced
        .call(Method::GET, "/v1/teams/current/members", None)
        .await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
    assert!(body.to_string().contains("address_not_allowed"), "{body}");

    // Over its rate limit: 429.
    let mut slow = keyed_client(
        &app,
        &mut owner,
        json!({ "name": "slow", "rate_limit_per_minute": 2 }),
    )
    .await;
    let mut statuses = Vec::new();
    for _ in 0..3 {
        let (status, _) = slow
            .call(Method::GET, "/v1/teams/current/members", None)
            .await;
        statuses.push(status);
    }
    assert_eq!(
        statuses,
        [
            StatusCode::OK,
            StatusCode::OK,
            StatusCode::TOO_MANY_REQUESTS
        ]
    );
}

/// Decision 14: `tokens.expiry_warn` warns of a key about to expire once per window (14, 7 and 1
/// days before), as `token.expiring` on its owner's topic, and records `expiry_warned_at`; a key
/// that enters the next window is warned of again.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_key_about_to_expire_is_warned_of_once_per_window() {
    let Some(app) = app().await else { return };
    let mut owner = app.sign_in(&unique("expiry-owner")).await;
    let _ = team(&mut owner).await;
    let (status, issued) = owner
        .call(
            Method::POST,
            "/v1/account/api-keys",
            Some(json!({ "name": "soon", "expires_in_days": 3 })),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{issued}");
    let id = issued["id"].as_str().unwrap().to_owned();
    let pool = app.inspect();
    let warnings = |id: String| async move {
        sqlx::query_scalar::<_, i64>(
            "SELECT count(*) FROM one_outbox
              WHERE event_type = 'token.expiring' AND data->>'key_id' = $1",
        )
        .bind(id)
        .fetch_one(pool)
        .await
        .unwrap()
    };

    super::run_job(&app, ever_one_plugin_account::EXPIRY_WARN_JOB).await;
    assert_eq!(
        warnings(id.clone()).await,
        1,
        "warned of in its 7-day window"
    );
    let warned: Option<time::OffsetDateTime> =
        sqlx::query_scalar("SELECT expiry_warned_at FROM one_api_keys WHERE id = $1")
            .bind(&id)
            .fetch_one(pool)
            .await
            .unwrap();
    assert!(warned.is_some());
    // The same window: no second warning.
    super::run_job(&app, ever_one_plugin_account::EXPIRY_WARN_JOB).await;
    assert_eq!(warnings(id.clone()).await, 1);
    // Six days later, in its last day: warned of again.
    sqlx::query(
        "UPDATE one_api_keys SET expires_at = now() + interval '12 hours',
                expiry_warned_at = now() - interval '6 days' WHERE id = $1",
    )
    .bind(&id)
    .execute(pool)
    .await
    .unwrap();
    super::run_job(&app, ever_one_plugin_account::EXPIRY_WARN_JOB).await;
    assert_eq!(warnings(id.clone()).await, 2, "warned of in its last day");
    let topic: String = sqlx::query_scalar(
        "SELECT topic FROM one_outbox WHERE event_type = 'token.expiring' AND data->>'key_id' = $1
          LIMIT 1",
    )
    .bind(&id)
    .fetch_one(pool)
    .await
    .unwrap();
    assert!(topic.starts_with("user:"), "{topic}");
}

/// A-H23-5, decisions 13 and 14: a service account is a guest of one team, managed by
/// `access:manage` holders; its deploy tokens print `oned_…`, live 365 days unless asked (730 at
/// most) and reach only what its role bindings name. It holds no session, keeps its `guest` role,
/// is never a builder, and deleting it stops its tokens and removes its bindings.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_service_account_acts_only_through_its_bindings() {
    let Some(app) = app().await else { return };
    let tag = ulid::Ulid::new().to_string().to_lowercase()[20..].to_owned();
    let mut owner = app.sign_in(&unique("sa-owner")).await;
    let workspace = team(&mut owner).await;
    let base = format!("/v1/teams/{workspace}/service-accounts");

    // A member neither lists nor creates them (`access:read` is an admin read).
    let mut member = join(&app, &mut owner, &unique("sa-member"), "member").await;
    let (status, body) = member.call(Method::GET, &base, None).await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
    let (status, body) = member
        .call(Method::POST, &base, Some(json!({ "name": "ci-shop" })))
        .await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{body}");

    let (status, body) = owner
        .call(Method::POST, &base, Some(json!({ "name": "CI shop" })))
        .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    let (status, created) = owner
        .call(Method::POST, &base, Some(json!({ "name": "ci-shop" })))
        .await;
    assert_eq!(status, StatusCode::CREATED, "{created}");
    let sa_id = created["id"].as_str().unwrap().to_owned();
    let (status, body) = owner
        .call(Method::POST, &base, Some(json!({ "name": "ci-shop" })))
        .await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");

    // Not in the member list, and its role stays `guest`.
    let (_, members) = owner
        .call(Method::GET, &format!("/v1/teams/{workspace}/members"), None)
        .await;
    assert!(!members.to_string().contains(&sa_id), "{members}");
    let (status, body) = owner
        .call(
            Method::PUT,
            &format!("/v1/teams/{workspace}/members/{sa_id}"),
            Some(json!({ "role": "admin" })),
        )
        .await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");

    // Tokens: `oned_…`, 365 days by default, 730 at most.
    let tokens = format!("{base}/ci-shop/tokens");
    let (status, body) = owner
        .call(
            Method::POST,
            &tokens,
            Some(json!({ "name": "deploy", "expires_in_days": 731 })),
        )
        .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    let (status, issued) = owner
        .call(Method::POST, &tokens, Some(json!({ "name": "deploy" })))
        .await;
    assert_eq!(status, StatusCode::CREATED, "{issued}");
    let key = issued["key"].as_str().unwrap().to_owned();
    let token_id = issued["id"].as_str().unwrap().to_owned();
    assert!(key.starts_with("oned_"), "a deploy token prints oned_");
    let expires = time::OffsetDateTime::parse(
        issued["expires_at"].as_str().unwrap(),
        &time::format_description::well_known::Rfc3339,
    )
    .unwrap();
    let lifetime = expires - time::OffsetDateTime::now_utc();
    assert!(
        (lifetime - time::Duration::days(365)).abs() < time::Duration::hours(1),
        "{lifetime}"
    );
    let (status, listed) = owner.call(Method::GET, &tokens, None).await;
    assert_eq!(status, StatusCode::OK, "{listed}");
    assert_eq!(listed[0]["kind"], "deploy", "{listed}");

    // A project with a resource; the token reaches it only once a binding names it.
    let (status, shop) = owner
        .call(
            Method::POST,
            "/v1/projects",
            Some(json!({ "name": format!("sa-{tag}"), "kind": "app" })),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{shop}");
    let slug = shop["slug"].as_str().unwrap().to_owned();
    let project_id = shop["id"].as_str().unwrap().to_owned();
    let (status, web) = owner
        .call(
            Method::POST,
            "/v1/resources",
            Some(
                json!({ "project": slug, "environment": "production", "kind": "app",
                         "name": "web", "spec": { "image": "ghcr.io/acme/shop:1.4" } }),
            ),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{web}");
    let web = web["id"].as_str().unwrap().to_owned();
    let robot = || {
        let mut client = app.client();
        client.bearer = Some(key.clone());
        client
    };
    let get_web = json!({ "input": { "resource": web } });
    let (status, body) = robot()
        .call(
            Method::POST,
            "/v1/actions/resources.get",
            Some(get_web.clone()),
        )
        .await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
    bind(
        &app,
        workspace,
        Subject::Account(sa_id.clone()),
        Grant::Preset(Preset::Developer),
        ScopeRef::Project(project_id.clone()),
        None,
    )
    .await;
    let (status, body) = robot()
        .call(
            Method::POST,
            "/v1/actions/resources.get",
            Some(get_web.clone()),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");

    // Never a builder, even with a developer binding: the owner and the member are the two.
    let authorizer = TenancyAuthorizer::new(app.inspect().clone(), Arc::new(catalog()));
    assert_eq!(authorizer.builder_count(workspace).await.unwrap(), 2);

    // No session: one written for it by hand never resolves.
    let sa_account: AccountId = sa_id.parse().unwrap();
    let session = {
        let mut conn = app.inspect().acquire().await.unwrap();
        ever_one_auth::sessions::create(
            &mut conn,
            sa_account,
            Some(workspace),
            ever_one_auth::sessions::Kind::account_wide("magic_link"),
            None,
            None,
            time::OffsetDateTime::now_utc(),
        )
        .await
        .unwrap()
    };
    let mut cookie = app.client();
    cookie
        .cookies
        .insert(ever_one_auth::cookies::SESSION.to_owned(), session.token);
    let (status, body) = cookie.call(Method::GET, "/v1/auth/me", None).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED, "{body}");

    // Paused through the team: 401 `key_paused`; resumed: it works again.
    let (status, body) = owner
        .call(Method::POST, &format!("{tokens}/{token_id}:pause"), None)
        .await;
    assert_eq!(status, StatusCode::NO_CONTENT, "{body}");
    let (status, body) = robot()
        .call(
            Method::POST,
            "/v1/actions/resources.get",
            Some(get_web.clone()),
        )
        .await;
    assert_eq!(status, StatusCode::UNAUTHORIZED, "{body}");
    assert!(body.to_string().contains("key_paused"), "{body}");
    let (status, body) = owner
        .call(
            Method::POST,
            "/v1/actions/access.tokens.resume",
            Some(json!({ "input": { "service_account": "ci-shop", "token_id": token_id } })),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let (status, body) = robot()
        .call(
            Method::POST,
            "/v1/actions/resources.get",
            Some(get_web.clone()),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let (status, body) = owner
        .call(
            Method::POST,
            "/v1/actions/access.service_accounts.list",
            Some(json!({ "input": {} })),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert!(body.to_string().contains("ci-shop"), "{body}");

    // Deleted: the token stops, the binding goes.
    let (status, body) = owner
        .call(Method::DELETE, &format!("{base}/ci-shop"), None)
        .await;
    assert_eq!(status, StatusCode::NO_CONTENT, "{body}");
    let (status, body) = robot()
        .call(Method::POST, "/v1/actions/resources.get", Some(get_web))
        .await;
    assert!(
        status == StatusCode::UNAUTHORIZED || status == StatusCode::FORBIDDEN,
        "{status} {body}"
    );
    let left: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM one_role_bindings WHERE workspace_id = $1 AND subject_id = $2",
    )
    .bind(workspace.to_string())
    .bind(&sa_id)
    .fetch_one(app.inspect())
    .await
    .unwrap();
    assert_eq!(left, 0);
    let (_, all) = owner.call(Method::GET, &base, None).await;
    assert_eq!(all, json!([]), "{all}");
    let audited: Vec<String> = sqlx::query_scalar(
        "SELECT action FROM one_audit WHERE workspace_id = $1 AND action LIKE 'access.%'
          ORDER BY at",
    )
    .bind(workspace.to_string())
    .fetch_all(app.inspect())
    .await
    .unwrap();
    for action in [
        "access.service_account_created",
        "access.token_created",
        "access.token_paused",
        "access.token_resumed",
        "access.service_account_deleted",
    ] {
        assert!(audited.iter().any(|a| a == action), "{action}: {audited:?}");
    }
}

/// A-H23-6, decision 16: a CI job's OIDC token that one of a service account's trust rules matches
/// is exchanged for a 15-minute `federated` key of the account; a wrong repository or ref, an
/// expired, forged or wrong-audience token is refused, and so is an issuer whose key URL is a
/// private address. The issuer is `oidc-fake` on the app's loopback port.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_ci_token_is_exchanged_for_a_short_key_when_a_rule_trusts_it() {
    let Some((app, base)) = super::sso::sso_app().await else {
        return;
    };
    let tag = ulid::Ulid::new().to_string().to_lowercase();
    let tenant = format!("ci-{tag}");
    let issuer = format!("{base}/oidc-fake/{tenant}");
    let mut owner = app.sign_in(&unique("fed-owner")).await;
    let workspace = team(&mut owner).await;
    let accounts = format!("/v1/teams/{workspace}/service-accounts");
    let (status, sa) = owner
        .call(Method::POST, &accounts, Some(json!({ "name": "ci-shop" })))
        .await;
    assert_eq!(status, StatusCode::CREATED, "{sa}");
    let sa_id = sa["id"].as_str().unwrap().to_owned();
    let rules = format!("{accounts}/ci-shop/federation");

    // A rule names the repository it trusts, and its issuer is a public URL.
    let (status, body) = owner
        .call(
            Method::POST,
            &rules,
            Some(json!({ "issuer": issuer, "claims": { "ref": "refs/heads/main" } })),
        )
        .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    let (status, body) = owner
        .call(
            Method::POST,
            &rules,
            Some(json!({ "issuer": "https://10.0.0.7", "claims": { "repository": "acme/shop" } })),
        )
        .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    let (status, rule) = owner
        .call(
            Method::POST,
            &rules,
            Some(json!({ "issuer": issuer, "audience": "one-ci",
                         "claims": { "repository": "acme/shop", "ref": "refs/heads/*" } })),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{rule}");
    // Without an audience, the token is for the installation's own URL.
    let (status, body) = owner
        .call(
            Method::POST,
            &rules,
            Some(json!({ "issuer": issuer, "claims": { "repository": "acme/web" } })),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    let (status, listed) = owner.call(Method::GET, &rules, None).await;
    assert_eq!(status, StatusCode::OK, "{listed}");
    assert_eq!(listed.as_array().map(Vec::len), Some(2), "{listed}");

    // Something for the key to reach.
    let (status, shop) = owner
        .call(
            Method::POST,
            "/v1/projects",
            Some(json!({ "name": format!("fed-{}", &tag[20..]), "kind": "app" })),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{shop}");
    let slug = shop["slug"].as_str().unwrap().to_owned();
    let (status, web) = owner
        .call(
            Method::POST,
            "/v1/resources",
            Some(
                json!({ "project": slug, "environment": "production", "kind": "app",
                         "name": "web", "spec": { "image": "ghcr.io/acme/shop:1.4" } }),
            ),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{web}");
    let get_web = json!({ "input": { "resource": web["id"] } });
    bind(
        &app,
        workspace,
        Subject::Account(sa_id.clone()),
        Grant::Preset(Preset::Developer),
        ScopeRef::Project(shop["id"].as_str().unwrap().to_owned()),
        None,
    )
    .await;

    let mint = |claims: serde_json::Value| {
        let app = &app;
        let tenant = tenant.clone();
        async move {
            let (status, body) = app
                .client()
                .call(
                    Method::POST,
                    &format!("/oidc-fake/{tenant}/mint"),
                    Some(json!({ "claims": claims })),
                )
                .await;
            assert_eq!(status, StatusCode::OK, "{body}");
            body["token"].as_str().unwrap().to_owned()
        }
    };
    let exchange = |token: String, account: &'static str| {
        let app = &app;
        async move {
            super::form_post(
                app,
                "/v1/teams/token-exchange",
                &format!(
                    "grant_type=urn:ietf:params:oauth:grant-type:token-exchange\
                     &subject_token_type=urn:ietf:params:oauth:token-type:jwt\
                     &subject_token={token}&team={workspace}&service_account={account}"
                ),
            )
            .await
        }
    };
    let good = json!({ "aud": "one-ci", "repository": "acme/shop", "ref": "refs/heads/main",
                       "sub": "repo:acme/shop:ref:refs/heads/main", "actor": "octo" });

    let (status, answer) = exchange(mint(good.clone()).await, "ci-shop").await;
    assert_eq!(status, StatusCode::OK, "{answer}");
    assert_eq!(answer["token_type"], "Bearer");
    assert_eq!(answer["expires_in"], 900);
    let key = answer["access_token"].as_str().unwrap().to_owned();
    let mut robot = app.client();
    robot.bearer = Some(key.clone());
    let (status, body) = robot
        .call(Method::POST, "/v1/actions/resources.get", Some(get_web))
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let (kind, minutes): (String, f64) = sqlx::query_as(
        "SELECT kind, extract(epoch FROM expires_at - now())::float8 / 60 FROM one_api_keys
          WHERE account_id = $1 AND kind = 'federated'",
    )
    .bind(&sa_id)
    .fetch_one(app.inspect())
    .await
    .unwrap();
    assert_eq!(kind, "federated");
    assert!((14.0..=15.0).contains(&minutes), "{minutes}");
    let audited: serde_json::Value = sqlx::query_scalar(
        "SELECT data FROM one_audit WHERE workspace_id = $1 AND action = 'access.token_exchanged'",
    )
    .bind(workspace.to_string())
    .fetch_one(app.inspect())
    .await
    .unwrap();
    assert_eq!(audited["claims"]["repository"], "acme/shop", "{audited}");
    assert_eq!(audited["claims"]["actor"], "octo", "{audited}");

    // The second rule: no audience, so the installation's URL.
    let web_claims = json!({ "aud": base, "repository": "acme/web" });
    let (status, answer) = exchange(mint(web_claims).await, "ci-shop").await;
    assert_eq!(status, StatusCode::OK, "{answer}");

    let now = time::OffsetDateTime::now_utc().unix_timestamp();
    let mut refusals = Vec::new();
    for (why, claims) in [
        (
            "a wrong repository",
            json!({ "aud": "one-ci", "repository": "evil/shop", "ref": "refs/heads/main" }),
        ),
        (
            "a wrong ref",
            json!({ "aud": "one-ci", "repository": "acme/shop", "ref": "refs/tags/v1" }),
        ),
        (
            "a wrong audience",
            json!({ "aud": "https://elsewhere.example", "repository": "acme/shop",
                    "ref": "refs/heads/main" }),
        ),
        (
            "an expired token",
            json!({ "aud": "one-ci", "repository": "acme/shop", "ref": "refs/heads/main",
                    "iat": now - 4000, "nbf": now - 4000, "exp": now - 3600 }),
        ),
    ] {
        let (status, answer) = exchange(mint(claims).await, "ci-shop").await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{why}: {answer}");
        assert_eq!(answer["error"], "invalid_grant", "{why}: {answer}");
        refusals.push(
            answer["error_description"]
                .as_str()
                .unwrap_or_default()
                .to_owned(),
        );
    }
    assert!(refusals[3].contains("expired"), "{refusals:?}");

    // Forged: a good token's claims under another token's signature.
    let token = mint(good.clone()).await;
    let other =
        mint(json!({ "aud": "one-ci", "repository": "acme/shop", "ref": "refs/heads/x" })).await;
    let forged = format!(
        "{}.{}",
        token.rsplit_once('.').unwrap().0,
        other.rsplit_once('.').unwrap().1
    );
    let (status, answer) = exchange(forged, "ci-shop").await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{answer}");
    assert!(
        answer["error_description"]
            .as_str()
            .unwrap_or_default()
            .contains("signature"),
        "{answer}"
    );
    // Another team's service account, or none: the same refusal.
    let (status, answer) = exchange(mint(good.clone()).await, "nobody").await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{answer}");
    let (status, answer) = super::form_post(
        &app,
        "/v1/teams/token-exchange",
        "grant_type=client_credentials&subject_token=x&subject_token_type=x&team=x&service_account=x",
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{answer}");
    assert_eq!(answer["error"], "unsupported_grant_type", "{answer}");

    // An issuer whose key URL is a private address: refused when the keys are fetched.
    let private = format!("ci-private-{tag}");
    let (status, body) = app
        .client()
        .call(
            Method::POST,
            &format!("/oidc-fake/{private}/knobs"),
            Some(json!({ "jwks_uri_override": "https://10.1.2.3/jwks" })),
        )
        .await;
    assert_eq!(status, StatusCode::NO_CONTENT, "{body}");
    let (status, body) = owner
        .call(
            Method::POST,
            &accounts,
            Some(json!({ "name": "ci-private" })),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    let (status, body) = owner
        .call(
            Method::POST,
            &format!("{accounts}/ci-private/federation"),
            Some(
                json!({ "issuer": format!("{base}/oidc-fake/{private}"), "audience": "one-ci",
                         "claims": { "repository": "acme/shop" } }),
            ),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    let (status, token) = app
        .client()
        .call(
            Method::POST,
            &format!("/oidc-fake/{private}/mint"),
            Some(json!({ "claims": { "aud": "one-ci", "repository": "acme/shop" } })),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{token}");
    let (status, answer) =
        exchange(token["token"].as_str().unwrap().to_owned(), "ci-private").await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{answer}");
    assert!(
        answer["error_description"]
            .as_str()
            .unwrap_or_default()
            .contains("private address"),
        "{answer}"
    );
}

/// Decision 27's binding routes: `access:manage` holders bind a member, a service account or a
/// group to a preset, level or custom role on a scope whose ancestors come from the catalog (a
/// wrong `project` in the request is ignored); nobody grants what they do not hold there; a
/// removed binding stops granting at once. Both changes are audited.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn bindings_are_made_and_removed_through_the_api() {
    let Some(app) = app().await else { return };
    let tag = ulid::Ulid::new().to_string().to_lowercase()[20..].to_owned();
    let mut owner = app.sign_in(&unique("bind-owner")).await;
    let workspace = team(&mut owner).await;
    let (status, shop) = owner
        .call(
            Method::POST,
            "/v1/projects",
            Some(json!({ "name": format!("bind-{tag}"), "kind": "app" })),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{shop}");
    let slug = shop["slug"].as_str().unwrap().to_owned();
    let project_id = shop["id"].as_str().unwrap().to_owned();
    let mut resources = BTreeMap::new();
    for (environment, name) in [("production", "web"), ("development", "api")] {
        let (status, body) = owner
            .call(
                Method::POST,
                "/v1/resources",
                Some(
                    json!({ "project": slug, "environment": environment, "kind": "app",
                             "name": name, "spec": { "image": "ghcr.io/acme/shop:1.4" } }),
                ),
            )
            .await;
        assert_eq!(status, StatusCode::CREATED, "{body}");
        resources.insert(name, body["id"].as_str().unwrap().to_owned());
    }
    let (_, envs) = owner
        .call(
            Method::GET,
            &format!("/v1/resources/environments?project={slug}"),
            None,
        )
        .await;
    let development = ids_by_name(&envs)["development"].clone();
    let guest_email = unique("bind-guest");
    let mut guest = join(&app, &mut owner, &guest_email, "guest").await;
    let guest_id = principal(&app, &guest_email)
        .await
        .account()
        .unwrap()
        .to_string();
    let get = |id: &str| json!({ "input": { "resource": id } });
    let base = format!("/v1/teams/{workspace}/bindings");

    // Bad requests: an unknown member, grant or scope.
    for (body, want) in [
        (
            json!({ "subject": { "account": "acc_00000000000000000000000000" },
                    "grant": { "preset": "developer" }, "scope": { "project": project_id } }),
            StatusCode::NOT_FOUND,
        ),
        (
            json!({ "subject": { "account": guest_id }, "grant": { "preset": "wizard" },
                    "scope": { "project": project_id } }),
            StatusCode::BAD_REQUEST,
        ),
        (
            json!({ "subject": { "account": guest_id }, "grant": { "preset": "developer" },
                    "scope": { "environment": "env_nope" } }),
            StatusCode::NOT_FOUND,
        ),
    ] {
        let (status, answer) = owner.call(Method::POST, &base, Some(body.clone())).await;
        assert_eq!(status, want, "{body}: {answer}");
    }

    // The guest on development; the request's wrong project is not what is stored.
    let (status, made) = owner
        .call(
            Method::POST,
            &base,
            Some(
                json!({ "subject": { "account": guest_id }, "grant": { "preset": "developer" },
                         "scope": { "environment": development, "project": "prj_wrong" } }),
            ),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{made}");
    assert_eq!(made["scope"]["project"], project_id.as_str(), "{made}");
    let binding = made["id"].as_str().unwrap().to_owned();
    let (status, body) = guest
        .call(
            Method::POST,
            "/v1/actions/resources.get",
            Some(get(&resources["api"])),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let (status, body) = guest
        .call(
            Method::POST,
            "/v1/actions/resources.get",
            Some(get(&resources["web"])),
        )
        .await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{body}");

    // A service account by name; the listing filters by subject.
    let (status, sa) = owner
        .call(
            Method::POST,
            &format!("/v1/teams/{workspace}/service-accounts"),
            Some(json!({ "name": "ci-web" })),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{sa}");
    let (status, body) = owner
        .call(
            Method::POST,
            &base,
            Some(json!({ "subject": { "service_account": "ci-web" },
                         "grant": { "level": "deploy" }, "scope": { "resource": resources["web"] } })),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    assert_eq!(body["subject"]["account"], sa["id"], "{body}");
    let (status, mine) = owner
        .call(Method::GET, &format!("{base}?subject={guest_id}"), None)
        .await;
    assert_eq!(status, StatusCode::OK, "{mine}");
    assert_eq!(mine.as_array().map(Vec::len), Some(1), "{mine}");
    let (status, all) = owner
        .call(
            Method::POST,
            "/v1/actions/access.bindings.list",
            Some(json!({ "input": {} })),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{all}");
    assert_eq!(all.as_array().map(Vec::len), Some(2), "{all}");

    // A custom role that may manage access but holds no hosting rights cannot hand them out.
    let (status, body) = owner
        .call(
            Method::PUT,
            &format!("/v1/teams/{workspace}/roles/access-clerk"),
            Some(json!({ "permissions": ["teams:read", "access:read", "access:manage"] })),
        )
        .await;
    assert_eq!(status, StatusCode::NO_CONTENT, "{body}");
    let mut clerk = join(&app, &mut owner, &unique("bind-clerk"), "access-clerk").await;
    let (status, body) = clerk
        .call(
            Method::POST,
            &base,
            Some(
                json!({ "subject": { "account": guest_id }, "grant": { "preset": "developer" },
                         "scope": { "project": project_id } }),
            ),
        )
        .await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
    assert!(body.to_string().contains("you cannot grant"), "{body}");

    // Removed: the guest loses development at once.
    let (status, body) = owner
        .call(Method::DELETE, &format!("{base}/{binding}"), None)
        .await;
    assert_eq!(status, StatusCode::NO_CONTENT, "{body}");
    let (status, body) = guest
        .call(
            Method::POST,
            "/v1/actions/resources.get",
            Some(get(&resources["api"])),
        )
        .await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
    let (status, _) = owner
        .call(Method::DELETE, &format!("{base}/{binding}"), None)
        .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    let audited: Vec<String> = sqlx::query_scalar(
        "SELECT action FROM one_audit WHERE workspace_id = $1 AND action LIKE 'access.binding%'",
    )
    .bind(workspace.to_string())
    .fetch_all(app.inspect())
    .await
    .unwrap();
    assert_eq!(
        audited
            .iter()
            .filter(|a| *a == "access.binding_created")
            .count(),
        2,
        "{audited:?}"
    );
    assert!(
        audited.iter().any(|a| a == "access.binding_deleted"),
        "{audited:?}"
    );
}

/// The groups an account is in, as `(group name, source)`.
async fn places_of(app: &App, account: &str) -> BTreeSet<(String, String)> {
    sqlx::query_as(
        "SELECT g.name, m.source FROM one_group_members m JOIN one_groups g ON g.id = m.group_id
          WHERE m.account_id = $1",
    )
    .bind(account)
    .fetch_all(app.inspect())
    .await
    .unwrap()
    .into_iter()
    .collect()
}

/// Decisions 8 and 27: groups are made, filled and removed through REST and the actions; a group's
/// binding reaches its members at once; nobody lets people into a group whose bindings grant what
/// they do not hold, nor maps it to an identity provider's group; deleting a group takes its
/// bindings; a team member who is removed leaves its groups and bindings.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn groups_are_made_filled_and_removed_through_the_api() {
    let Some(app) = app().await else { return };
    let tag = ulid::Ulid::new().to_string().to_lowercase()[20..].to_owned();
    let mut owner = app.sign_in(&unique("grp-owner")).await;
    let workspace = team(&mut owner).await;
    let (status, shop) = owner
        .call(
            Method::POST,
            "/v1/projects",
            Some(json!({ "name": format!("grp-{tag}"), "kind": "app" })),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{shop}");
    let slug = shop["slug"].as_str().unwrap().to_owned();
    let project_id = shop["id"].as_str().unwrap().to_owned();
    let (status, web) = owner
        .call(
            Method::POST,
            "/v1/resources",
            Some(
                json!({ "project": slug, "environment": "production", "kind": "app",
                         "name": "web", "spec": { "image": "ghcr.io/acme/shop:1.4" } }),
            ),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{web}");
    let get = json!({ "input": { "resource": web["id"] } });
    let guest_email = unique("grp-guest");
    let mut guest = join(&app, &mut owner, &guest_email, "guest").await;
    let guest_id = principal(&app, &guest_email)
        .await
        .account()
        .unwrap()
        .to_string();
    let base = format!("/v1/teams/{workspace}/groups");

    // A bad name, a group, the same name again.
    let (status, body) = owner
        .call(Method::POST, &base, Some(json!({ "name": "Leads" })))
        .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    let (status, leads) = owner
        .call(
            Method::POST,
            &base,
            Some(json!({ "name": "leads", "description": "Team leads" })),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{leads}");
    assert_eq!(leads["member_count"], 0, "{leads}");
    let leads_id = leads["id"].as_str().unwrap().to_owned();
    let (status, body) = owner
        .call(Method::POST, &base, Some(json!({ "name": "leads" })))
        .await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");

    // The group's binding reaches the guest once they are in it (the group named by name).
    let (status, body) = owner
        .call(
            Method::POST,
            &format!("/v1/teams/{workspace}/bindings"),
            Some(
                json!({ "subject": { "group": leads_id }, "grant": { "preset": "developer" },
                         "scope": { "project": project_id } }),
            ),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    let (status, body) = guest
        .call(Method::POST, "/v1/actions/resources.get", Some(get.clone()))
        .await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
    let (status, detail) = owner
        .call(
            Method::POST,
            &format!("{base}/leads/members"),
            Some(json!({ "account": guest_id })),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{detail}");
    assert_eq!(
        detail["members"][0]["account_id"],
        guest_id.as_str(),
        "{detail}"
    );
    assert_eq!(
        detail["members"][0]["sources"],
        json!(["manual"]),
        "{detail}"
    );
    let (status, body) = guest
        .call(Method::POST, "/v1/actions/resources.get", Some(get.clone()))
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let (status, body) = owner
        .call(
            Method::POST,
            &format!("{base}/leads/members"),
            Some(json!({ "group": leads_id })),
        )
        .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "groups are flat: {body}");

    // A clerk who may manage access but holds no hosting rights fills an empty group, not leads,
    // and cannot map leads to an identity provider's group either.
    let (status, body) = owner
        .call(
            Method::PUT,
            &format!("/v1/teams/{workspace}/roles/access-clerk"),
            Some(json!({ "permissions": ["teams:read", "access:read", "access:manage"] })),
        )
        .await;
    assert_eq!(status, StatusCode::NO_CONTENT, "{body}");
    let mut clerk = join(&app, &mut owner, &unique("grp-clerk"), "access-clerk").await;
    let (status, body) = clerk
        .call(
            Method::POST,
            "/v1/actions/access.groups.create",
            Some(json!({ "input": { "name": "readers" } })),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let (status, body) = clerk
        .call(
            Method::POST,
            "/v1/actions/access.groups.add_member",
            Some(json!({ "input": { "group": "readers", "account": guest_id } })),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let (status, body) = clerk
        .call(
            Method::POST,
            &format!("{base}/{leads_id}/members"),
            Some(json!({ "account": guest_id })),
        )
        .await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
    assert!(body.to_string().contains("you cannot grant"), "{body}");
    let (status, body) = clerk
        .call(
            Method::PATCH,
            &format!("{base}/leads"),
            Some(json!({ "sso_group": "eng-leads" })),
        )
        .await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
    let (status, body) = owner
        .call(
            Method::PATCH,
            &format!("{base}/leads"),
            Some(json!({ "sso_group": "eng-leads", "description": null })),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["sso_group"], "eng-leads", "{body}");
    assert!(body["description"].is_null(), "{body}");
    let (status, all) = owner.call(Method::GET, &base, None).await;
    assert_eq!(status, StatusCode::OK, "{all}");
    let names: Vec<_> = all
        .as_array()
        .unwrap()
        .iter()
        .map(|g| (g["name"].as_str().unwrap(), g["member_count"].as_i64()))
        .collect();
    assert_eq!(
        names,
        vec![("leads", Some(1)), ("readers", Some(1))],
        "{all}"
    );
    let (status, one) = owner
        .call(
            Method::POST,
            "/v1/actions/access.groups.list",
            Some(json!({ "input": { "group": "leads" } })),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{one}");
    assert_eq!(one["members"].as_array().map(Vec::len), Some(1), "{one}");

    // Out of leads, the guest loses web at once; out again is not found.
    let leave = format!("{base}/leads/members/{guest_id}");
    let (status, body) = owner.call(Method::DELETE, &leave, None).await;
    assert_eq!(status, StatusCode::NO_CONTENT, "{body}");
    let (status, body) = guest
        .call(Method::POST, "/v1/actions/resources.get", Some(get.clone()))
        .await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
    let (status, _) = owner.call(Method::DELETE, &leave, None).await;
    assert_eq!(status, StatusCode::NOT_FOUND);

    // Deleting the group takes its binding.
    let (status, body) = owner
        .call(
            Method::POST,
            &format!("{base}/leads/members"),
            Some(json!({ "account": guest_id })),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let (status, body) = owner
        .call(Method::DELETE, &format!("{base}/leads"), None)
        .await;
    assert_eq!(status, StatusCode::NO_CONTENT, "{body}");
    let (status, body) = guest
        .call(Method::POST, "/v1/actions/resources.get", Some(get.clone()))
        .await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
    let left: i64 =
        sqlx::query_scalar("SELECT count(*) FROM one_role_bindings WHERE subject_id = $1")
            .bind(&leads_id)
            .fetch_one(app.inspect())
            .await
            .unwrap();
    assert_eq!(left, 0);
    let (status, _) = owner
        .call(Method::GET, &format!("{base}/{leads_id}"), None)
        .await;
    assert_eq!(status, StatusCode::NOT_FOUND);

    // A member removed from the team leaves its groups and its bindings.
    let (status, body) = owner
        .call(
            Method::POST,
            &format!("/v1/teams/{workspace}/bindings"),
            Some(
                json!({ "subject": { "account": guest_id }, "grant": { "preset": "viewer" },
                         "scope": { "project": project_id } }),
            ),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    assert_eq!(places_of(&app, &guest_id).await.len(), 1);
    let (status, body) = owner
        .call(
            Method::DELETE,
            &format!("/v1/teams/{workspace}/members/{guest_id}"),
            None,
        )
        .await;
    assert_eq!(status, StatusCode::NO_CONTENT, "{body}");
    assert!(places_of(&app, &guest_id).await.is_empty());
    let bound: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM one_role_bindings WHERE workspace_id = $1 AND subject_id = $2",
    )
    .bind(workspace.to_string())
    .bind(&guest_id)
    .fetch_one(app.inspect())
    .await
    .unwrap();
    assert_eq!(bound, 0);

    // At most 200 groups in a team.
    sqlx::query(
        "INSERT INTO one_groups (id, workspace_id, name, created_by)
         SELECT 'grp_fill' || $2 || n, $1, 'fill-' || n, 'acc_test' FROM generate_series(1, 198) n",
    )
    .bind(workspace.to_string())
    .bind(&tag)
    .execute(app.inspect())
    .await
    .unwrap();
    let (status, body) = owner
        .call(Method::POST, &base, Some(json!({ "name": "last" })))
        .await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    let (status, body) = owner
        .call(Method::POST, &base, Some(json!({ "name": "over" })))
        .await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");

    let audited: BTreeSet<String> = sqlx::query_scalar(
        "SELECT action FROM one_audit WHERE workspace_id = $1 AND action LIKE 'access.group%'",
    )
    .bind(workspace.to_string())
    .fetch_all(app.inspect())
    .await
    .unwrap()
    .into_iter()
    .collect();
    for action in [
        "access.group_created",
        "access.group_updated",
        "access.group_member_added",
        "access.group_member_removed",
        "access.group_deleted",
    ] {
        assert!(audited.contains(action), "{action}: {audited:?}");
    }
}

/// Makes a signed-in person elevated staff with every scope (as `staff_grant_credit_and_hold_a_team`
/// does); their account id.
async fn elevated_staff(app: &App, client: &mut Client) -> String {
    let (_, me) = client.call(Method::GET, "/v1/auth/me", None).await;
    let account = me["account"]["id"].as_str().unwrap().to_owned();
    sqlx::query(
        "INSERT INTO p_admin.staff (account_id, scopes, created_by) VALUES ($1, $2, 'e2e')",
    )
    .bind(&account)
    .bind(ever_one_plugin_admin::SCOPES.map(str::to_owned).to_vec())
    .execute(app.inspect())
    .await
    .unwrap();
    let (_, enrolled) = client
        .call(Method::POST, "/v1/admin/totp/enroll", Some(json!({})))
        .await;
    let secret =
        ever_one_plugin_admin::totp::base32_decode(enrolled["secret"].as_str().unwrap()).unwrap();
    let now = time::OffsetDateTime::now_utc().unix_timestamp();
    let code = ever_one_plugin_admin::totp::code_at(&secret, now / 30, 6);
    let (status, body) = client
        .call(
            Method::POST,
            "/v1/admin/totp/confirm",
            Some(json!({ "code": code })),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    account
}

/// A-H23-14 (decision 25): elevated staff ask, an owner approves; staff then reach the grant's
/// projects and nothing else of the team, every entry they write names the grant, and a revocation
/// ends it at once. Without a live grant staff get 404 like anyone.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn support_access_is_asked_approved_audited_and_revoked() {
    let Some(app) = app().await else { return };
    let tag = ulid::Ulid::new().to_string().to_lowercase()[20..].to_owned();
    let mut owner = app.sign_in(&unique("sup-owner")).await;
    let workspace = team(&mut owner).await;
    let mut made = BTreeMap::new();
    for name in ["shop", "other"] {
        let (status, project) = owner
            .call(
                Method::POST,
                "/v1/projects",
                Some(json!({ "name": format!("sup-{name}-{tag}"), "kind": "app" })),
            )
            .await;
        assert_eq!(status, StatusCode::CREATED, "{project}");
        let slug = project["slug"].as_str().unwrap().to_owned();
        let (status, resource) = owner
            .call(
                Method::POST,
                "/v1/resources",
                Some(
                    json!({ "project": slug, "environment": "development", "kind": "app",
                             "name": "api", "spec": { "image": "ghcr.io/acme/shop:1.4" } }),
                ),
            )
            .await;
        assert_eq!(status, StatusCode::CREATED, "{resource}");
        made.insert(
            name,
            (
                project["id"].as_str().unwrap().to_owned(),
                resource["id"].as_str().unwrap().to_owned(),
            ),
        );
    }
    let (shop, shop_api) = made["shop"].clone();
    let (_, other_api) = made["other"].clone();
    let get = |id: &str| json!({ "input": { "resource": id } });
    let base = format!("/v1/teams/{workspace}/support-grants");
    let ask = json!({ "projects": [shop], "level": "operator",
                      "reason": "ticket 4711: the api deploy is stuck", "hours": 24 });

    // Someone who is not staff: the route does not exist for them.
    let mut ada = app.sign_in(&unique("sup-ada")).await;
    let (status, body) = ada.call(Method::POST, &base, Some(ask.clone())).await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{body}");

    // Sam is elevated staff, but no member: without a grant the team answers 404.
    let mut sam = app.sign_in(&unique("sup-staff")).await;
    let sam_id = elevated_staff(&app, &mut sam).await;
    let switch = json!({ "workspace_id": workspace.to_string() });
    let (status, body) = sam
        .call(Method::POST, "/v1/teams/switch", Some(switch.clone()))
        .await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{body}");

    // Bad requests.
    for (bad, want) in [
        (json!({ "level": "admin" }), StatusCode::BAD_REQUEST),
        (json!({ "hours": 100 }), StatusCode::BAD_REQUEST),
        (json!({ "reason": "help" }), StatusCode::BAD_REQUEST),
        (json!({ "projects": ["prj_nope"] }), StatusCode::NOT_FOUND),
    ] {
        let mut body = ask.clone();
        for (k, v) in bad.as_object().unwrap() {
            body[k] = v.clone();
        }
        let (status, answer) = sam.call(Method::POST, &base, Some(body.clone())).await;
        assert_eq!(status, want, "{body}: {answer}");
    }

    // Sam asks; asking again while waiting is a conflict.
    let (status, asked) = sam.call(Method::POST, &base, Some(ask.clone())).await;
    assert_eq!(status, StatusCode::CREATED, "{asked}");
    assert_eq!(asked["status"], "requested", "{asked}");
    assert_eq!(asked["projects"], json!([shop]), "{asked}");
    let id = asked["id"].as_str().unwrap().to_owned();
    let (status, body) = sam.call(Method::POST, &base, Some(ask.clone())).await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    let (status, body) = sam
        .call(Method::POST, "/v1/teams/switch", Some(switch.clone()))
        .await;
    assert_eq!(
        status,
        StatusCode::NOT_FOUND,
        "a request is no grant: {body}"
    );

    // An admin of the team does not decide; an owner does.
    let mut admin = join(&app, &mut owner, &unique("sup-admin"), "admin").await;
    let (status, body) = admin
        .call(Method::POST, &format!("{base}/{id}:approve"), None)
        .await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
    let (status, listed) = admin.call(Method::GET, &base, None).await;
    assert_eq!(status, StatusCode::OK, "{listed}");
    assert_eq!(listed[0]["id"], id.as_str(), "{listed}");
    let (status, approved) = owner
        .call(Method::POST, &format!("{base}/{id}:approve"), None)
        .await;
    assert_eq!(status, StatusCode::OK, "{approved}");
    assert_eq!(approved["status"], "approved", "{approved}");
    assert!(approved["expires_at"].is_string(), "{approved}");
    let (status, body) = owner
        .call(Method::POST, &format!("{base}/{id}:approve"), None)
        .await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");

    // Sam works in the team: the granted project only, nothing of the team itself.
    let (status, body) = sam
        .call(Method::POST, "/v1/teams/switch", Some(switch.clone()))
        .await;
    assert_eq!(status, StatusCode::NO_CONTENT, "{body}");
    let (status, body) = sam
        .call(
            Method::POST,
            "/v1/actions/resources.get",
            Some(get(&shop_api)),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let (status, body) = sam
        .call(
            Method::POST,
            "/v1/actions/resources.get",
            Some(get(&other_api)),
        )
        .await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
    let (status, body) = sam
        .call(Method::GET, &format!("/v1/teams/{workspace}/members"), None)
        .await;
    assert_eq!(status, StatusCode::FORBIDDEN, "no team token: {body}");

    // What Sam changes is recorded with the grant; the owner's own entries are not.
    let (status, body) = sam
        .call(
            Method::POST,
            "/v1/actions/resources.update",
            Some(json!({ "input": { "resource": shop_api, "labels": { "support": "4711" } } })),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let tagged: Vec<(String, String)> = sqlx::query_as(
        "SELECT action, actor->>'account' FROM one_audit
          WHERE workspace_id = $1 AND support_grant_id = $2",
    )
    .bind(workspace.to_string())
    .bind(&id)
    .fetch_all(app.inspect())
    .await
    .unwrap();
    assert!(
        tagged
            .iter()
            .any(|(action, who)| action == "resource.updated" && *who == sam_id),
        "{tagged:?}"
    );
    assert!(tagged.iter().all(|(_, who)| *who == sam_id), "{tagged:?}");

    // The owner revokes: Sam loses the project at once, and the team again.
    let (status, revoked) = owner
        .call(Method::POST, &format!("{base}/{id}:revoke"), None)
        .await;
    assert_eq!(status, StatusCode::OK, "{revoked}");
    assert_eq!(revoked["status"], "revoked", "{revoked}");
    let (status, body) = sam
        .call(
            Method::POST,
            "/v1/actions/resources.get",
            Some(get(&shop_api)),
        )
        .await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
    let left: i64 =
        sqlx::query_scalar("SELECT count(*) FROM one_role_bindings WHERE support_grant_id = $1")
            .bind(&id)
            .fetch_one(app.inspect())
            .await
            .unwrap();
    assert_eq!(left, 0);

    // A second request is rejected; one approved and past its end reads `expired` and admits
    // nothing.
    let (status, again) = sam.call(Method::POST, &base, Some(ask.clone())).await;
    assert_eq!(status, StatusCode::CREATED, "{again}");
    let second = again["id"].as_str().unwrap().to_owned();
    let (status, body) = owner
        .call(
            Method::POST,
            "/v1/actions/access.support.reject",
            Some(json!({ "input": { "grant_id": second } })),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["status"], "rejected", "{body}");
    let (status, third) = sam.call(Method::POST, &base, Some(ask.clone())).await;
    assert_eq!(status, StatusCode::CREATED, "{third}");
    let third = third["id"].as_str().unwrap().to_owned();
    let (status, body) = owner
        .call(Method::POST, &format!("{base}/{third}:approve"), None)
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    sqlx::query(
        "UPDATE one_support_grants SET expires_at = now() - interval '1 minute' WHERE id = $1",
    )
    .bind(&third)
    .execute(app.inspect())
    .await
    .unwrap();
    sqlx::query(
        "UPDATE one_role_bindings SET expires_at = now() - interval '1 minute'
          WHERE support_grant_id = $1",
    )
    .bind(&third)
    .execute(app.inspect())
    .await
    .unwrap();
    let (status, body) = sam
        .call(
            Method::POST,
            "/v1/actions/resources.get",
            Some(get(&shop_api)),
        )
        .await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
    let (status, listed) = owner
        .call(
            Method::POST,
            "/v1/actions/access.support.list",
            Some(json!({ "input": {} })),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{listed}");
    let ended: BTreeMap<String, String> = listed
        .as_array()
        .unwrap()
        .iter()
        .map(|g| {
            (
                g["id"].as_str().unwrap().to_owned(),
                g["status"].as_str().unwrap().to_owned(),
            )
        })
        .collect();
    assert_eq!(ended[&id], "revoked");
    assert_eq!(ended[&second], "rejected");
    assert_eq!(ended[&third], "expired");

    let decided: BTreeSet<String> = sqlx::query_scalar(
        "SELECT action FROM one_audit WHERE workspace_id = $1 AND action LIKE 'support.%'",
    )
    .bind(workspace.to_string())
    .fetch_all(app.inspect())
    .await
    .unwrap()
    .into_iter()
    .collect();
    for action in [
        "support.requested",
        "support.approved",
        "support.rejected",
        "support.revoked",
    ] {
        assert!(decided.contains(action), "{action}: {decided:?}");
    }
}

/// One page of the team's audit log as `client` reads it.
async fn read(
    client: &mut Client,
    workspace: WorkspaceId,
    query: &str,
) -> (StatusCode, serde_json::Value) {
    client
        .call(
            Method::GET,
            &format!("/v1/teams/{workspace}/audit?{query}"),
            None,
        )
        .await
}

/// Decision 23: the audit log filters by action prefix, scope, source, actor and time, pages both
/// ways by id, answers `audit.list` alike, and a reader through a binding (`view-sensitive` on one
/// project) sees that project's rows only. A guest without a binding gets 404, as on every route; a
/// member without `audit:read`, 403.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_audit_log_filters_pages_and_answers_scoped_readers() {
    let Some(app) = app().await else { return };
    let tag = ulid::Ulid::new().to_string().to_lowercase()[20..].to_owned();
    let start = time::OffsetDateTime::now_utc() - time::Duration::seconds(5);
    let mut owner = app.sign_in(&unique("log-owner")).await;
    let workspace = team(&mut owner).await;
    let (_, me) = owner.call(Method::GET, "/v1/auth/me", None).await;
    let owner_id = me["account"]["id"].as_str().unwrap().to_owned();
    let mut made = BTreeMap::new();
    for name in ["shop", "other"] {
        let (status, project) = owner
            .call(
                Method::POST,
                "/v1/projects",
                Some(json!({ "name": format!("log-{name}-{tag}"), "kind": "app" })),
            )
            .await;
        assert_eq!(status, StatusCode::CREATED, "{project}");
        let slug = project["slug"].as_str().unwrap().to_owned();
        let (status, resource) = owner
            .call(
                Method::POST,
                "/v1/resources",
                Some(
                    json!({ "project": slug, "environment": "development", "kind": "app",
                             "name": "api", "spec": { "image": "ghcr.io/acme/shop:1.4" } }),
                ),
            )
            .await;
        assert_eq!(status, StatusCode::CREATED, "{resource}");
        let resource = resource["id"].as_str().unwrap().to_owned();
        for n in 0..3 {
            let (status, body) = owner
                .call(
                    Method::PATCH,
                    &format!("/v1/resources/{resource}"),
                    Some(json!({ "labels": { "n": n.to_string() } })),
                )
                .await;
            assert_eq!(status, StatusCode::OK, "{body}");
        }
        made.insert(name, (project["id"].as_str().unwrap().to_owned(), resource));
    }
    let (shop, shop_api) = made["shop"].clone();
    let (other, _) = made["other"].clone();
    let ids = |list: &serde_json::Value| -> Vec<String> {
        list.as_array()
            .unwrap()
            .iter()
            .map(|e| e["id"].as_str().unwrap().to_owned())
            .collect()
    };

    // An action prefix, both projects; each row names its scope and came from the console.
    let (status, updated) = read(&mut owner, workspace, "action=resource.updated").await;
    assert_eq!(status, StatusCode::OK, "{updated}");
    let rows = updated.as_array().unwrap();
    assert_eq!(rows.len(), 6, "{updated}");
    assert!(
        rows.iter()
            .all(|r| r["action"] == "resource.updated" && r["source"] == "console")
    );
    let projects: BTreeSet<&str> = rows
        .iter()
        .filter_map(|r| r["project_id"].as_str())
        .collect();
    assert_eq!(projects, BTreeSet::from([shop.as_str(), other.as_str()]));

    // One project, one resource; the actor; time.
    let (_, only_shop) = read(&mut owner, workspace, &format!("project={shop}")).await;
    assert_ne!(
        only_shop.as_array().unwrap().as_slice(),
        [] as [serde_json::Value; 0]
    );
    assert!(
        only_shop
            .as_array()
            .unwrap()
            .iter()
            .all(|r| r["project_id"] == shop.as_str())
    );
    let (_, one) = read(
        &mut owner,
        workspace,
        &format!("resource={shop_api}&action=resource."),
    )
    .await;
    assert!(
        one.as_array()
            .unwrap()
            .iter()
            .all(|r| r["resource_id"] == shop_api.as_str())
    );
    assert!(one.as_array().unwrap().len() >= 3, "{one}");
    let (_, by_owner) = read(
        &mut owner,
        workspace,
        &format!("actor={owner_id}&action=resource.updated"),
    )
    .await;
    assert_eq!(by_owner.as_array().unwrap().len(), 6, "{by_owner}");
    let (_, by_system) = read(
        &mut owner,
        workspace,
        "actor=system&action=resource.updated",
    )
    .await;
    assert_eq!(by_system, json!([]));
    let before_start = (start - time::Duration::hours(1))
        .format(&time::format_description::well_known::Rfc3339)
        .unwrap();
    let start_text = start
        .format(&time::format_description::well_known::Rfc3339)
        .unwrap();
    let (_, earlier) = read(
        &mut owner,
        workspace,
        &format!("from={before_start}&to={start_text}"),
    )
    .await;
    assert_eq!(earlier, json!([]));
    let (_, since) = read(
        &mut owner,
        workspace,
        &format!("from={start_text}&action=resource.updated"),
    )
    .await;
    assert_eq!(since.as_array().unwrap().len(), 6);

    // Pages: newest first with `before`, oldest first with `after`.
    let all = ids(&updated);
    let (_, first) = read(&mut owner, workspace, "action=resource.updated&limit=2").await;
    assert_eq!(ids(&first), all[..2]);
    let (_, second) = read(
        &mut owner,
        workspace,
        &format!("action=resource.updated&limit=2&before={}", all[1]),
    )
    .await;
    assert_eq!(ids(&second), all[2..4]);
    let (_, tail) = read(
        &mut owner,
        workspace,
        &format!("action=resource.updated&after={}", all[3]),
    )
    .await;
    assert_eq!(
        ids(&tail),
        vec![all[2].clone(), all[1].clone(), all[0].clone()]
    );

    // Refused filters.
    for bad in [
        "source=email",
        "action=resource%25",
        "from=yesterday",
        "limit=101",
        "before=a&after=b",
        "colour=red",
    ] {
        let (status, body) = read(&mut owner, workspace, bad).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{bad}: {body}");
    }

    // The action answers alike, with the next page's cursor.
    let (status, listed) = owner
        .call(
            Method::POST,
            "/v1/actions/audit.list",
            Some(json!({ "input": { "action": "resource.updated", "limit": 2 } })),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{listed}");
    assert_eq!(ids(&listed["entries"]), all[..2]);
    assert_eq!(listed["next"], all[1].as_str());

    // A guest with `view-sensitive` on the shop reads the shop's rows and nothing else; a guest
    // without it, and a member (no `audit:read`), get 403.
    let mut dana = join(&app, &mut owner, &unique("log-dana"), "guest").await;
    let (_, dana_me) = dana.call(Method::GET, "/v1/auth/me", None).await;
    let (status, body) = owner
        .call(
            Method::POST,
            &format!("/v1/teams/{workspace}/bindings"),
            Some(json!({ "subject": { "account": dana_me["account"]["id"] },
                         "grant": { "level": "view-sensitive" }, "scope": { "project": shop } })),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    let (status, seen) = read(&mut dana, workspace, "").await;
    assert_eq!(status, StatusCode::OK, "{seen}");
    let seen = seen.as_array().unwrap();
    assert!(seen.len() >= 3, "{seen:?}");
    assert!(
        seen.iter().all(|r| r["project_id"] == shop.as_str()),
        "{seen:?}"
    );
    let (_, theirs) = read(&mut dana, workspace, &format!("project={other}")).await;
    assert_eq!(theirs, json!([]));
    let mut lee = join(&app, &mut owner, &unique("log-lee"), "guest").await;
    let (status, body) = read(&mut lee, workspace, "").await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
    let mut max = join(&app, &mut owner, &unique("log-max"), "member").await;
    let (status, body) = read(&mut max, workspace, "").await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
}

/// The lines of a JSON lines export.
fn json_lines(body: &[u8]) -> Vec<serde_json::Value> {
    std::str::from_utf8(body)
        .unwrap()
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect()
}

/// Decision 24, A-H23-11: an export streams exactly the rows the log reads for the same filters,
/// oldest first, as JSON lines or CSV; `audit.export` answers them a page at a time; each export is
/// audited and counted (30 an hour). Every change a request makes records the request's id (the
/// `x-request-id` it answered) and the caller's network. Without `audit:export`: 403 for a member,
/// 404 for a guest.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_audit_export_streams_what_the_log_reads_and_is_counted() {
    let Some(app) = app().await else { return };
    let tag = ulid::Ulid::new().to_string().to_lowercase()[20..].to_owned();
    let mut owner = app.sign_in(&unique("export-owner")).await;
    let workspace = team(&mut owner).await;
    let (status, project) = owner
        .call(
            Method::POST,
            "/v1/projects",
            Some(json!({ "name": format!("export-{tag}"), "kind": "app" })),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{project}");
    let (status, resource) = owner
        .call(
            Method::POST,
            "/v1/resources",
            Some(
                json!({ "project": project["slug"], "environment": "development", "kind": "app",
                         "name": "api", "spec": { "image": "ghcr.io/acme/shop:1.4" } }),
            ),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{resource}");
    let resource = resource["id"].as_str().unwrap().to_owned();
    let mut requests = BTreeSet::new();
    for n in 0..3 {
        let (status, headers, _) = owner
            .call_raw(
                Method::PATCH,
                &format!("/v1/resources/{resource}"),
                Some(json!({ "labels": { "n": n.to_string() } })),
            )
            .await;
        assert_eq!(status, StatusCode::OK);
        let id = headers["x-request-id"].to_str().unwrap().to_owned();
        assert!(id.starts_with("req_"), "{id}");
        requests.insert(id);
    }
    assert_eq!(requests.len(), 3, "each request has its own id");

    // The log reads each change with the request that made it and the caller's network.
    let base = format!("/v1/teams/{workspace}/audit");
    let (status, logged) = read(&mut owner, workspace, "action=resource.updated").await;
    assert_eq!(status, StatusCode::OK, "{logged}");
    let rows = logged.as_array().unwrap().clone();
    assert_eq!(rows.len(), 3, "{logged}");
    let recorded: BTreeSet<String> = rows
        .iter()
        .map(|r| r["request_id"].as_str().unwrap().to_owned())
        .collect();
    assert_eq!(recorded, requests);
    assert!(
        rows.iter().all(|r| r["client_net"]
            .as_str()
            .is_some_and(|n| n.ends_with(".0/24"))),
        "{logged}"
    );

    // JSON lines: the same rows, oldest first, exactly as the log reads them.
    let (status, headers, body) = owner
        .call_raw(
            Method::GET,
            &format!("{base}/export?action=resource.updated"),
            None,
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{}", String::from_utf8_lossy(&body));
    assert_eq!(headers["content-type"], "application/x-ndjson");
    assert!(
        headers["content-disposition"]
            .to_str()
            .unwrap()
            .starts_with("attachment; filename=\"audit-"),
    );
    let exported = json_lines(&body);
    let oldest_first: Vec<serde_json::Value> = rows.iter().rev().cloned().collect();
    assert_eq!(exported, oldest_first);

    // CSV: a header, then a line for each row.
    let (status, headers, body) = owner
        .call_raw(
            Method::GET,
            &format!("{base}/export?format=csv&action=resource.updated&resource={resource}"),
            None,
        )
        .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(headers["content-type"], "text/csv; charset=utf-8");
    let text = String::from_utf8(body).unwrap();
    let lines: Vec<&str> = text.split("\r\n").filter(|l| !l.is_empty()).collect();
    assert_eq!(lines.len(), 4, "{text}");
    assert!(lines[0].starts_with("id,at,actor,action,"), "{text}");
    assert!(
        lines[1].starts_with(&format!("\"{}\",", oldest_first[0]["id"].as_str().unwrap())),
        "{text}"
    );

    // Each export is audited with its format and filters.
    let (_, audited) = read(&mut owner, workspace, "action=audit.exported").await;
    let audited = audited.as_array().unwrap();
    assert_eq!(audited.len(), 2, "{audited:?}");
    assert_eq!(audited[0]["data"]["format"], "csv");
    assert_eq!(audited[0]["data"]["filter"]["resource"], resource.as_str());
    assert_eq!(audited[1]["data"]["format"], "jsonl");
    assert_eq!(
        audited[1]["data"]["filter"],
        json!({ "action": "resource.updated" })
    );

    // The action answers a page at a time, continued with `next`.
    let (status, first) = owner
        .call(
            Method::POST,
            "/v1/actions/audit.export",
            Some(json!({ "input": { "action": "resource.updated", "limit": 2 } })),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{first}");
    assert_eq!(first["count"], 2);
    assert_eq!(first["next"], oldest_first[1]["id"]);
    let page = json_lines(first["content"].as_str().unwrap().as_bytes());
    assert_eq!(page, oldest_first[..2]);
    let (status, rest) = owner
        .call(
            Method::POST,
            "/v1/actions/audit.export",
            Some(json!({ "input": { "action": "resource.updated", "after": first["next"] } })),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{rest}");
    assert_eq!(rest["count"], 1);
    assert_eq!(rest["next"], serde_json::Value::Null);

    // Refused before anything is counted.
    for bad in ["format=xml", "limit=5", "before=01j", "source=email"] {
        let (status, _, body) = owner
            .call_raw(Method::GET, &format!("{base}/export?{bad}"), None)
            .await;
        assert_eq!(
            status,
            StatusCode::BAD_REQUEST,
            "{bad}: {}",
            String::from_utf8_lossy(&body)
        );
    }
    let mut max = join(&app, &mut owner, &unique("export-max"), "member").await;
    let (status, _, _) = max
        .call_raw(Method::GET, &format!("{base}/export"), None)
        .await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    let mut lee = join(&app, &mut owner, &unique("export-lee"), "guest").await;
    let (status, _, _) = lee
        .call_raw(Method::GET, &format!("{base}/export"), None)
        .await;
    assert_eq!(status, StatusCode::NOT_FOUND);

    // Four exports so far; the 31st in the hour is refused.
    for _ in 4..30 {
        let (status, _, _) = owner
            .call_raw(Method::GET, &format!("{base}/export?action=team."), None)
            .await;
        assert_eq!(status, StatusCode::OK);
    }
    let (status, _, _) = owner
        .call_raw(Method::GET, &format!("{base}/export?action=team."), None)
        .await;
    assert_eq!(status, StatusCode::TOO_MANY_REQUESTS);
}

/// The JSON lines of a `.jsonl.zst` object.
fn unzstd_lines(bytes: &[u8]) -> Vec<serde_json::Value> {
    use std::io::Read as _;
    let mut text = String::new();
    ruzstd::decoding::StreamingDecoder::new(bytes)
        .unwrap()
        .read_to_string(&mut text)
        .unwrap();
    text.lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect()
}

/// `YYYY-MM-DD`.
fn ymd(day: time::Date) -> String {
    format!(
        "{:04}-{:02}-{:02}",
        day.year(),
        u8::from(day.month()),
        day.day()
    )
}

/// Decision 24, A-H23-11: a scheduled export writes each day that has ended once, as an object
/// holding exactly the rows the streamed export gives for that day, and a manifest naming the day
/// before's; `:verify` checks the chain. The controls: a forged day (a new object with a manifest
/// that matches it) and a deleted object each break it.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_scheduled_export_writes_each_day_once_in_a_manifest_chain() {
    let Some(app) = app().await else { return };
    let mut owner = app.sign_in(&unique("daily-owner")).await;
    let workspace = team(&mut owner).await;
    let today = time::OffsetDateTime::now_utc().date();
    let (first, second) = (
        today - time::Duration::days(2),
        today - time::Duration::days(1),
    );
    // Rows of two past days (the log is append-only: rows are inserted, never changed).
    let pool = app.inspect();
    for (day, hour) in [
        (first, 10),
        (first, 11),
        (first, 12),
        (second, 9),
        (second, 23),
    ] {
        let at = day.with_hms(hour, 0, 0).unwrap().assume_utc();
        let id = ulid::Ulid::from_datetime(std::time::SystemTime::from(at)).to_string();
        sqlx::query(
            "INSERT INTO one_audit (id, workspace_id, actor, action, data, at, source)
             VALUES ($1, $2, $3, 'e2e.past', $4, $5, 'system')",
        )
        .bind(&id)
        .bind(workspace.to_string())
        .bind(json!({ "kind": "system" }))
        .bind(json!({ "hour": hour }))
        .bind(at)
        .execute(pool)
        .await
        .unwrap();
    }
    let base = format!("/v1/teams/{workspace}/audit/exports");
    let platform = json!({ "destination": { "kind": "platform" } });

    // Admins schedule it, once a team; members may not.
    let mut max = join(&app, &mut owner, &unique("daily-max"), "member").await;
    let (status, _) = max.call(Method::POST, &base, Some(platform.clone())).await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    let (status, export) = owner
        .call(Method::POST, &base, Some(platform.clone()))
        .await;
    assert_eq!(status, StatusCode::CREATED, "{export}");
    let id = export["id"].as_str().unwrap().to_owned();
    assert_eq!(export["last_day"], serde_json::Value::Null);
    let (status, _) = owner.call(Method::POST, &base, Some(platform)).await;
    assert_eq!(status, StatusCode::CONFLICT);
    let (status, _) = owner
        .call(
            Method::POST,
            &base,
            Some(json!({ "destination": { "kind": "elsewhere" } })),
        )
        .await;
    assert!(status.is_client_error(), "{status}");

    // A day that has not ended is refused; days are written once, forward.
    let run_path = format!("{base}/{id}:run");
    let run = |day: time::Date| Some(json!({ "day": ymd(day) }));
    let (status, body) = owner.call(Method::POST, &run_path, run(today)).await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    let (status, one) = owner.call(Method::POST, &run_path, run(first)).await;
    assert_eq!(status, StatusCode::OK, "{one}");
    assert_eq!(one["error"], serde_json::Value::Null, "{one}");
    assert_eq!(one["written"].as_array().unwrap().len(), 1);
    assert_eq!(one["written"][0]["count"], 3);
    assert_eq!(
        one["written"][0]["previous_manifest_sha256"],
        serde_json::Value::Null
    );
    let (status, _) = owner.call(Method::POST, &run_path, run(first)).await;
    assert_eq!(status, StatusCode::CONFLICT);
    let (status, two) = owner.call(Method::POST, &run_path, run(second)).await;
    assert_eq!(status, StatusCode::OK, "{two}");
    assert_eq!(two["written"][0]["count"], 2);
    assert!(two["written"][0]["previous_manifest_sha256"].is_string());

    // The object holds exactly the streamed export's rows of that day.
    let root = std::env::temp_dir().join("ever-one-e2e-storage");
    let object = one["written"][0]["object"].as_str().unwrap().to_owned();
    let stored = std::fs::read(root.join(&object)).unwrap();
    let (from, to) = (ymd(first), ymd(second));
    let (status, _, streamed) = owner
        .call_raw(
            Method::GET,
            &format!("/v1/teams/{workspace}/audit/export?from={from}T00:00:00Z&to={to}T00:00:00Z"),
            None,
        )
        .await;
    assert_eq!(status, StatusCode::OK);
    let in_object = unzstd_lines(&stored);
    assert_eq!(in_object.len(), 3);
    assert_eq!(in_object, json_lines(&streamed));

    // The chain verifies, and the export shows how far it got.
    let verify = format!("{base}/{id}:verify");
    let (status, checked) = owner.call(Method::GET, &verify, None).await;
    assert_eq!(status, StatusCode::OK, "{checked}");
    assert_eq!(checked["ok"], true, "{checked}");
    assert_eq!(checked["days"].as_array().unwrap().len(), 2);
    let (_, listed) = owner
        .call(
            Method::POST,
            "/v1/actions/audit.exports.list",
            Some(json!({ "input": {} })),
        )
        .await;
    assert_eq!(listed["exports"][0]["last_day"], to.as_str(), "{listed}");
    assert_eq!(listed["exports"][0]["first_day"], from.as_str());

    // Control 1: a forged first day (a new object and a manifest that matches it) verifies on its
    // own, and breaks the second day's link.
    let manifest_path = root.join(object.replace(".jsonl.zst", ".manifest.json"));
    let original_manifest = std::fs::read(&manifest_path).unwrap();
    let forged = ruzstd::encoding::compress_to_vec(
        &b"{\"id\":\"forged\"}\n"[..],
        ruzstd::encoding::CompressionLevel::Fastest,
    );
    let mut manifest: serde_json::Value = serde_json::from_slice(&original_manifest).unwrap();
    manifest["count"] = json!(1);
    manifest["sha256"] = json!(ever_one_crypto::sigv4::sha256_hex(&forged));
    std::fs::write(root.join(&object), &forged).unwrap();
    std::fs::write(
        &manifest_path,
        serde_json::to_vec_pretty(&manifest).unwrap(),
    )
    .unwrap();
    let (_, checked) = owner.call(Method::GET, &verify, None).await;
    assert_eq!(checked["ok"], false, "{checked}");
    assert_eq!(checked["days"][0]["ok"], true, "{checked}");
    assert_eq!(checked["days"][1]["ok"], false, "{checked}");

    // Control 2: the first day's object deleted.
    std::fs::write(&manifest_path, &original_manifest).unwrap();
    std::fs::remove_file(root.join(&object)).unwrap();
    let (_, checked) = owner.call(Method::GET, &verify, None).await;
    assert_eq!(checked["ok"], false, "{checked}");
    assert_eq!(
        checked["days"][0]["problem"], "the object is missing",
        "{checked}"
    );
    assert_eq!(checked["days"][1]["ok"], true, "{checked}");
    std::fs::write(root.join(&object), &stored).unwrap();
    let (_, checked) = owner.call(Method::GET, &verify, None).await;
    assert_eq!(checked["ok"], true, "restored: {checked}");

    // Audited (newest first: the streamed export, the two days, the schedule); deleting the
    // schedule leaves the files.
    let (_, audited) = read(&mut owner, workspace, "action=audit.export").await;
    let actions: Vec<(&str, &str)> = audited
        .as_array()
        .unwrap()
        .iter()
        .map(|r| (r["action"].as_str().unwrap(), r["source"].as_str().unwrap()))
        .collect();
    assert_eq!(
        actions,
        [
            ("audit.exported", "console"),
            ("audit.exported", "schedule"),
            ("audit.exported", "schedule"),
            ("audit.export_created", "console"),
        ],
        "{audited}"
    );
    assert_eq!(audited[1]["data"]["day"], to.as_str());
    assert_eq!(audited[1]["target"], id.as_str());
    let (status, _) = owner
        .call(Method::DELETE, &format!("{base}/{id}"), None)
        .await;
    assert_eq!(status, StatusCode::NO_CONTENT);
    let (_, listed) = owner.call(Method::GET, &base, None).await;
    assert_eq!(listed, json!([]));
    assert!(root.join(&object).exists());
}

/// The person's TOTP code for `secret` at the current step plus `offset` (one step either side is
/// accepted).
fn totp_code(secret: &[u8], offset: i64) -> String {
    let now = time::OffsetDateTime::now_utc().unix_timestamp();
    ever_one_crypto::totp::code_at(secret, now / 30 + offset, 6)
}

/// Makes every sign-in and step-up of the account's sessions two hours old.
async fn age_sessions(app: &App, account: &str) {
    sqlx::query(
        "UPDATE one_sessions SET created_at = now() - interval '2 hours' WHERE account_id = $1",
    )
    .bind(account)
    .execute(app.inspect())
    .await
    .unwrap();
    sqlx::query(
        "DELETE FROM one_session_proofs
          WHERE session_id IN (SELECT id FROM one_sessions WHERE account_id = $1)",
    )
    .bind(account)
    .execute(app.inspect())
    .await
    .unwrap();
}

/// The recovery codes in an answer.
fn codes_in(body: &serde_json::Value) -> Vec<String> {
    body["recovery_codes"]
        .as_array()
        .unwrap()
        .iter()
        .map(|c| c.as_str().unwrap().to_owned())
        .collect()
}

/// A-H23-16, TOTP and recovery codes (decision 26a): an authenticator enrols with a sealed secret
/// and a first code; the first factor brings ten recovery codes, shown once; changing factors needs
/// a sign-in or step-up from the last ten minutes; a step-up proves the session again (what
/// `recent_auth_minutes` reads); a code and a recovery code each work once; the sixth wrong code in
/// a row locks checking; every change and use is audited.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[allow(
    clippy::too_many_lines,
    reason = "one person's whole second-factor story, in order"
)]
async fn second_factors_enrol_step_up_and_recover() {
    let Some(app) = app().await else { return };
    let email = unique("factor");
    let mut person = app.sign_in(&email).await;
    let (_, me) = person.call(Method::GET, "/v1/auth/me", None).await;
    let account = me["account"]["id"].as_str().unwrap().to_owned();

    let (status, listed) = person.call(Method::GET, "/v1/account/factors", None).await;
    assert_eq!(status, StatusCode::OK, "{listed}");
    assert_eq!(listed, json!({ "factors": [], "recovery_codes_left": 0 }));
    let (status, body) = person
        .call(
            Method::POST,
            "/v1/account/step-up",
            Some(json!({ "code": "123456" })),
        )
        .await;
    assert_eq!(status, StatusCode::CONFLICT, "no authenticator yet: {body}");

    // Enrol: the secret is shown once and stored sealed.
    let (status, enrolled) = person
        .call(
            Method::POST,
            "/v1/account/factors/totp",
            Some(json!({ "name": "Phone" })),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{enrolled}");
    let id = enrolled["id"].as_str().unwrap().to_owned();
    let shown = enrolled["secret"].as_str().unwrap().to_owned();
    assert!(
        enrolled["otpauth_url"]
            .as_str()
            .unwrap()
            .starts_with("otpauth://totp/"),
        "{enrolled}"
    );
    assert!(
        enrolled["otpauth_url"]
            .as_str()
            .unwrap()
            .contains(&email.replace('@', "%40")),
        "the label names the account: {enrolled}"
    );
    let secret = ever_one_crypto::totp::base32_decode(&shown).unwrap();
    let sealed: String =
        sqlx::query_scalar("SELECT secret_sealed FROM p_account.factors WHERE id = $1")
            .bind(&id)
            .fetch_one(app.inspect())
            .await
            .unwrap();
    assert!(!sealed.contains(&shown), "sealed, not stored as shown");

    // Confirm: a wrong code fails; the right one brings the recovery codes.
    let confirm = format!("/v1/account/factors/{id}/confirm");
    let (status, body) = person
        .call(Method::POST, &confirm, Some(json!({ "code": "000000" })))
        .await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
    let first = totp_code(&secret, 0);
    let (status, confirmed) = person
        .call(Method::POST, &confirm, Some(json!({ "code": first })))
        .await;
    assert_eq!(status, StatusCode::OK, "{confirmed}");
    let codes = codes_in(&confirmed);
    assert_eq!(codes.len(), 10);
    let (_, listed) = person.call(Method::GET, "/v1/account/factors", None).await;
    assert_eq!(listed["recovery_codes_left"], 10, "{listed}");
    assert_eq!(listed["factors"][0]["confirmed"], true, "{listed}");
    assert_eq!(listed["factors"][0]["name"], "Phone", "{listed}");
    assert!(!listed.to_string().contains(&shown), "never shown again");
    let stored: Vec<String> =
        sqlx::query_scalar("SELECT code_hash FROM p_account.recovery_codes WHERE account_id = $1")
            .bind(&account)
            .fetch_all(app.inspect())
            .await
            .unwrap();
    assert_eq!(stored.len(), 10);
    assert!(
        stored
            .iter()
            .all(|h| !codes.iter().any(|c| h.contains(c.as_str()))),
        "kept hashed"
    );

    // An older sign-in cannot change factors…
    age_sessions(&app, &account).await;
    for (method, path) in [
        (Method::POST, "/v1/account/factors/totp".to_owned()),
        (Method::POST, "/v1/account/recovery-codes".to_owned()),
        (Method::DELETE, format!("/v1/account/factors/{id}")),
    ] {
        let (status, body) = person.call(method, &path, None).await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{path}: {body}");
    }
    // …until a step-up. The confirming code was used; the next step's works once.
    let (status, body) = person
        .call(
            Method::POST,
            "/v1/account/step-up",
            Some(json!({ "code": first })),
        )
        .await;
    assert_eq!(status, StatusCode::FORBIDDEN, "a code works once: {body}");
    let next = totp_code(&secret, 1);
    let (status, stepped) = person
        .call(
            Method::POST,
            "/v1/account/step-up",
            Some(json!({ "code": next })),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{stepped}");
    assert_eq!(stepped["method"], "totp");
    let proven: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM one_session_proofs p JOIN one_sessions s ON s.id = p.session_id
          WHERE s.account_id = $1 AND p.method = 'totp'
            AND p.proven_at > now() - interval '1 minute'",
    )
    .bind(&account)
    .fetch_one(app.inspect())
    .await
    .unwrap();
    assert_eq!(proven, 1, "the session is proven again");
    let (status, renewed) = person
        .call(Method::POST, "/v1/account/recovery-codes", None)
        .await;
    assert_eq!(status, StatusCode::OK, "{renewed}");
    let renewed = codes_in(&renewed);
    assert_eq!(renewed.len(), 10);

    // A recovery code steps up once, however it is typed; a replaced one never.
    age_sessions(&app, &account).await;
    let (status, body) = person
        .call(
            Method::POST,
            "/v1/account/step-up",
            Some(json!({ "recovery_code": codes[0] })),
        )
        .await;
    assert_eq!(status, StatusCode::FORBIDDEN, "replaced: {body}");
    let typed = renewed[0].to_uppercase().replace('-', " ");
    let (status, stepped) = person
        .call(
            Method::POST,
            "/v1/account/step-up",
            Some(json!({ "recovery_code": typed })),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{stepped}");
    assert_eq!(stepped["method"], "recovery_code");
    assert_eq!(stepped["recovery_codes_left"], 9);
    let (status, body) = person
        .call(
            Method::POST,
            "/v1/account/step-up",
            Some(json!({ "recovery_code": renewed[0] })),
        )
        .await;
    assert_eq!(status, StatusCode::FORBIDDEN, "used: {body}");

    // Removing the last factor drops the recovery codes.
    let (status, body) = person
        .call(Method::DELETE, &format!("/v1/account/factors/{id}"), None)
        .await;
    assert_eq!(status, StatusCode::NO_CONTENT, "{body}");
    let (_, listed) = person.call(Method::GET, "/v1/account/factors", None).await;
    assert_eq!(listed, json!({ "factors": [], "recovery_codes_left": 0 }));

    // The sixth wrong code in a row locks checking, even for a right one. The used recovery code
    // above was the first.
    let (status, again) = person
        .call(Method::POST, "/v1/account/factors/totp", None)
        .await;
    assert_eq!(status, StatusCode::CREATED, "{again}");
    let again_id = again["id"].as_str().unwrap().to_owned();
    let again_secret =
        ever_one_crypto::totp::base32_decode(again["secret"].as_str().unwrap()).unwrap();
    let confirm = format!("/v1/account/factors/{again_id}/confirm");
    for attempt in 2..=6 {
        let (status, body) = person
            .call(Method::POST, &confirm, Some(json!({ "code": "000000" })))
            .await;
        let expected = if attempt < 6 {
            StatusCode::FORBIDDEN
        } else {
            StatusCode::TOO_MANY_REQUESTS
        };
        assert_eq!(status, expected, "attempt {attempt}: {body}");
    }
    let (status, body) = person
        .call(
            Method::POST,
            &confirm,
            Some(json!({ "code": totp_code(&again_secret, 0) })),
        )
        .await;
    assert_eq!(status, StatusCode::TOO_MANY_REQUESTS, "locked: {body}");

    let audited: Vec<(String, String)> = sqlx::query(
        "SELECT action, coalesce(data->>'kind', '') AS kind FROM one_audit
          WHERE actor->>'account' = $1 AND action LIKE 'account.factor%'
          ORDER BY at, id",
    )
    .bind(&account)
    .fetch_all(app.inspect())
    .await
    .unwrap()
    .iter()
    .map(|r| (r.get("action"), r.get("kind")))
    .collect();
    let count = |action: &str, kind: &str| {
        audited
            .iter()
            .filter(|(a, k)| a == action && k == kind)
            .count()
    };
    assert_eq!(count("account.factor_added", "totp"), 1, "{audited:?}");
    assert_eq!(
        count("account.factor_added", "recovery_codes"),
        1,
        "{audited:?}"
    );
    assert_eq!(count("account.factor_used", "totp"), 1, "{audited:?}");
    assert_eq!(
        count("account.factor_used", "recovery_code"),
        1,
        "{audited:?}"
    );
    assert_eq!(count("account.factor_removed", "totp"), 1, "{audited:?}");
    // A wrong confirmation, then four wrong codes before the lock (a locked attempt is not
    // checked, and a reused code was right).
    assert_eq!(count("account.factor_failed", "totp"), 5, "{audited:?}");
    assert_eq!(
        count("account.factor_failed", "recovery_code"),
        2,
        "{audited:?}"
    );
}

/// Spec 044 / H23: a team's own S3-compatible bucket takes its export. The secret is sealed and
/// never shown; a key that cannot write is refused when named; the days land in the bucket under
/// its prefix and verify; a destination that fails keeps its error and tells the owners once; new
/// keys are checked before they replace the old.
#[tokio::test(flavor = "multi_thread")]
async fn a_teams_own_bucket_takes_its_export_with_a_sealed_secret() {
    use ever_one_provisioner_mocks::{S3Config, S3Mock};

    const SECRET: &str = "team-bucket-secret-never-shown";
    let Some(app) = app().await else { return };
    let s3 = S3Mock::spawn(S3Config {
        access_key: "team-access".to_owned(),
        secret_key: SECRET.to_owned(),
        buckets: vec!["team-audit".to_owned()],
        ..S3Config::default()
    })
    .await
    .expect("the S3 double");
    let mut owner = app.sign_in(&unique("bucket-owner")).await;
    let workspace = team(&mut owner).await;
    let team_key = workspace.to_string().to_lowercase();
    let today = time::OffsetDateTime::now_utc().date();
    let (first, second) = (
        today - time::Duration::days(2),
        today - time::Duration::days(1),
    );
    let pool = app.inspect();
    for (day, hour) in [(first, 8), (second, 9)] {
        let at = day.with_hms(hour, 0, 0).unwrap().assume_utc();
        sqlx::query(
            "INSERT INTO one_audit (id, workspace_id, actor, action, data, at, source)
             VALUES ($1, $2, $3, 'e2e.past', $4, $5, 'system')",
        )
        .bind(ulid::Ulid::from_datetime(std::time::SystemTime::from(at)).to_string())
        .bind(workspace.to_string())
        .bind(json!({ "kind": "system" }))
        .bind(json!({ "hour": hour }))
        .bind(at)
        .execute(pool)
        .await
        .unwrap();
    }
    let base = format!("/v1/teams/{workspace}/audit/exports");
    let named = |access: &str, secret: &str| {
        json!({ "destination": {
            "kind": "s3", "endpoint": s3.base_url, "region": "us-east-1", "bucket": "team-audit",
            "prefix": "one/", "path_style": true,
            "access_key_id": access, "secret_access_key": secret } })
    };

    // A key that cannot write is refused when it is named; nothing is kept.
    let (status, body) = owner
        .call(Method::POST, &base, Some(named("team-access", "wrong")))
        .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    let (_, listed) = owner.call(Method::GET, &base, None).await;
    assert_eq!(listed, json!([]));
    // An endpoint that is not a URL, and a bucket without its secret.
    let mut bad = named("team-access", SECRET);
    bad["destination"]["endpoint"] = json!("s3.example.com");
    let (status, body) = owner.call(Method::POST, &base, Some(bad)).await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    let mut keyless = named("team-access", SECRET);
    keyless["destination"]
        .as_object_mut()
        .unwrap()
        .remove("secret_access_key");
    let (status, body) = owner.call(Method::POST, &base, Some(keyless)).await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");

    // Named with its keys: the secret is sealed and never shown.
    let (status, export) = owner
        .call(Method::POST, &base, Some(named("team-access", SECRET)))
        .await;
    assert_eq!(status, StatusCode::CREATED, "{export}");
    assert!(!export.to_string().contains(SECRET), "{export}");
    assert_eq!(export["destination"]["kind"], "s3");
    assert_eq!(export["destination"]["access_key_id"], "team-access");
    let id = export["id"].as_str().unwrap().to_owned();
    let row =
        sqlx::query("SELECT destination, secret_sealed FROM p_teams.audit_exports WHERE id = $1")
            .bind(&id)
            .fetch_one(pool)
            .await
            .unwrap();
    let stored: serde_json::Value = row.get("destination");
    let sealed: Option<String> = row.get("secret_sealed");
    assert!(!stored.to_string().contains(SECRET), "{stored}");
    assert!(!sealed.as_deref().unwrap().contains(SECRET));
    assert!(
        s3.object("team-audit", &format!("one/audit/{team_key}/check.json"))
            .is_some(),
        "the check object is written when the bucket is named"
    );
    let (_, listed) = owner.call(Method::GET, &base, None).await;
    assert!(!listed.to_string().contains(SECRET), "{listed}");

    // A day lands in the bucket, under its prefix, and verifies.
    let run_path = format!("{base}/{id}:run");
    let (status, one) = owner
        .call(Method::POST, &run_path, Some(json!({ "day": ymd(first) })))
        .await;
    assert_eq!(status, StatusCode::OK, "{one}");
    assert_eq!(one["error"], serde_json::Value::Null, "{one}");
    assert_eq!(one["written"][0]["count"], 1, "{one}");
    let object = one["written"][0]["object"].as_str().unwrap().to_owned();
    let in_bucket = s3
        .object("team-audit", &format!("one/{object}"))
        .expect("the day's object in the bucket");
    assert_eq!(unzstd_lines(&in_bucket).len(), 1);
    assert!(
        s3.object(
            "team-audit",
            &format!("one/audit/{team_key}/{}.manifest.json", ymd(first))
        )
        .is_some()
    );
    let verify = format!("{base}/{id}:verify");
    let (status, checked) = owner.call(Method::GET, &verify, None).await;
    assert_eq!(status, StatusCode::OK, "{checked}");
    assert_eq!(checked["ok"], true, "{checked}");

    // The bucket stops answering: the run keeps its error, and the owners are told once.
    sqlx::query(
        "UPDATE p_teams.audit_exports
            SET destination = jsonb_set(destination, '{endpoint}', '\"http://127.0.0.1:9\"')
          WHERE id = $1",
    )
    .bind(&id)
    .execute(pool)
    .await
    .unwrap();
    for _ in 0..2 {
        let (status, failed) = owner
            .call(Method::POST, &run_path, Some(json!({ "day": ymd(second) })))
            .await;
        assert_eq!(status, StatusCode::OK, "{failed}");
        assert!(failed["error"].is_string(), "{failed}");
        assert_eq!(failed["written"], json!([]), "{failed}");
    }
    let (_, listed) = owner.call(Method::GET, &base, None).await;
    assert!(listed[0]["last_error"].is_string(), "{listed}");
    assert_eq!(listed[0]["last_day"], ymd(first).as_str(), "{listed}");
    let first_manifest = listed[0]["last_manifest_sha256"].clone();
    assert!(first_manifest.is_string(), "{listed}");
    let told: Vec<String> = sqlx::query_scalar(
        "SELECT topic FROM one_outbox
          WHERE event_type = 'audit.export_failed' AND data->>'export' = $1",
    )
    .bind(&id)
    .fetch_all(pool)
    .await
    .unwrap();
    assert_eq!(told.len(), 1, "told once: {told:?}");
    assert!(told[0].starts_with("user:"), "{told:?}");

    // The bucket answers again; new keys that cannot write are refused, the right ones replace
    // the old (and clear the error), and the next day links to the first.
    sqlx::query(
        "UPDATE p_teams.audit_exports SET destination = jsonb_set(destination, '{endpoint}', $2)
          WHERE id = $1",
    )
    .bind(&id)
    .bind(json!(s3.base_url))
    .execute(pool)
    .await
    .unwrap();
    let keys_path = format!("{base}/{id}");
    let (status, body) = owner
        .call(
            Method::PATCH,
            &keys_path,
            Some(json!({ "access_key_id": "team-access", "secret_access_key": "still-wrong" })),
        )
        .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    let (status, rotated) = owner
        .call(
            Method::PATCH,
            &keys_path,
            Some(json!({ "access_key_id": "team-access", "secret_access_key": SECRET })),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{rotated}");
    assert_eq!(rotated["last_error"], serde_json::Value::Null, "{rotated}");
    assert!(!rotated.to_string().contains(SECRET), "{rotated}");
    let (status, two) = owner
        .call(Method::POST, &run_path, Some(json!({ "day": ymd(second) })))
        .await;
    assert_eq!(status, StatusCode::OK, "{two}");
    assert_eq!(two["error"], serde_json::Value::Null, "{two}");
    assert_eq!(
        two["written"][0]["previous_manifest_sha256"], first_manifest,
        "{two}"
    );
    let (_, checked) = owner.call(Method::GET, &verify, None).await;
    assert_eq!(checked["ok"], true, "{checked}");
    assert_eq!(checked["days"].as_array().unwrap().len(), 2, "{checked}");

    // The rotation is audited with the key id, never the secret.
    let (_, audited) = read(&mut owner, workspace, "action=audit.export_keys_rotated").await;
    assert_eq!(audited.as_array().unwrap().len(), 1, "{audited}");
    assert_eq!(audited[0]["data"]["access_key_id"], "team-access");
    assert!(!audited.to_string().contains(SECRET));
}

/// The relying party the e2e app is (`app()` serves `http://localhost:8970`).
const RP_ID: &str = "localhost";
const ORIGIN: &str = "http://localhost:8970";

/// Asks for the session's passkey challenge (the options for `navigator.credentials.get`).
async fn passkey_challenge(client: &mut Client) -> serde_json::Value {
    let (status, body) = client
        .call(Method::POST, "/v1/account/step-up/passkey", None)
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    body
}

/// A-H23-16, passkeys (decision 26a): a software authenticator registers a passkey through the
/// browser's `WebAuthn` ceremonies and steps up with it; a challenge works once, an answer from
/// another origin or to another challenge is refused, a counter that goes back means a copied key,
/// and another person's passkey is not yours. Each use and failure is audited.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[allow(
    clippy::too_many_lines,
    reason = "one person's whole passkey story, in order"
)]
async fn passkeys_register_and_step_up() {
    use ever_one_crypto::webauthn::soft::Authenticator;

    let Some(app) = app().await else { return };
    let email = unique("passkey");
    let mut person = app.sign_in(&email).await;
    let (_, me) = person.call(Method::GET, "/v1/auth/me", None).await;
    let account = me["account"]["id"].as_str().unwrap().to_owned();

    // Nothing to step up with yet: refused, and not counted as a wrong answer.
    let (status, body) = person
        .call(Method::POST, "/v1/account/step-up/passkey", None)
        .await;
    assert_eq!(status, StatusCode::CONFLICT, "no passkey yet: {body}");

    // Register: the options name the installation and the account; an answer made for another
    // origin is refused, the right one confirms the passkey and brings the recovery codes.
    let (status, enrolled) = person
        .call(
            Method::POST,
            "/v1/account/factors/passkey",
            Some(json!({ "name": "Laptop" })),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{enrolled}");
    let id = enrolled["id"].as_str().unwrap().to_owned();
    let options = &enrolled["options"]["publicKey"];
    assert_eq!(options["rp"]["id"], RP_ID, "{enrolled}");
    assert_eq!(options["user"]["name"], email.as_str(), "{enrolled}");
    assert_eq!(options["attestation"], "none", "{enrolled}");
    assert_eq!(
        options["pubKeyCredParams"]
            .as_array()
            .unwrap()
            .iter()
            .map(|p| p["alg"].as_i64().unwrap())
            .collect::<Vec<_>>(),
        [-7, -8, -257]
    );
    assert_eq!(options["excludeCredentials"], json!([]));
    let challenge = options["challenge"].as_str().unwrap().to_owned();
    let mut laptop = Authenticator::es256();
    let confirm = format!("/v1/account/factors/{id}/confirm");
    let (status, body) = person
        .call(
            Method::POST,
            &confirm,
            Some(json!({ "passkey": laptop.create(RP_ID, "http://evil.localhost:8970", &challenge) })),
        )
        .await;
    assert_eq!(status, StatusCode::FORBIDDEN, "another origin: {body}");
    let (status, confirmed) = person
        .call(
            Method::POST,
            &confirm,
            Some(json!({ "passkey": laptop.create(RP_ID, ORIGIN, &challenge) })),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{confirmed}");
    assert_eq!(codes_in(&confirmed).len(), 10);
    let (_, listed) = person.call(Method::GET, "/v1/account/factors", None).await;
    assert_eq!(listed["factors"][0]["kind"], "passkey", "{listed}");
    assert_eq!(listed["factors"][0]["name"], "Laptop", "{listed}");
    assert_eq!(listed["factors"][0]["confirmed"], true, "{listed}");

    // A second passkey (Ed25519, keeping no counter, as synced passkeys do): the options exclude
    // the first, and the first cannot be registered twice.
    let (_, enrolled) = person
        .call(Method::POST, "/v1/account/factors/passkey", None)
        .await;
    let options = &enrolled["options"]["publicKey"];
    assert_eq!(
        options["excludeCredentials"],
        json!([{ "type": "public-key", "id": laptop.id() }]),
        "{enrolled}"
    );
    let (status, body) = person
        .call(
            Method::POST,
            &format!(
                "/v1/account/factors/{}/confirm",
                enrolled["id"].as_str().unwrap()
            ),
            Some(json!({
                "passkey": laptop.create(RP_ID, ORIGIN, options["challenge"].as_str().unwrap())
            })),
        )
        .await;
    assert_eq!(status, StatusCode::CONFLICT, "registered twice: {body}");
    let (_, enrolled) = person
        .call(Method::POST, "/v1/account/factors/passkey", None)
        .await;
    let mut phone = Authenticator::ed25519();
    let (status, confirmed) = person
        .call(
            Method::POST,
            &format!(
                "/v1/account/factors/{}/confirm",
                enrolled["id"].as_str().unwrap()
            ),
            Some(json!({
                "passkey": phone.create(
                    RP_ID,
                    ORIGIN,
                    enrolled["options"]["publicKey"]["challenge"].as_str().unwrap()
                )
            })),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{confirmed}");
    assert_eq!(
        confirmed["recovery_codes"],
        json!(null),
        "not the first factor"
    );

    // Step up from an older sign-in: an answer without a challenge has nothing to answer; the
    // session's challenge lists both passkeys and works once.
    age_sessions(&app, &account).await;
    let step_up = |answer: serde_json::Value| Some(json!({ "passkey": answer }));
    let (status, body) = person
        .call(
            Method::POST,
            "/v1/account/step-up",
            step_up(laptop.get(RP_ID, ORIGIN, "AAAA")),
        )
        .await;
    assert_eq!(status, StatusCode::CONFLICT, "no challenge: {body}");
    let asked = passkey_challenge(&mut person).await;
    let asked = &asked["publicKey"];
    assert_eq!(asked["rpId"], RP_ID);
    assert_eq!(asked["allowCredentials"].as_array().unwrap().len(), 2);
    let answer = laptop.get(RP_ID, ORIGIN, asked["challenge"].as_str().unwrap());
    let (status, stepped) = person
        .call(Method::POST, "/v1/account/step-up", step_up(answer.clone()))
        .await;
    assert_eq!(status, StatusCode::OK, "{stepped}");
    assert_eq!(stepped["method"], "passkey");
    let proven: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM one_session_proofs p JOIN one_sessions s ON s.id = p.session_id
          WHERE s.account_id = $1 AND p.method = 'passkey'
            AND p.proven_at > now() - interval '1 minute'",
    )
    .bind(&account)
    .fetch_one(app.inspect())
    .await
    .unwrap();
    assert_eq!(proven, 1, "the session is proven again");
    let (status, body) = person
        .call(Method::POST, "/v1/account/step-up", step_up(answer))
        .await;
    assert_eq!(
        status,
        StatusCode::CONFLICT,
        "a challenge works once: {body}"
    );

    // Refused: an answer to another challenge, a counter that went back, another passkey.
    passkey_challenge(&mut person).await;
    let (status, body) = person
        .call(
            Method::POST,
            "/v1/account/step-up",
            step_up(phone.get(RP_ID, ORIGIN, "AAAA")),
        )
        .await;
    assert_eq!(status, StatusCode::FORBIDDEN, "another challenge: {body}");
    let asked = passkey_challenge(&mut person).await;
    laptop.set_counter(0);
    let (status, body) = person
        .call(
            Method::POST,
            "/v1/account/step-up",
            step_up(laptop.get(
                RP_ID,
                ORIGIN,
                asked["publicKey"]["challenge"].as_str().unwrap(),
            )),
        )
        .await;
    assert_eq!(status, StatusCode::FORBIDDEN, "a copied key: {body}");
    let asked = passkey_challenge(&mut person).await;
    let (status, body) = person
        .call(
            Method::POST,
            "/v1/account/step-up",
            step_up(Authenticator::es256().get(
                RP_ID,
                ORIGIN,
                asked["publicKey"]["challenge"].as_str().unwrap(),
            )),
        )
        .await;
    assert_eq!(status, StatusCode::FORBIDDEN, "not one of yours: {body}");

    // A passkey without a counter steps up again and again.
    for _ in 0..2 {
        let asked = passkey_challenge(&mut person).await;
        let (status, stepped) = person
            .call(
                Method::POST,
                "/v1/account/step-up",
                step_up(phone.get(
                    RP_ID,
                    ORIGIN,
                    asked["publicKey"]["challenge"].as_str().unwrap(),
                )),
            )
            .await;
        assert_eq!(status, StatusCode::OK, "{stepped}");
    }

    let audited: Vec<(String, String, String)> = sqlx::query(
        "SELECT action, coalesce(data->>'kind', '') AS kind, coalesce(data->>'reason', '') AS reason
           FROM one_audit
          WHERE actor->>'account' = $1 AND action LIKE 'account.factor%'
          ORDER BY at, id",
    )
    .bind(&account)
    .fetch_all(app.inspect())
    .await
    .unwrap()
    .iter()
    .map(|r| (r.get("action"), r.get("kind"), r.get("reason")))
    .collect();
    let count = |action: &str, reason: &str| {
        audited
            .iter()
            .filter(|(a, k, r)| a == action && k == "passkey" && r == reason)
            .count()
    };
    assert_eq!(count("account.factor_added", ""), 2, "{audited:?}");
    assert_eq!(count("account.factor_used", ""), 3, "{audited:?}");
    assert_eq!(count("account.factor_failed", "answer"), 1, "{audited:?}");
    assert_eq!(count("account.factor_failed", "counter"), 1, "{audited:?}");
    assert_eq!(
        count("account.factor_failed", ""),
        1,
        "not yours: {audited:?}"
    );
}

/// Adds an authenticator app to the signed-in account and confirms it; returns the factor's id.
async fn add_authenticator(client: &mut Client) -> String {
    let (status, enrolled) = client
        .call(Method::POST, "/v1/account/factors/totp", None)
        .await;
    assert_eq!(status, StatusCode::CREATED, "{enrolled}");
    let id = enrolled["id"].as_str().unwrap().to_owned();
    let secret =
        ever_one_crypto::totp::base32_decode(enrolled["secret"].as_str().unwrap()).unwrap();
    let (status, body) = client
        .call(
            Method::POST,
            &format!("/v1/account/factors/{id}/confirm"),
            Some(json!({ "code": totp_code(&secret, 0) })),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    id
}

fn is_second_factor_required(status: StatusCode, body: &serde_json::Value) -> bool {
    status == StatusCode::FORBIDDEN
        && body["type"]
            .as_str()
            .unwrap_or_default()
            .ends_with("second-factor-required")
}

/// A-H23-16, `require_second_factor` (decision 26a): only an owner requires a second factor, and
/// only once they hold one; a member without one then reaches only its enrolment, whatever they ask
/// of the team, and cannot drop their last factor while the team requires one. A member with a
/// factor and a service account are the controls. Each change is audited.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[allow(
    clippy::too_many_lines,
    reason = "one team's whole second-factor rule, in order"
)]
async fn a_team_can_require_a_second_factor() {
    let Some(app) = app().await else { return };
    let tag = ulid::Ulid::new().to_string().to_lowercase()[20..].to_owned();
    let mut owner = app.sign_in(&unique("mfa-owner")).await;
    let workspace = team(&mut owner).await;
    let mut admin = join(&app, &mut owner, &unique("mfa-admin"), "admin").await;
    let mut member = join(&app, &mut owner, &unique("mfa-member"), "member").await;
    let mut keeper = join(&app, &mut owner, &unique("mfa-keeper"), "member").await;
    add_authenticator(&mut keeper).await;
    let setting = format!("/v1/teams/{workspace}/second-factor");
    let members = format!("/v1/teams/{workspace}/members");

    // A project with a resource, and a service account bound to it.
    let (status, shop) = owner
        .call(
            Method::POST,
            "/v1/projects",
            Some(json!({ "name": format!("mfa-{tag}"), "kind": "app" })),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{shop}");
    let (status, web) = owner
        .call(
            Method::POST,
            "/v1/resources",
            Some(
                json!({ "project": shop["slug"], "environment": "production", "kind": "app",
                         "name": "web", "spec": { "image": "ghcr.io/acme/shop:1.4" } }),
            ),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{web}");
    let get_web = json!({ "input": { "resource": web["id"] } });
    let (status, created) = owner
        .call(
            Method::POST,
            &format!("/v1/teams/{workspace}/service-accounts"),
            Some(json!({ "name": "ci-mfa" })),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{created}");
    bind(
        &app,
        workspace,
        Subject::Account(created["id"].as_str().unwrap().to_owned()),
        Grant::Preset(Preset::Developer),
        ScopeRef::Project(shop["id"].as_str().unwrap().to_owned()),
        None,
    )
    .await;
    let (status, issued) = owner
        .call(
            Method::POST,
            &format!("/v1/teams/{workspace}/service-accounts/ci-mfa/tokens"),
            Some(json!({ "name": "deploy" })),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{issued}");
    let mut robot = app.client();
    robot.bearer = Some(issued["key"].as_str().unwrap().to_owned());

    // Off by default. An admin may not turn it on; the owner may not before holding a factor.
    let (_, shown) = owner
        .call(Method::GET, &format!("/v1/teams/{workspace}"), None)
        .await;
    assert_eq!(shown["require_second_factor"], false, "{shown}");
    let on = Some(json!({ "required": true }));
    let (status, body) = admin.call(Method::PUT, &setting, on.clone()).await;
    assert_eq!(status, StatusCode::FORBIDDEN, "an admin: {body}");
    let (status, body) = owner.call(Method::PUT, &setting, on.clone()).await;
    assert_eq!(
        status,
        StatusCode::BAD_REQUEST,
        "it would lock the owner out: {body}"
    );
    add_authenticator(&mut owner).await;
    let (status, body) = owner.call(Method::PUT, &setting, on.clone()).await;
    assert_eq!(status, StatusCode::NO_CONTENT, "{body}");
    let (_, listed) = member.call(Method::GET, "/v1/teams", None).await;
    let listed = listed
        .as_array()
        .unwrap()
        .iter()
        .find(|t| t["id"] == workspace.to_string())
        .cloned()
        .unwrap();
    assert_eq!(listed["require_second_factor"], true, "{listed}");

    // A member without a factor reaches nothing of the team's, through any surface.
    for (status, body) in [
        member.call(Method::GET, &members, None).await,
        member
            .call(
                Method::POST,
                "/v1/actions/resources.get",
                Some(get_web.clone()),
            )
            .await,
        admin.call(Method::GET, &members, None).await,
    ] {
        assert!(is_second_factor_required(status, &body), "{status} {body}");
    }
    // The controls: a member with a factor, and the service account.
    let (status, body) = keeper
        .call(
            Method::POST,
            "/v1/actions/resources.get",
            Some(get_web.clone()),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let (status, body) = robot
        .call(
            Method::POST,
            "/v1/actions/resources.get",
            Some(get_web.clone()),
        )
        .await;
    assert_eq!(
        status,
        StatusCode::OK,
        "a service account is exempt: {body}"
    );

    // Enrolment is the member's way in; their last factor stays while the team requires one.
    let factor = add_authenticator(&mut member).await;
    let (status, body) = member.call(Method::GET, &members, None).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let (_, me) = member.call(Method::GET, "/v1/auth/me", None).await;
    let member_account = me["account"]["id"].as_str().unwrap().to_owned();
    let pool = app.inspect().clone();
    let flag = |account: String| {
        let pool = pool.clone();
        async move {
            sqlx::query_scalar::<_, bool>(
                "SELECT has_second_factor FROM one_accounts WHERE id = $1",
            )
            .bind(account)
            .fetch_one(&pool)
            .await
            .unwrap()
        }
    };
    assert!(
        flag(member_account.clone()).await,
        "the flag follows the factors"
    );
    let remove = format!("/v1/account/factors/{factor}");
    let (status, body) = member.call(Method::DELETE, &remove, None).await;
    assert_eq!(status, StatusCode::CONFLICT, "the last factor: {body}");

    // Off again: the admin without a factor is back in, and the member may drop theirs.
    let (status, body) = owner
        .call(Method::PUT, &setting, Some(json!({ "required": false })))
        .await;
    assert_eq!(status, StatusCode::NO_CONTENT, "{body}");
    let (status, body) = admin.call(Method::GET, &members, None).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let (status, body) = member.call(Method::DELETE, &remove, None).await;
    assert_eq!(status, StatusCode::NO_CONTENT, "{body}");
    assert!(!flag(member_account).await, "the flag follows the factors");

    let audited: Vec<Option<bool>> = sqlx::query_scalar(
        "SELECT (data->>'required')::boolean FROM one_audit
          WHERE workspace_id = $1 AND action = 'team.second_factor_changed' ORDER BY at, id",
    )
    .bind(workspace.to_string())
    .fetch_all(app.inspect())
    .await
    .unwrap();
    assert_eq!(audited, [Some(true), Some(false)]);
}

/// A-H23-15 and decision 28, scenario 1 as goldens: `access.check` names the role or binding that
/// allows a permission, or what is missing and (for `access:read` holders) who holds it. Dana is a
/// guest with `developer` on project `shop`; Lee is a guest whose group `release` holds `operator`
/// on production. Members ask about themselves only; an object they cannot see is not found; the
/// action answers as the route does.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[allow(
    clippy::too_many_lines,
    reason = "scenario 1's answers, each against its golden, in order"
)]
async fn access_check_explains_scenario_one() {
    let Some(app) = app().await else { return };
    let tag = ulid::Ulid::new().to_string().to_lowercase()[20..].to_owned();
    let mut owner = app.sign_in(&unique("check-owner")).await;
    let workspace = team(&mut owner).await;
    let (status, shop) = owner
        .call(
            Method::POST,
            "/v1/projects",
            Some(json!({ "name": format!("shop-{tag}"), "kind": "app" })),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{shop}");
    let slug = shop["slug"].as_str().unwrap().to_owned();
    let project_id = shop["id"].as_str().unwrap().to_owned();
    for environment in ["production", "development"] {
        let (status, body) = owner
            .call(
                Method::POST,
                "/v1/resources",
                Some(
                    json!({ "project": slug, "environment": environment, "kind": "app",
                             "name": format!("web-{environment}"),
                             "spec": { "image": "ghcr.io/acme/shop:1.4" } }),
                ),
            )
            .await;
        assert_eq!(status, StatusCode::CREATED, "{body}");
    }
    let (_, envs) = owner
        .call(
            Method::GET,
            &format!("/v1/resources/environments?project={slug}"),
            None,
        )
        .await;
    let environments = ids_by_name(&envs);
    assert!(
        envs.as_array()
            .unwrap()
            .iter()
            .any(|e| e["name"] == "production" && e["protected"] == true),
        "scenario 1 needs production protected: {envs}"
    );
    let (production, development) = (
        environments["production"].clone(),
        environments["development"].clone(),
    );
    let (_, other) = owner
        .call(
            Method::POST,
            "/v1/projects",
            Some(json!({ "name": format!("other-{tag}"), "kind": "app" })),
        )
        .await;

    let dana_email = unique("check-dana");
    let mut dana = join(&app, &mut owner, &dana_email, "guest").await;
    let dana_account = principal(&app, &dana_email).await.account().unwrap();
    let lee_email = unique("check-lee");
    join(&app, &mut owner, &lee_email, "guest").await;
    let lee_account = principal(&app, &lee_email).await.account().unwrap();
    let dana_binding = bind(
        &app,
        workspace,
        Subject::Account(dana_account.to_string()),
        Grant::Preset(Preset::Developer),
        ScopeRef::Project(project_id.clone()),
        None,
    )
    .await;
    let release = {
        let mut conn = app.inspect().acquire().await.unwrap();
        let group = bindings::create_group(&mut conn, workspace, "release", "acc_test")
            .await
            .unwrap();
        bindings::add_member(&mut conn, &group, &lee_account.to_string(), "manual")
            .await
            .unwrap();
        group
    };
    let release_binding = bind(
        &app,
        workspace,
        Subject::Group(release),
        Grant::Preset(Preset::Operator),
        ScopeRef::Environment {
            id: production.clone(),
            project: project_id.clone(),
        },
        None,
    )
    .await;
    let (_, me) = owner.call(Method::GET, "/v1/auth/me", None).await;
    // A holder is named by their name, or by their address while they have none.
    let owner_name = match me["account"]["name"].as_str() {
        Some(name) if !name.is_empty() => name.to_owned(),
        _ => me["account"]["email"].as_str().unwrap().to_owned(),
    };
    let path = format!("/v1/teams/{workspace}/access/check");
    let deploy_on = |environment: &str| json!({ "permission": "deployments:create", "scope": { "environment": environment } });

    // Dana about herself: development through her binding; production missing, nobody named.
    let (status, body) = dana
        .call(Method::POST, &path, Some(deploy_on(&development)))
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["allowed"], true, "{body}");
    assert_eq!(
        body["because"],
        format!("allowed by binding `{dana_binding}` (developer on project `{slug}`)")
    );
    assert_eq!(body["granted_by"]["binding"]["id"], dana_binding, "{body}");
    assert_eq!(body["on"], format!("environment `development` of `{slug}`"));
    let (status, body) = dana
        .call(Method::POST, &path, Some(deploy_on(&production)))
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["allowed"], false, "{body}");
    assert_eq!(
        body["because"],
        format!("missing `deployments:create` on environment `production` of `{slug}`")
    );
    assert!(
        body.get("holders").is_none(),
        "holders name other people: {body}"
    );
    // The action answers as the route does.
    let (status, acted) = dana
        .call(
            Method::POST,
            "/v1/actions/access.check",
            Some(json!({ "input": deploy_on(&production) })),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{acted}");
    assert_eq!(acted["because"], body["because"], "{acted}");

    // Dana may not ask about anyone else, nor about what she cannot see.
    let (status, body) = dana
        .call(
            Method::POST,
            &path,
            Some(json!({ "permission": "deployments:create",
                         "subject": { "account": lee_account.to_string() } })),
        )
        .await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
    let (status, body) = dana
        .call(
            Method::POST,
            &path,
            Some(json!({ "permission": "deployments:read", "scope": { "project": other["id"] } })),
        )
        .await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
    let (status, body) = dana
        .call(
            Method::POST,
            &path,
            Some(json!({ "permission": "deployments:fly" })),
        )
        .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");

    // The owner about Dana on production: the holders, by role and through a group.
    let (status, body) = owner
        .call(
            Method::POST,
            &path,
            Some(json!({ "permission": "deployments:create",
                         "subject": { "account": dana_account.to_string() },
                         "scope": { "environment": production } })),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let lee_name = body["holders"]
        .as_array()
        .unwrap()
        .iter()
        .find(|h| h["account"] == lee_account.to_string())
        .map_or_else(
            || panic!("Lee holds it through the group: {body}"),
            |h| h["name"].as_str().unwrap().to_owned(),
        );
    assert_eq!(
        body["because"],
        format!(
            "missing `deployments:create` on environment `production` of `{slug}`; holders: \
             {owner_name} (role `owner`), {lee_name} (group `release` (binding `{release_binding}`))"
        )
    );
    assert_eq!(body["holders_total"], 2, "{body}");
    // ... and about Lee: allowed through the group's binding.
    let (status, body) = owner
        .call(
            Method::POST,
            &path,
            Some(json!({ "permission": "deployments:create",
                         "subject": { "account": lee_account.to_string() },
                         "scope": { "environment": production } })),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(
        body["because"],
        format!(
            "allowed by binding `{release_binding}` of group `release` (operator on environment \
             `production` of `{slug}`)"
        )
    );
    // ... and about itself, on the workspace: its role.
    let (status, body) = owner
        .call(
            Method::POST,
            &path,
            Some(json!({ "permission": "teams:manage" })),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["because"], "allowed by the team role `owner`");
    assert_eq!(body["granted_by"], json!({ "role": "owner" }));
    assert_eq!(body["on"], "the workspace");
}
