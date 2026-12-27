//! Protected environments (spec 044 / H23): approval rules, what the `DeployApprovals` slot answers
//! from them, and the action approval requests behind `ActionApprovals`.

use axum::http::{Method, StatusCode};
use ever_one_deploy_api::approvals::{ActionApprovals, ActionDecision, ActionQuery};
use ever_one_deploy_api::pipeline::{ApprovalQuery, DeployApprovals, DeployTrigger};
use serde_json::json;

use super::{App, Client, app, join, unique};

async fn team(owner: &mut Client) -> String {
    let (status, team) = owner
        .call(
            Method::POST,
            "/v1/teams",
            Some(json!({ "name": format!("Approvals {}", ulid::Ulid::new()) })),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{team}");
    team["id"].as_str().unwrap().to_owned()
}

fn slot(app: &App) -> DeployApprovals {
    app.assembled
        .composition
        .host
        .resources_for(ever_one_plugin_api::PluginId::new("approvals"))
        .get::<DeployApprovals>()
        .unwrap()
}

/// Decisions 18 and 19: an environment without a rule needs nothing; an admin's rule asks for its
/// approvals, wait and sign-in age on what it applies to, a freeze refuses every trigger, and
/// removing the rule restores today's behaviour. Members may read rules but not change them;
/// changes are audited with the environment's scope.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_environment_rule_decides_what_a_deployment_needs() {
    let Some(app) = app().await else { return };
    let tag = ulid::Ulid::new().to_string().to_lowercase()[20..].to_owned();
    let mut owner = app.sign_in(&unique("approvals-owner")).await;
    let workspace = team(&mut owner).await;
    let (status, shop) = owner
        .call(
            Method::POST,
            "/v1/projects",
            Some(json!({ "name": format!("appr-{tag}"), "kind": "app" })),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{shop}");
    let slug = shop["slug"].as_str().unwrap().to_owned();
    let project = shop["id"].as_str().unwrap().to_owned();
    let (status, envs) = owner
        .call(
            Method::GET,
            &format!("/v1/resources/environments?project={slug}"),
            None,
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{envs}");
    let id_of = |name: &str| {
        envs.as_array()
            .unwrap()
            .iter()
            .find(|e| e["name"] == name)
            .and_then(|e| e["id"].as_str())
            .unwrap()
            .to_owned()
    };
    let production = id_of("production");
    let development = id_of("development");
    let ws = workspace.parse().unwrap();
    let ask = |environment: &str, trigger: DeployTrigger| ApprovalQuery {
        workspace: ws,
        project: project.clone(),
        environment: environment.to_owned(),
        environment_name: "production".into(),
        resource: "res_test".into(),
        trigger,
        actor: None,
    };
    let approvals = slot(&app);
    // No rule: nothing is needed (today's behaviour, decision 19).
    let none = approvals
        .requirement(&ask(&production, DeployTrigger::Manual))
        .await
        .unwrap();
    assert_eq!(none.approvals, 0);
    assert!(none.deny.is_none());

    let rule_path = format!("/v1/approvals/rules/{production}");
    let (status, body) = owner.call(Method::GET, &rule_path, None).await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
    let (status, body) = owner
        .call(
            Method::PUT,
            &rule_path,
            Some(json!({ "required_approvals": 9 })),
        )
        .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    let (status, stored) = owner
        .call(
            Method::PUT,
            &rule_path,
            Some(json!({ "required_approvals": 2, "wait_minutes": 10,
                         "recent_auth_minutes": 15, "timeout_hours": 24 })),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{stored}");
    assert_eq!(stored["project_id"], project.as_str(), "{stored}");

    let needs = approvals
        .requirement(&ask(&production, DeployTrigger::Manual))
        .await
        .unwrap();
    assert_eq!(needs.approvals, 2);
    assert_eq!(needs.wait_minutes, Some(10));
    assert_eq!(needs.recent_auth_minutes, Some(15));
    assert_eq!(
        approvals
            .requirement(&ask(&production, DeployTrigger::Rollback))
            .await
            .unwrap()
            .approvals,
        0,
        "a rollback needs no approval by default"
    );
    assert_eq!(
        approvals
            .requirement(&ask(&development, DeployTrigger::Manual))
            .await
            .unwrap()
            .approvals,
        0,
        "another environment"
    );

    // A member reads the rule but cannot change it.
    let mut member = join(&app, &mut owner, &unique("approvals-member"), "member").await;
    let (status, body) = member.call(Method::GET, &rule_path, None).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let (status, body) = member.call(Method::PUT, &rule_path, Some(json!({}))).await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{body}");

    // A freeze refuses every trigger in it, a manual one too.
    let now = time::OffsetDateTime::now_utc();
    let rfc = |t: time::OffsetDateTime| {
        t.format(&time::format_description::well_known::Rfc3339)
            .unwrap()
    };
    let (status, body) = owner
        .call(
            Method::PUT,
            &rule_path,
            Some(
                json!({ "freeze": [{ "from": rfc(now - time::Duration::hours(1)),
                                      "to": rfc(now + time::Duration::hours(1)),
                                      "reason": "quarter close" }] }),
            ),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let frozen = approvals
        .requirement(&ask(&production, DeployTrigger::Manual))
        .await
        .unwrap();
    assert!(
        frozen
            .deny
            .as_deref()
            .unwrap_or_default()
            .contains("quarter close"),
        "{frozen:?}"
    );

    // Removed: nothing is needed again.
    let (status, body) = owner.call(Method::DELETE, &rule_path, None).await;
    assert_eq!(status, StatusCode::NO_CONTENT, "{body}");
    let after = approvals
        .requirement(&ask(&production, DeployTrigger::Manual))
        .await
        .unwrap();
    assert_eq!(after.approvals, 0);
    assert!(after.deny.is_none());

    let audited: Vec<(String, Option<String>)> = sqlx::query_as(
        "SELECT action, environment_id FROM one_audit
          WHERE workspace_id = $1 AND action LIKE 'approvals.%' ORDER BY at",
    )
    .bind(&workspace)
    .fetch_all(app.inspect())
    .await
    .unwrap();
    assert_eq!(audited.len(), 3, "{audited:?}");
    assert!(
        audited
            .iter()
            .all(|(_, env)| env.as_deref() == Some(production.as_str())),
        "{audited:?}"
    );
    assert_eq!(audited[2].0, "approvals.rule_deleted");
}

fn actions_slot(app: &App) -> ActionApprovals {
    app.assembled
        .composition
        .host
        .resources_for(ever_one_plugin_api::PluginId::new("approvals"))
        .get::<ActionApprovals>()
        .unwrap()
}

async fn account_of(app: &App, email: &str) -> String {
    sqlx::query_scalar("SELECT account_id FROM one_emails WHERE email = $1")
        .bind(email)
        .fetch_one(app.inspect())
        .await
        .unwrap()
}

fn pending_id(decision: &ActionDecision) -> String {
    match decision {
        ActionDecision::Pending { request_id } => request_id.clone(),
        other => panic!("expected a pending request, got {other:?}"),
    }
}

/// Decisions 18 and 20: an action a rule holds opens a request that people decide on. Asking again
/// reuses it, another plan voids it, the requester never approves their own, a person outside the
/// approvers is refused, an approval counts only from a recent sign-in, and once enough people
/// approve the same plan goes ahead once. A rejection refuses the action with its comment, an
/// expired request refuses it too, and a freeze refuses every action.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_action_waits_for_people_to_approve_it() {
    let Some(app) = app().await else { return };
    let tag = ulid::Ulid::new().to_string().to_lowercase()[20..].to_owned();
    let owner_email = unique("act-owner");
    let mut owner = app.sign_in(&owner_email).await;
    let workspace = team(&mut owner).await;
    let (status, shop) = owner
        .call(
            Method::POST,
            "/v1/projects",
            Some(json!({ "name": format!("act-{tag}"), "kind": "app" })),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{shop}");
    let slug = shop["slug"].as_str().unwrap().to_owned();
    let (status, envs) = owner
        .call(
            Method::GET,
            &format!("/v1/resources/environments?project={slug}"),
            None,
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{envs}");
    let id_of = |name: &str| {
        envs.as_array()
            .unwrap()
            .iter()
            .find(|e| e["name"] == name)
            .and_then(|e| e["id"].as_str())
            .unwrap()
            .to_owned()
    };
    let production = id_of("production");
    let development = id_of("development");
    let ws: ever_one_core::WorkspaceId = workspace.parse().unwrap();
    let requester: ever_one_core::AccountId = account_of(&app, &owner_email).await.parse().unwrap();
    let ask = |environment: &str, plan: &str| {
        let mut q = ActionQuery::new(ws, environment, "delete", "resource:res_gone");
        q.plan_hash = Some(plan.to_owned());
        q.actor = Some(requester);
        q.reason = Some("tidy up".into());
        q
    };
    let approvals = actions_slot(&app);

    // No rule: allowed, as today.
    assert_eq!(
        approvals.require(&ask(&production, "p1")).await.unwrap(),
        ActionDecision::Allow
    );
    let rule_path = format!("/v1/approvals/rules/{production}");
    let (status, body) = owner
        .call(
            Method::PUT,
            &rule_path,
            Some(json!({ "required_approvals": 2, "applies_to": ["delete"],
                         "recent_auth_minutes": 15 })),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(
        approvals.require(&ask(&development, "p1")).await.unwrap(),
        ActionDecision::Allow,
        "another environment has no rule"
    );
    let mut restore = ask(&production, "p1");
    restore.action = "restore".into();
    assert_eq!(
        approvals.require(&restore).await.unwrap(),
        ActionDecision::Allow,
        "an action the rule does not apply to"
    );

    // Held: one open request per subject and action.
    let first = pending_id(&approvals.require(&ask(&production, "p1")).await.unwrap());
    assert!(first.starts_with("apr_"), "{first}");
    assert_eq!(
        pending_id(&approvals.require(&ask(&production, "p1")).await.unwrap()),
        first,
        "asking again reuses the open request"
    );
    let announced: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM one_outbox
          WHERE topic = $1 AND event_type = 'approval.requested' AND data->>'id' = $2",
    )
    .bind(format!("approvals:{workspace}"))
    .bind(&first)
    .fetch_one(app.inspect())
    .await
    .unwrap();
    assert_eq!(announced, 1);

    // Another plan voids it.
    let second = pending_id(&approvals.require(&ask(&production, "p2")).await.unwrap());
    assert_ne!(second, first);
    let (status, voided) = owner
        .call(
            Method::GET,
            &format!("/v1/approvals/requests/{first}"),
            None,
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{voided}");
    assert_eq!(voided["state"], "void", "{voided}");
    // The program that waited on it learns so; it does not ask anew and void the other plan.
    let mut stale = ask(&production, "p1");
    stale.request = Some(first.clone());
    match approvals.require(&stale).await.unwrap() {
        ActionDecision::Deny { reason } => assert!(reason.contains("another plan"), "{reason}"),
        other => panic!("a void request refuses: {other:?}"),
    }

    // Who decides.
    let approve = |id: &str| format!("/v1/approvals/requests/{id}:approve");
    let (status, body) = owner.call(Method::POST, &approve(&second), None).await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
    assert!(body.to_string().contains("self-approval"), "{body}");
    let (status, body) = owner
        .call(
            Method::POST,
            &format!("/v1/approvals/requests/{second}:nope"),
            None,
        )
        .await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
    let mut viewer = join(&app, &mut owner, &unique("act-viewer"), "viewer").await;
    let (status, body) = viewer.call(Method::POST, &approve(&second), None).await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
    assert!(body.to_string().contains("not-an-approver"), "{body}");
    let first_admin = unique("act-admin-1");
    let mut a1 = join(&app, &mut owner, &first_admin, "admin").await;
    let second_admin = unique("act-admin-2");
    let mut a2 = join(&app, &mut owner, &second_admin, "admin").await;
    let (status, one) = a1
        .call(
            Method::POST,
            &approve(&second),
            Some(json!({ "comment": "looks right" })),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{one}");
    assert_eq!(one["state"], "pending", "one of two: {one}");
    let (status, body) = a1.call(Method::POST, &approve(&second), None).await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    assert!(body.to_string().contains("decided"), "{body}");
    // A sign-in older than the rule's 15 minutes does not count.
    let a2_account = account_of(&app, &second_admin).await;
    sqlx::query(
        "UPDATE one_sessions SET created_at = now() - interval '1 hour' WHERE account_id = $1",
    )
    .bind(&a2_account)
    .execute(app.inspect())
    .await
    .unwrap();
    let (status, body) = a2.call(Method::POST, &approve(&second), None).await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
    assert!(body.to_string().contains("recent-sign-in"), "{body}");
    sqlx::query("UPDATE one_sessions SET created_at = now() WHERE account_id = $1")
        .bind(&a2_account)
        .execute(app.inspect())
        .await
        .unwrap();
    let (status, two) = a2.call(Method::POST, &approve(&second), None).await;
    assert_eq!(status, StatusCode::OK, "{two}");
    assert_eq!(two["state"], "approved", "{two}");
    assert_eq!(two["decisions"].as_array().unwrap().len(), 2, "{two}");

    // Approved: the same plan goes ahead, once; another plan would not have.
    assert_eq!(
        approvals.require(&ask(&production, "p2")).await.unwrap(),
        ActionDecision::Allow
    );
    let third = pending_id(&approvals.require(&ask(&production, "p2")).await.unwrap());
    assert_ne!(third, second, "an approval is used once");

    // A rejection refuses the action with its comment.
    let (status, body) = a1
        .call(
            Method::POST,
            &format!("/v1/approvals/requests/{third}:reject"),
            Some(json!({ "comment": "not during the launch" })),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["state"], "rejected", "{body}");
    let mut woken = ask(&production, "p2");
    woken.request = Some(third.clone());
    match approvals.require(&woken).await.unwrap() {
        ActionDecision::Deny { reason } => {
            assert!(reason.contains("not during the launch"), "{reason}");
        }
        other => panic!("a rejected request refuses: {other:?}"),
    }

    // An expired request refuses too, once the sweep has passed.
    let fourth = pending_id(&approvals.require(&ask(&production, "p3")).await.unwrap());
    sqlx::query(
        "UPDATE p_approvals.requests SET expires_at = now() - interval '1 minute' WHERE id = $1",
    )
    .bind(&fourth)
    .execute(app.inspect())
    .await
    .unwrap();
    super::run_job(&app, ever_one_plugin_approvals::requests::SWEEP_JOB).await;
    let mut late = ask(&production, "p3");
    late.request = Some(fourth.clone());
    assert!(matches!(
        approvals.require(&late).await.unwrap(),
        ActionDecision::Deny { .. }
    ));

    // The listing: what is pending, and the decided ones by state.
    let (status, listed) = a1
        .call(Method::GET, "/v1/approvals/requests?state=rejected", None)
        .await;
    assert_eq!(status, StatusCode::OK, "{listed}");
    assert!(
        listed
            .as_array()
            .unwrap()
            .iter()
            .any(|r| r["id"] == third.as_str()),
        "{listed}"
    );
    let (status, body) = a1
        .call(Method::GET, "/v1/approvals/requests?state=nope", None)
        .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");

    // A freeze refuses every action.
    let now = time::OffsetDateTime::now_utc();
    let rfc = |t: time::OffsetDateTime| {
        t.format(&time::format_description::well_known::Rfc3339)
            .unwrap()
    };
    let (status, body) = owner
        .call(
            Method::PUT,
            &rule_path,
            Some(json!({ "required_approvals": 1, "applies_to": ["delete"],
                         "freeze": [{ "from": rfc(now - time::Duration::hours(1)),
                                      "to": rfc(now + time::Duration::hours(1)),
                                      "reason": "quarter close" }] })),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert!(matches!(
        approvals.require(&restore).await.unwrap(),
        ActionDecision::Deny { reason } if reason.contains("quarter close")
    ));

    // Each decision is audited on the environment.
    let audited: Vec<(String, Option<String>)> = sqlx::query_as(
        "SELECT action, environment_id FROM one_audit
          WHERE workspace_id = $1 AND action LIKE 'approval.%' ORDER BY at",
    )
    .bind(&workspace)
    .fetch_all(app.inspect())
    .await
    .unwrap();
    assert_eq!(
        audited.iter().map(|(a, _)| a.as_str()).collect::<Vec<_>>(),
        [
            "approval.approved",
            "approval.approved",
            "approval.rejected"
        ],
        "{audited:?}"
    );
    assert!(
        audited
            .iter()
            .all(|(_, env)| env.as_deref() == Some(production.as_str())),
        "{audited:?}"
    );
}

/// Drives `resource`'s programs until the deployment `id` reaches `status`; the row.
async fn drive_until(
    app: &App,
    client: &mut Client,
    resource: &str,
    id: &str,
    status: &str,
) -> serde_json::Value {
    for _ in 0..super::looks(250) {
        let (_, programs) = client
            .call(
                Method::GET,
                &format!("/v1/programs?subject={resource}&status=active"),
                None,
            )
            .await;
        for p in programs.as_array().cloned().unwrap_or_default() {
            if let Some(pid) = p["id"].as_str() {
                app.drive_program(pid).await;
            }
        }
        let (code, row) = client
            .call(Method::GET, &format!("/v1/deployments/{id}"), None)
            .await;
        assert_eq!(code, StatusCode::OK, "{row}");
        if row["status"] == status {
            return row;
        }
        assert!(
            !matches!(
                row["status"].as_str(),
                Some("ready" | "error" | "canceled" | "rejected" | "skipped" | "superseded")
            ),
            "the deployment ended before `{status}`: {row}"
        );
        tokio::time::sleep(std::time::Duration::from_millis(250)).await;
    }
    panic!("the deployment never reached `{status}`");
}

/// For deployments (decision 18): a deployment that waits on a rule's approval is decided by the
/// approvers the rule names, not by every holder of `deployments:approve`, and only from a recent
/// sign-in; reading the deployment is enough to ask.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_deployment_is_decided_by_the_rules_approvers() {
    let Some(app) = app().await else { return };
    let tag = ulid::Ulid::new().to_string().to_lowercase()[20..].to_owned();
    let mut owner = app.sign_in(&unique("dpl-owner")).await;
    team(&mut owner).await;
    let (status, project) = owner
        .call(
            Method::POST,
            "/v1/projects",
            Some(json!({ "name": format!("dpl-{tag}"), "kind": "app" })),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{project}");
    let slug = project["slug"].as_str().unwrap().to_owned();
    let (status, envs) = owner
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
        .and_then(|e| e["id"].as_str())
        .unwrap()
        .to_owned();
    let (status, target) = owner
        .call(
            Method::POST,
            "/v1/compute/targets",
            Some(json!({ "kind": "fake", "name": "lab" })),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{target}");
    let image = format!("registry.ever.test/shop@sha256:{}", "6".repeat(64));
    let (status, web) = owner
        .call(
            Method::POST,
            "/v1/resources",
            Some(json!({
                "project": slug, "environment": "production", "kind": "app", "name": "web",
                "spec": { "image": image, "deploy": { "rollout": { "verify_seconds": 0 } } },
                "placement": { "target": target["id"] },
            })),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{web}");
    let resource = web["id"].as_str().unwrap().to_owned();

    let viewer_email = unique("dpl-viewer");
    let mut viewer = join(&app, &mut owner, &viewer_email, "viewer").await;
    let mut admin = join(&app, &mut owner, &unique("dpl-admin"), "admin").await;
    let viewer_account = account_of(&app, &viewer_email).await;
    let (status, body) = owner
        .call(
            Method::PUT,
            &format!("/v1/approvals/rules/{production}"),
            Some(json!({ "required_approvals": 1,
                         "approvers": [{ "account": viewer_account }],
                         "recent_auth_minutes": 15 })),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");

    let (status, started) = owner
        .call(
            Method::POST,
            &format!("/v1/deployments/resources/{resource}"),
            Some(json!({ "image": image })),
        )
        .await;
    assert_eq!(status, StatusCode::ACCEPTED, "{started}");
    let dpl = started["deployment"]["id"].as_str().unwrap().to_owned();
    drive_until(&app, &mut owner, &resource, &dpl, "waiting_approval").await;
    let approve = format!("/v1/deployments/{dpl}/approve");

    // An admin holds `deployments:approve`, but the rule names someone else.
    let (status, body) = admin.call(Method::POST, &approve, None).await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
    assert!(body.to_string().contains("not-an-approver"), "{body}");
    // The named viewer only reads deployments; an old sign-in does not count.
    sqlx::query(
        "UPDATE one_sessions SET created_at = now() - interval '1 hour' WHERE account_id = $1",
    )
    .bind(&viewer_account)
    .execute(app.inspect())
    .await
    .unwrap();
    let (status, body) = viewer.call(Method::POST, &approve, None).await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
    assert!(body.to_string().contains("recent-sign-in"), "{body}");
    sqlx::query("UPDATE one_sessions SET created_at = now() WHERE account_id = $1")
        .bind(&viewer_account)
        .execute(app.inspect())
        .await
        .unwrap();
    let (status, body) = viewer
        .call(
            Method::POST,
            &approve,
            Some(json!({ "comment": "checked the diff" })),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let row = drive_until(&app, &mut owner, &resource, &dpl, "ready").await;
    assert_eq!(row["status"], "ready", "{row}");
}

/// Decision 21: an admin of the environment lifts its freeze for a while with a typed reason (the
/// rule's approvals are still asked for), and overrides the approvals a request waits for; the
/// requester cancels a request. Each is audited and announced; a member cannot.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_admin_overrides_a_freeze_or_a_request_and_a_request_is_canceled() {
    let Some(app) = app().await else { return };
    let tag = ulid::Ulid::new().to_string().to_lowercase()[20..].to_owned();
    let owner_email = unique("ovr-owner");
    let mut owner = app.sign_in(&owner_email).await;
    let workspace = team(&mut owner).await;
    let (status, shop) = owner
        .call(
            Method::POST,
            "/v1/projects",
            Some(json!({ "name": format!("ovr-{tag}"), "kind": "app" })),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{shop}");
    let slug = shop["slug"].as_str().unwrap().to_owned();
    let project = shop["id"].as_str().unwrap().to_owned();
    let (status, envs) = owner
        .call(
            Method::GET,
            &format!("/v1/resources/environments?project={slug}"),
            None,
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{envs}");
    let id_of = |name: &str| {
        envs.as_array()
            .unwrap()
            .iter()
            .find(|e| e["name"] == name)
            .and_then(|e| e["id"].as_str())
            .unwrap()
            .to_owned()
    };
    let production = id_of("production");
    let development = id_of("development");
    let ws: ever_one_core::WorkspaceId = workspace.parse().unwrap();
    let requester: ever_one_core::AccountId = account_of(&app, &owner_email).await.parse().unwrap();
    let ask = |plan: &str| {
        let mut q = ActionQuery::new(ws, &production, "delete", "resource:res_frozen");
        q.plan_hash = Some(plan.to_owned());
        q.actor = Some(requester);
        q
    };
    let deploy = ApprovalQuery {
        workspace: ws,
        project,
        environment: production.clone(),
        environment_name: "production".into(),
        resource: "res_test".into(),
        trigger: DeployTrigger::Manual,
        actor: None,
    };
    let actions = actions_slot(&app);
    let deploys = slot(&app);
    let rfc = |t: time::OffsetDateTime| {
        t.format(&time::format_description::well_known::Rfc3339)
            .unwrap()
    };
    let now = time::OffsetDateTime::now_utc();
    let (status, body) = owner
        .call(
            Method::PUT,
            &format!("/v1/approvals/rules/{production}"),
            Some(
                json!({ "required_approvals": 1, "applies_to": ["deploy", "delete"],
                         "freeze": [{ "from": rfc(now - time::Duration::hours(1)),
                                      "to": rfc(now + time::Duration::hours(2)),
                                      "reason": "quarter close" }] }),
            ),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert!(matches!(
        actions.require(&ask("p1")).await.unwrap(),
        ActionDecision::Deny { reason } if reason.contains("quarter close")
    ));
    assert!(deploys.requirement(&deploy).await.unwrap().deny.is_some());

    // Who may lift it, and how.
    let lift = format!("/v1/approvals/rules/{production}:override");
    let mut member = join(&app, &mut owner, &unique("ovr-member"), "viewer").await;
    let reason = "hotfix for the checkout outage, agreed with on-call";
    let (status, body) = member
        .call(Method::POST, &lift, Some(json!({ "reason": reason })))
        .await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
    let (status, body) = owner
        .call(Method::POST, &lift, Some(json!({ "reason": "because" })))
        .await;
    assert_eq!(
        status,
        StatusCode::BAD_REQUEST,
        "a reason under 20 characters: {body}"
    );
    let (status, body) = owner
        .call(
            Method::POST,
            &format!("/v1/approvals/rules/{development}:override"),
            Some(json!({ "reason": reason })),
        )
        .await;
    assert_eq!(status, StatusCode::CONFLICT, "nothing to lift: {body}");
    let (status, lifted) = owner
        .call(
            Method::POST,
            &lift,
            Some(json!({ "reason": reason, "minutes": 30 })),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{lifted}");
    assert!(
        lifted["id"].as_str().unwrap().starts_with("ovr_"),
        "{lifted}"
    );

    // The freeze refuses nothing now; the approvals are still asked for.
    let required = deploys.requirement(&deploy).await.unwrap();
    assert!(required.deny.is_none(), "{required:?}");
    assert_eq!(required.approvals, 1);
    let first = pending_id(&actions.require(&ask("p1")).await.unwrap());

    // An admin overrides the request's approvals; the member cannot.
    let op = |id: &str, op: &str| format!("/v1/approvals/requests/{id}:{op}");
    let (status, body) = member
        .call(
            Method::POST,
            &op(&first, "override"),
            Some(json!({ "reason": reason })),
        )
        .await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
    let (status, overridden) = owner
        .call(
            Method::POST,
            &op(&first, "override"),
            Some(json!({ "reason": reason })),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{overridden}");
    assert_eq!(overridden["state"], "approved", "{overridden}");
    assert_eq!(overridden["override_reason"], reason, "{overridden}");
    assert_eq!(
        actions.require(&ask("p1")).await.unwrap(),
        ActionDecision::Allow,
        "the overridden request goes ahead once"
    );

    // The requester cancels a request; whoever waited on it is refused.
    let second = pending_id(&actions.require(&ask("p2")).await.unwrap());
    let (status, body) = member
        .call(Method::POST, &op(&second, "cancel"), None)
        .await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
    let (status, canceled) = owner.call(Method::POST, &op(&second, "cancel"), None).await;
    assert_eq!(status, StatusCode::OK, "{canceled}");
    assert_eq!(canceled["state"], "canceled", "{canceled}");
    let mut woken = ask("p2");
    woken.request = Some(second.clone());
    assert!(matches!(
        actions.require(&woken).await.unwrap(),
        ActionDecision::Deny { reason } if reason.contains("canceled")
    ));
    let (status, body) = owner.call(Method::POST, &op(&second, "cancel"), None).await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");

    // Audited on the environment, and announced.
    let audited: Vec<String> = sqlx::query_scalar(
        "SELECT action FROM one_audit
          WHERE workspace_id = $1 AND action IN ('approval.overridden', 'approval.canceled')
            AND environment_id = $2
          ORDER BY at",
    )
    .bind(&workspace)
    .bind(&production)
    .fetch_all(app.inspect())
    .await
    .unwrap();
    assert_eq!(
        audited,
        [
            "approval.overridden",
            "approval.overridden",
            "approval.canceled"
        ]
    );
    let announced: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM one_outbox
          WHERE topic = $1 AND event_type IN ('approval.overridden', 'approval.canceled')",
    )
    .bind(format!("approvals:{workspace}"))
    .fetch_one(app.inspect())
    .await
    .unwrap();
    assert_eq!(announced, 3);
}

/// The approval request a refused delete names (`apr_…`).
fn request_named(body: &serde_json::Value) -> String {
    let text = body.to_string();
    let at = text
        .find("apr_")
        .unwrap_or_else(|| panic!("no request in {body}"));
    text[at..]
        .chars()
        .take_while(|c| c.is_ascii_alphanumeric() || *c == '_')
        .collect()
}

/// For deletes (decision 20): a resource or environment delete the environment's rule holds answers
/// the request it waits on; once someone else approves it, the same delete goes ahead, once. A
/// freeze refuses it. Without `delete` in `applies_to`, deletes go ahead.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_delete_waits_for_its_approval() {
    let Some(app) = app().await else { return };
    let tag = ulid::Ulid::new().to_string().to_lowercase()[20..].to_owned();
    let mut owner = app.sign_in(&unique("del-owner")).await;
    team(&mut owner).await;
    let (status, project) = owner
        .call(
            Method::POST,
            "/v1/projects",
            Some(json!({ "name": format!("del-{tag}"), "kind": "app" })),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{project}");
    let slug = project["slug"].as_str().unwrap().to_owned();
    let (status, envs) = owner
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
        .and_then(|e| e["id"].as_str())
        .unwrap()
        .to_owned();
    let (status, target) = owner
        .call(
            Method::POST,
            "/v1/compute/targets",
            Some(json!({ "kind": "fake", "name": "lab" })),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{target}");
    let place = |name: &str| {
        json!({
            "project": slug, "environment": "production", "kind": "app", "name": name,
            "spec": { "image": "registry.ever.test/shop:1" },
            "placement": { "target": target["id"] },
        })
    };
    let (status, web) = owner
        .call(Method::POST, "/v1/resources", Some(place("web")))
        .await;
    assert_eq!(status, StatusCode::CREATED, "{web}");
    let (status, api) = owner
        .call(Method::POST, "/v1/resources", Some(place("api")))
        .await;
    assert_eq!(status, StatusCode::CREATED, "{api}");
    let delete = |r: &serde_json::Value| format!("/v1/resources/{}", r["id"].as_str().unwrap());

    // A rule that holds deploys only lets a delete through.
    let rule = format!("/v1/approvals/rules/{production}");
    let (status, body) = owner
        .call(Method::PUT, &rule, Some(json!({ "required_approvals": 1 })))
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let (status, body) = owner.call(Method::DELETE, &delete(&api), None).await;
    assert!(status.is_success(), "{status} {body}");

    // One that holds deletes answers the request to wait on, the same one when asked again.
    let (status, body) = owner
        .call(
            Method::PUT,
            &rule,
            Some(json!({ "required_approvals": 1, "applies_to": ["deploy", "delete"] })),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let (status, body) = owner.call(Method::DELETE, &delete(&web), None).await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    assert!(body.to_string().contains("approval-pending"), "{body}");
    let request = request_named(&body);
    let (status, body) = owner.call(Method::DELETE, &delete(&web), None).await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    assert_eq!(request_named(&body), request, "asking again reuses it");

    // Someone else approves it; the same delete goes ahead.
    let mut admin = join(&app, &mut owner, &unique("del-admin"), "admin").await;
    let (status, body) = admin
        .call(
            Method::POST,
            &format!("/v1/approvals/requests/{request}:approve"),
            None,
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["state"], "approved", "{body}");
    let (status, body) = owner.call(Method::DELETE, &delete(&web), None).await;
    assert!(status.is_success(), "{status} {body}");
    let (status, body) = owner
        .call(
            Method::GET,
            &format!("/v1/approvals/requests/{request}"),
            None,
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["state"], "used", "an approval is used once: {body}");

    // An environment's own delete asks its rule; a freeze refuses it.
    let (status, qa) = owner
        .call(
            Method::POST,
            "/v1/resources/environments",
            Some(json!({ "project": slug, "name": "qa" })),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{qa}");
    let qa = qa["id"].as_str().unwrap().to_owned();
    let now = time::OffsetDateTime::now_utc();
    let rfc = |t: time::OffsetDateTime| {
        t.format(&time::format_description::well_known::Rfc3339)
            .unwrap()
    };
    let (status, body) = owner
        .call(
            Method::PUT,
            &format!("/v1/approvals/rules/{qa}"),
            Some(json!({ "required_approvals": 1, "applies_to": ["delete"],
                         "freeze": [{ "from": rfc(now - time::Duration::hours(1)),
                                      "to": rfc(now + time::Duration::hours(1)),
                                      "reason": "release week" }] })),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let drop_qa = format!("/v1/resources/environments/{qa}");
    let (status, body) = owner.call(Method::DELETE, &drop_qa, None).await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    assert!(body.to_string().contains("approval-refused"), "{body}");
    assert!(body.to_string().contains("release week"), "{body}");
    let (status, body) = owner
        .call(
            Method::PUT,
            &format!("/v1/approvals/rules/{qa}"),
            Some(json!({ "required_approvals": 1, "applies_to": ["delete"] })),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let (status, body) = owner.call(Method::DELETE, &drop_qa, None).await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    assert!(body.to_string().contains("approval-pending"), "{body}");
}

/// A-H23-15 for approvals: the ten actions (and so the MCP tools and `ever-one approvals`) act
/// as the routes do. A rule set through an action holds a delete; the request is listed, read
/// and approved through actions; someone without `approvals:read` finds none of it; the rule is
/// removed. The listing marks what changes or stops things as destructive.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[allow(
    clippy::too_many_lines,
    reason = "one request's life through the actions, in order"
)]
async fn the_approvals_actions_act_as_the_routes_do() {
    let Some(app) = app().await else { return };
    let tag = ulid::Ulid::new().to_string().to_lowercase()[20..].to_owned();
    let mut owner = app.sign_in(&unique("act-owner")).await;
    team(&mut owner).await;
    let (status, project) = owner
        .call(
            Method::POST,
            "/v1/projects",
            Some(json!({ "name": format!("act-{tag}"), "kind": "app" })),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{project}");
    let slug = project["slug"].as_str().unwrap().to_owned();
    let (_, envs) = owner
        .call(
            Method::GET,
            &format!("/v1/resources/environments?project={slug}"),
            None,
        )
        .await;
    let production = envs
        .as_array()
        .unwrap()
        .iter()
        .find(|e| e["name"] == "production")
        .and_then(|e| e["id"].as_str())
        .unwrap()
        .to_owned();
    let (status, target) = owner
        .call(
            Method::POST,
            "/v1/compute/targets",
            Some(json!({ "kind": "fake", "name": "lab" })),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{target}");
    let (status, web) = owner
        .call(
            Method::POST,
            "/v1/resources",
            Some(json!({
                "project": slug, "environment": "production", "kind": "app", "name": "web",
                "spec": { "image": "registry.ever.test/shop:1" },
                "placement": { "target": target["id"] },
            })),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{web}");
    let delete = format!("/v1/resources/{}", web["id"].as_str().unwrap());
    let act = |name: &str| format!("/v1/actions/{name}");

    // The listing: ten actions, the ones that change or stop things marked destructive.
    let (_, listed) = owner.call(Method::GET, "/v1/actions", None).await;
    let flags: std::collections::BTreeMap<String, bool> = listed
        .as_array()
        .unwrap()
        .iter()
        .filter(|a| {
            a["name"]
                .as_str()
                .is_some_and(|n| n.starts_with("approvals."))
        })
        .map(|a| {
            (
                a["name"].as_str().unwrap().to_owned(),
                a["destructive"].as_bool().unwrap_or(false),
            )
        })
        .collect();
    assert_eq!(flags.len(), 10, "{flags:?}");
    for (name, destructive) in [
        ("approvals.rules.delete", true),
        ("approvals.rules.override", true),
        ("approvals.requests.cancel", true),
        ("approvals.requests.override", true),
        ("approvals.requests.approve", false),
        ("approvals.rules.get", false),
    ] {
        assert_eq!(flags.get(name), Some(&destructive), "{name}: {flags:?}");
    }

    // A rule set through the action holds the delete.
    let (status, body) = owner
        .call(
            Method::POST,
            &act("approvals.rules.put"),
            Some(json!({ "input": { "environment": production,
                                    "rule": { "required_approvals": 1,
                                              "applies_to": ["deploy", "delete"] } } })),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let (status, rule) = owner
        .call(
            Method::POST,
            &act("approvals.rules.get"),
            Some(json!({ "input": { "environment": production } })),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{rule}");
    assert_eq!(rule["rule"]["required_approvals"], 1, "{rule}");
    let (status, body) = owner.call(Method::DELETE, &delete, None).await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    let request = request_named(&body);

    // Listed, read and approved through the actions.
    let (status, pending) = owner
        .call(
            Method::POST,
            &act("approvals.requests.list"),
            Some(json!({ "input": { "state": "pending" } })),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{pending}");
    assert!(
        pending
            .as_array()
            .unwrap()
            .iter()
            .any(|r| r["id"] == request),
        "{pending}"
    );
    let (status, got) = owner
        .call(
            Method::POST,
            &act("approvals.requests.get"),
            Some(json!({ "input": { "request": request } })),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{got}");
    assert_eq!(got["state"], "pending", "{got}");
    // Someone who reads no approvals finds neither the request nor the rule (controls).
    let mut guest = join(&app, &mut owner, &unique("act-guest"), "guest").await;
    for (name, input) in [
        ("approvals.requests.get", json!({ "request": request })),
        ("approvals.rules.get", json!({ "environment": production })),
    ] {
        let (status, body) = guest
            .call(Method::POST, &act(name), Some(json!({ "input": input })))
            .await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{name}: {body}");
    }
    let mut admin = join(&app, &mut owner, &unique("act-admin"), "admin").await;
    let (status, approved) = admin
        .call(
            Method::POST,
            &act("approvals.requests.approve"),
            Some(json!({ "input": { "request": request, "comment": "checked the plan" } })),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{approved}");
    assert_eq!(approved["state"], "approved", "{approved}");
    let (status, body) = owner.call(Method::DELETE, &delete, None).await;
    assert!(status.is_success(), "{status} {body}");

    // The rule goes through its action too.
    let (status, body) = owner
        .call(
            Method::POST,
            &act("approvals.rules.delete"),
            Some(json!({ "input": { "environment": production } })),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let (status, body) = owner
        .call(
            Method::POST,
            &act("approvals.rules.get"),
            Some(json!({ "input": { "environment": production } })),
        )
        .await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
}
