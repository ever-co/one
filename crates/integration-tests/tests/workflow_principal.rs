//! Spec 082 / H61 on real Postgres: a workflow run (`Principal::Workflow`) is authorised exactly as
//! the account that saved the workflow, never more and only in the workflow's workspace, and its
//! audit rows carry the workflow, the run and the step. Skips (with a message) when `DATABASE_URL`
//! is not set.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::print_stderr,
    reason = "assertions in tests are the point; a skip message is for the human running them"
)]

use std::sync::Arc;

use ever_one_core::{AccountId, Authorizer as _, OneError, Principal, SessionId, WorkspaceId};
use ever_one_db::PgPool;
use ever_one_tenancy::TenancyAuthorizer;
use ever_one_tenancy::roles::Catalog;
use serde_json::json;
use sqlx::Row as _;

async fn pool() -> Option<PgPool> {
    let Ok(url) = std::env::var("DATABASE_URL") else {
        eprintln!("DATABASE_URL not set; skipping (run `just db`)");
        return None;
    };
    let pool = ever_one_db::connect(&url, 5).await.expect("connect");
    for set in [
        ever_one_db::core_migration_set(),
        ever_one_audit::migration_set(),
        ever_one_auth::migration_set(),
        ever_one_tenancy::migration_set(),
    ] {
        ever_one_db::apply(&pool, &set).await.expect("migrations");
    }
    Some(pool)
}

async fn account(pool: &PgPool, name: &str) -> AccountId {
    let id = AccountId::new();
    sqlx::query("INSERT INTO one_accounts (id, name) VALUES ($1, $2)")
        .bind(id.to_string())
        .bind(name)
        .execute(pool)
        .await
        .unwrap();
    id
}

async fn team(pool: &PgPool, owner: AccountId) -> WorkspaceId {
    let mut conn = pool.acquire().await.unwrap();
    ever_one_tenancy::workspaces::create(
        &mut conn,
        owner,
        &format!("Flows {}", ulid::Ulid::new()),
        false,
    )
    .await
    .unwrap()
}

/// A run of a workflow `account` saved holding `permissions`, with `method` satisfied.
fn run_with(
    account: AccountId,
    workspace: WorkspaceId,
    permissions: &[&str],
    method: Option<&str>,
) -> Principal {
    Principal::Workflow {
        on_behalf_of: account,
        workspace,
        workflow: "wfl_01J9ZQ8XW3V5T7Y2K4M6N8P0RS".into(),
        run: "wfr_01J9ZQ8XW3V5T7Y2K4M6N8P0RT".into(),
        step: Some("backup".into()),
        team_sso: false,
        sign_in_method: method.map(str::to_owned),
        permissions: permissions.iter().map(|p| (*p).to_owned()).collect(),
    }
}

/// A run of a workflow `account` saved in person: it holds what the account held then (what the
/// `flows` plugin stores with the version).
async fn saved_by(
    authorizer: &TenancyAuthorizer,
    account: AccountId,
    workspace: WorkspaceId,
) -> Principal {
    let person = Principal::Account {
        account,
        session: SessionId::new(),
    };
    let held: Vec<String> = authorizer
        .effective_permissions(&person, workspace)
        .await
        .unwrap()
        .unwrap_or_default()
        .into_iter()
        .collect();
    let held: Vec<&str> = held.iter().map(String::as_str).collect();
    run_with(account, workspace, &held, None)
}

fn catalog() -> Arc<Catalog> {
    Arc::new(Catalog::new(["flows:read", "flows:run", "backups:run"]))
}

/// A-H61-6's principal: a run is allowed exactly when its saver is (control: the saver without
/// the permission is refused through it), and never outside the workflow's workspace.
#[tokio::test]
async fn a_workflow_run_is_authorised_exactly_as_its_saver() {
    let Some(pool) = pool().await else { return };
    let owner = account(&pool, "owner").await;
    let viewer = account(&pool, "viewer").await;
    let workspace = team(&pool, owner).await;
    {
        let mut conn = pool.acquire().await.unwrap();
        ever_one_tenancy::workspaces::upsert_member(&mut conn, workspace, viewer, "viewer")
            .await
            .unwrap();
    }
    let authorizer = TenancyAuthorizer::new(pool.clone(), catalog());
    let person = |account| Principal::Account {
        account,
        session: SessionId::new(),
    };

    for who in [owner, viewer] {
        for permission in [
            "teams:read",
            "teams:manage",
            "flows:read",
            "flows:run",
            "backups:run",
            "audit:read",
        ] {
            let directly = authorizer
                .authorize(&person(who), workspace, permission)
                .await
                .is_ok();
            let through_run = authorizer
                .authorize(
                    &saved_by(&authorizer, who, workspace).await,
                    workspace,
                    permission,
                )
                .await
                .is_ok();
            assert_eq!(directly, through_run, "{permission}");
        }
    }
    // The control the comparison rests on: the viewer lacks `backups:run`, the owner holds it.
    let viewer_run = saved_by(&authorizer, viewer, workspace).await;
    assert!(matches!(
        authorizer
            .authorize(&viewer_run, workspace, "backups:run")
            .await,
        Err(OneError::Forbidden(_))
    ));
    authorizer
        .authorize(
            &saved_by(&authorizer, owner, workspace).await,
            workspace,
            "backups:run",
        )
        .await
        .unwrap();

    // Never outside its workspace, even where the saver could act as themselves.
    let elsewhere = team(&pool, viewer).await;
    authorizer
        .authorize(&person(viewer), elsewhere, "teams:manage")
        .await
        .unwrap();
    assert!(matches!(
        authorizer
            .authorize(&viewer_run, elsewhere, "teams:read")
            .await,
        Err(OneError::NotFound(_))
    ));
    assert_eq!(
        ever_one_tenancy::active_workspace(&pool, &viewer_run)
            .await
            .unwrap(),
        workspace
    );
    // A saver who left the team takes the run's rights with them.
    {
        let mut conn = pool.acquire().await.unwrap();
        ever_one_tenancy::workspaces::remove_member(&mut conn, workspace, viewer)
            .await
            .unwrap();
    }
    assert!(
        authorizer
            .authorize(&viewer_run, workspace, "teams:read")
            .await
            .is_err()
    );
}

/// A run holds at most what its saver held when saving (a key's scopes, a role since lost),
/// whatever the account's role grants now (control: saved with it, it is allowed).
#[tokio::test]
async fn a_run_holds_at_most_what_its_saver_held_when_saving() {
    let Some(pool) = pool().await else { return };
    let owner = account(&pool, "owner").await;
    let workspace = team(&pool, owner).await;
    let authorizer = TenancyAuthorizer::new(pool.clone(), catalog());
    // Saved through a key scoped to reading: the owner's role grants `backups:run`, the run not.
    let scoped = run_with(owner, workspace, &["teams:read", "flows:read"], None);
    assert!(matches!(
        authorizer
            .authorize(&scoped, workspace, "backups:run")
            .await,
        Err(OneError::Forbidden(_))
    ));
    authorizer
        .authorize(&scoped, workspace, "teams:read")
        .await
        .unwrap();
    let held = authorizer
        .effective_permissions(&scoped, workspace)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        held.into_iter().collect::<Vec<_>>(),
        ["flows:read", "teams:read"]
    );
    // Saved with no permission at all: nothing (not "no narrowing", as for a key without scopes).
    let nothing = run_with(owner, workspace, &[], None);
    assert!(
        authorizer
            .authorize(&nothing, workspace, "teams:read")
            .await
            .is_err()
    );
    // Control: saved holding it, it is allowed.
    let full = run_with(owner, workspace, &["backups:run"], None);
    authorizer
        .authorize(&full, workspace, "backups:run")
        .await
        .unwrap();
    // And never more than the role grants now: a viewer's run saved with `backups:run` (a role
    // since lowered) is refused.
    let viewer = account(&pool, "viewer").await;
    {
        let mut conn = pool.acquire().await.unwrap();
        ever_one_tenancy::workspaces::upsert_member(&mut conn, workspace, viewer, "viewer")
            .await
            .unwrap();
    }
    assert!(matches!(
        authorizer
            .authorize(
                &run_with(viewer, workspace, &["backups:run"], None),
                workspace,
                "backups:run"
            )
            .await,
        Err(OneError::Forbidden(_))
    ));
}

/// A workflow keeps the sign-in it was saved from; a team that requires another method refuses its
/// runs (control: saved after signing in that way, it runs).
#[tokio::test]
async fn a_run_keeps_the_sign_in_it_was_saved_from() {
    let Some(pool) = pool().await else { return };
    let owner = account(&pool, "owner").await;
    let workspace = team(&pool, owner).await;
    let authorizer = TenancyAuthorizer::new(pool.clone(), catalog());
    let before = run_with(owner, workspace, &["teams:read"], None);
    // Control: the team requires nothing yet.
    authorizer
        .authorize(&before, workspace, "teams:read")
        .await
        .unwrap();
    {
        let mut conn = pool.acquire().await.unwrap();
        ever_one_tenancy::workspaces::set_sso(&mut conn, workspace, Some("sso:cfg_flows"))
            .await
            .unwrap();
    }
    assert!(matches!(
        authorizer.authorize(&before, workspace, "teams:read").await,
        Err(OneError::Forbidden(_))
    ));
    let other_method = run_with(owner, workspace, &["teams:read"], Some("github"));
    assert!(
        authorizer
            .authorize(&other_method, workspace, "teams:read")
            .await
            .is_err()
    );
    let after = run_with(owner, workspace, &["teams:read"], Some("sso:cfg_flows"));
    authorizer
        .authorize(&after, workspace, "teams:read")
        .await
        .unwrap();
}

/// A deleted account's workflows stop acting (its memberships stay for the record); control: before
/// the deletion, and another member's runs, act.
#[tokio::test]
async fn a_deleted_savers_workflows_stop_acting() {
    let Some(pool) = pool().await else { return };
    let owner = account(&pool, "owner").await;
    let member = account(&pool, "member").await;
    let workspace = team(&pool, owner).await;
    {
        let mut conn = pool.acquire().await.unwrap();
        ever_one_tenancy::workspaces::upsert_member(&mut conn, workspace, member, "member")
            .await
            .unwrap();
    }
    let authorizer = TenancyAuthorizer::new(pool.clone(), catalog());
    let run = run_with(member, workspace, &["teams:read"], None);
    authorizer
        .authorize(&run, workspace, "teams:read")
        .await
        .unwrap();
    assert_eq!(
        ever_one_tenancy::active_workspace(&pool, &run)
            .await
            .unwrap(),
        workspace
    );
    sqlx::query("UPDATE one_accounts SET deleted_at = now() WHERE id = $1")
        .bind(member.to_string())
        .execute(&pool)
        .await
        .unwrap();
    assert!(matches!(
        authorizer.authorize(&run, workspace, "teams:read").await,
        Err(OneError::NotFound(_))
    ));
    assert!(
        ever_one_tenancy::active_workspace(&pool, &run)
            .await
            .is_err()
    );
    // The membership row stays for the team to see and remove.
    let mut conn = pool.acquire().await.unwrap();
    assert!(
        ever_one_tenancy::workspaces::role_of(&mut conn, workspace, member)
            .await
            .unwrap()
            .is_some()
    );
    // Control: the owner's runs still act.
    authorizer
        .authorize(
            &run_with(owner, workspace, &["teams:read"], None),
            workspace,
            "teams:read",
        )
        .await
        .unwrap();
}

#[tokio::test]
async fn a_workflow_runs_audit_rows_name_the_workflow_run_and_step() {
    let Some(pool) = pool().await else { return };
    let owner = account(&pool, "owner").await;
    let workspace = team(&pool, owner).await;
    let run = run_with(owner, workspace, &["backups:run"], None);
    let person = Principal::Account {
        account: owner,
        session: SessionId::new(),
    };
    let mut tx = pool.begin().await.unwrap();
    let by_run = ever_one_audit::record(
        &mut tx,
        &ever_one_audit::Entry::new(&run, "backups.run")
            .in_workspace(workspace)
            .data(json!({ "backup": "bkp_1" })),
    )
    .await
    .unwrap();
    let by_person = ever_one_audit::record(
        &mut tx,
        &ever_one_audit::Entry::new(&person, "backups.run")
            .in_workspace(workspace)
            .data(json!({ "backup": "bkp_2" })),
    )
    .await
    .unwrap();
    tx.commit().await.unwrap();

    let row = |id: ulid::Ulid| {
        let pool = pool.clone();
        async move {
            let row = sqlx::query("SELECT actor, data FROM one_audit WHERE id = $1")
                .bind(id.to_string())
                .fetch_one(&pool)
                .await
                .unwrap();
            let actor: serde_json::Value = row.get(0);
            let data: serde_json::Value = row.get(1);
            (actor, data)
        }
    };
    let (actor, data) = row(by_run).await;
    assert_eq!(actor["kind"], "workflow");
    assert_eq!(actor["on_behalf_of"], json!(owner.to_string()));
    assert_eq!(
        data,
        json!({ "backup": "bkp_1", "flow": {
            "workflow": "wfl_01J9ZQ8XW3V5T7Y2K4M6N8P0RS",
            "run": "wfr_01J9ZQ8XW3V5T7Y2K4M6N8P0RT",
            "step": "backup" } })
    );
    // Control: a person's row carries no workflow.
    let (actor, data) = row(by_person).await;
    assert_eq!(actor["kind"], "account");
    assert_eq!(data, json!({ "backup": "bkp_2" }));
}
