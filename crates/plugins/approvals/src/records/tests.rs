//! Run with an empty disposable database, never the application's database.
#![allow(clippy::unwrap_used, clippy::expect_used, reason = "assertion inputs")]

use super::*;
use ever_one_approvals_api::{ApprovalKind, Effect};
use ever_one_core::{AccountId, Principal, SessionId};
use sqlx::PgPool;
use std::sync::Arc;

struct Rights;

impl ApprovalKind for Rights {
    fn id(&self) -> &'static str {
        "app.rights"
    }
    fn review(&self, payload: &Value) -> Result<Rule, OneError> {
        if payload["access"].as_str().is_none() {
            return Err(OneError::invalid("missing access"));
        }
        Ok(Rule {
            title: "Grant access".into(),
            effect: Effect::Write,
            permission: "app-gateway:manage",
            changes: true,
        })
    }
}

async fn setup() -> (PgPool, Records, Question) {
    let dir = std::env::var("ONE_APPROVAL_TEST_SOCKET").unwrap();
    let options = sqlx::postgres::PgConnectOptions::new()
        .socket(dir)
        .database("postgres")
        .username(&std::env::var("USER").unwrap());
    let pool = PgPool::connect_with(options).await.unwrap();
    sqlx::query("CREATE SCHEMA p_approvals")
        .execute(&pool)
        .await
        .unwrap();
    sqlx::raw_sql(include_str!(
        "../../../../db/migrations/20261020000100_core_outbox.sql"
    ))
    .execute(&pool)
    .await
    .unwrap();
    for migration in crate::MIGRATIONS {
        sqlx::raw_sql(migration.sql).execute(&pool).await.unwrap();
    }
    let kinds = ApprovalKinds::default();
    kinds
        .bound("app-gateway", &["app.rights"])
        .unwrap()
        .register(Arc::new(Rights))
        .unwrap();
    let q = Question {
        workspace: WorkspaceId::new(),
        kind: "app.rights".into(),
        environment: "env_1".into(),
        subject: "app_demo".into(),
        requester: Some(AccountId::new()),
        program: None,
        payload: json!({"access":"invited"}),
        facts: json!({}),
        claims: json!({"text":"test"}),
        bound_to: format!("sha256:{}", "a".repeat(64)),
    };
    (
        pool.clone(),
        Records {
            pool,
            kinds,
            programs: None,
        },
        q,
    )
}

async fn ask(records: &Records, pool: &PgPool, q: &Question) -> Ticket {
    let mut tx = pool.begin().await.unwrap();
    let t = records.ask(&mut tx, q).await.unwrap();
    tx.commit().await.unwrap();
    t
}

async fn grant(records: &Records, pool: &PgPool, q: &Question, t: &Ticket) -> Consumption {
    let mut tx = pool.begin().await.unwrap();
    let result = records.consume(&mut tx, t, q).await.unwrap();
    tx.commit().await.unwrap();
    result
}

fn yes(t: &Ticket, q: &Question) -> Answer {
    Answer {
        version: t.version,
        decision: "approve".into(),
        comment: None,
        payload_hash: t.payload_hash.clone(),
        bound_to: q.bound_to.clone(),
    }
}

fn reviewer(principal: &Principal) -> Reviewer<'_> {
    Reviewer {
        principal,
        permission: "app-gateway:manage",
        person: true,
    }
}

async fn answer(
    records: &Records,
    pool: &PgPool,
    ws: WorkspaceId,
    t: &Ticket,
    person: &Reviewer<'_>,
    body: &Answer,
) -> Result<Review, OneError> {
    let mut tx = pool.begin().await.unwrap();
    let r = records.answer(&mut tx, ws, &t.id, person, body).await?;
    tx.commit().await.unwrap();
    Ok(r)
}

async fn refusal_cases(records: &Records, pool: &PgPool, q: &Question, t: &Ticket) {
    let ws = q.workspace;
    let principal = Principal::Account {
        account: AccountId::new(),
        session: SessionId::new(),
    };
    let other = reviewer(&principal);
    let asker = Principal::Account {
        account: q.requester.unwrap(),
        session: SessionId::new(),
    };
    let key = Principal::ApiKey {
        account: AccountId::new(),
        workspace: ws,
        key: "key1".into(),
        team_sso: false,
    };
    let body = yes(t, q);
    for who in [
        reviewer(&asker),
        reviewer(&key),
        Reviewer {
            person: false,
            ..reviewer(&principal)
        },
        Reviewer {
            permission: "deployments:approve",
            ..reviewer(&principal)
        },
    ] {
        assert!(answer(records, pool, ws, t, &who, &body).await.is_err());
    }
    for wrong in [
        Answer {
            version: 2,
            ..body.clone()
        },
        Answer {
            payload_hash: "changed".into(),
            ..body.clone()
        },
        Answer {
            bound_to: "other".into(),
            ..body.clone()
        },
        Answer {
            decision: "changes".into(),
            ..body.clone()
        },
    ] {
        assert!(answer(records, pool, ws, t, &other, &wrong).await.is_err());
    }
    assert!(
        answer(records, pool, WorkspaceId::new(), t, &other, &body)
            .await
            .is_err()
    );
    let mut conn = pool.acquire().await.unwrap();
    assert!(
        crate::requests::get(&mut conn, ws, &t.id, false)
            .await
            .unwrap()
            .is_none()
    );
    assert!(
        crate::requests::list(&mut conn, ws, None, 20)
            .await
            .unwrap()
            .is_empty()
    );
    assert_eq!(
        read(&mut conn, ws, &t.id, false).await.unwrap().state,
        "pending"
    );
}

async fn revisions(records: &Records, pool: &PgPool, mut q: Question) {
    q.subject = "app_review".into();
    let ws = q.workspace;
    let t = ask(records, pool, &q).await;
    let principal = Principal::Account {
        account: AccountId::new(),
        session: SessionId::new(),
    };
    let other = reviewer(&principal);
    let mut body = yes(&t, &q);
    body.decision = "changes".into();
    body.comment = Some("Limit access".into());
    answer(records, pool, ws, &t, &other, &body).await.unwrap();
    let mut tx = pool.begin().await.unwrap();
    assert!(records.revise(&mut tx, &t, &q).await.is_err());
    q.payload = json!({"access":"selected"});
    let next = records.revise(&mut tx, &t, &q).await.unwrap();
    assert_eq!(next.version, 2);
    assert_eq!(t.id, next.id);
    assert_ne!(t.payload_hash, next.payload_hash);
    assert!(records.revise(&mut tx, &t, &q).await.is_err());
    tx.commit().await.unwrap();
    assert!(
        answer(records, pool, ws, &t, &other, &yes(&t, &q))
            .await
            .is_err()
    );
    answer(records, pool, ws, &next, &other, &yes(&next, &q))
        .await
        .unwrap();
    assert_eq!(grant(records, pool, &q, &t).await, Consumption::Denied);
    assert!(!records.approved(&t, &q).await.unwrap());
    let mut different = q.clone();
    different.bound_to = format!("sha256:{}", "e".repeat(64));
    assert!(!records.approved(&next, &different).await.unwrap());
    assert!(records.approved(&next, &q).await.unwrap());
    assert_eq!(grant(records, pool, &q, &next).await, Consumption::Granted);
    assert!(!records.approved(&next, &q).await.unwrap());

    let t = ask(records, pool, &q).await;
    let mut reject = yes(&t, &q);
    reject.decision = "reject".into();
    answer(records, pool, ws, &t, &other, &reject)
        .await
        .unwrap();
    assert_eq!(grant(records, pool, &q, &t).await, Consumption::Denied);
}

#[tokio::test]
#[ignore = "empty PostgreSQL on ONE_APPROVAL_TEST_SOCKET"]
async fn one_browser_decision_for_one_release() {
    let (pool, records, mut q) = setup().await;
    let ws = q.workspace;
    revisions(&records, &pool, q.clone()).await;
    let (old, copy) = tokio::join!(ask(&records, &pool, &q), ask(&records, &pool, &q));
    assert_eq!(old, copy);
    refusal_cases(&records, &pool, &q, &old).await;
    assert_eq!(grant(&records, &pool, &q, &old).await, Consumption::Denied);
    let principal = Principal::Account {
        account: AccountId::new(),
        session: SessionId::new(),
    };
    let other = reviewer(&principal);
    let stale = yes(&old, &q);
    q.bound_to = format!("sha256:{}", "b".repeat(64));
    let ticket = ask(&records, &pool, &q).await;
    assert_ne!(old.id, ticket.id);
    assert!(
        answer(&records, &pool, ws, &old, &other, &stale)
            .await
            .is_err()
    );
    let body = yes(&ticket, &q);
    let (one, two) = tokio::join!(
        answer(&records, &pool, ws, &ticket, &other, &body),
        answer(&records, &pool, ws, &ticket, &other, &body)
    );
    assert_ne!(one.is_ok(), two.is_ok());
    let (a, b) = tokio::join!(
        grant(&records, &pool, &q, &ticket),
        grant(&records, &pool, &q, &ticket)
    );
    assert_ne!(a, b);
    assert_eq!(
        grant(&records, &pool, &q, &ticket).await,
        Consumption::Denied
    );

    let t = ask(&records, &pool, &q).await;
    answer(&records, &pool, ws, &t, &other, &yes(&t, &q))
        .await
        .unwrap();
    let mut changed = q.clone();
    changed.bound_to = format!("sha256:{}", "c".repeat(64));
    assert_eq!(
        grant(&records, &pool, &changed, &t).await,
        Consumption::Denied
    );
    assert_eq!(grant(&records, &pool, &q, &t).await, Consumption::Denied);

    let t = ask(&records, &pool, &q).await;
    sqlx::query("UPDATE p_approvals.requests SET expires_at = now() WHERE id = $1")
        .bind(&t.id)
        .execute(&pool)
        .await
        .unwrap();
    records.expire(&pool).await.unwrap();
    let mut conn = pool.acquire().await.unwrap();
    assert_eq!(
        read(&mut conn, ws, &t.id, false).await.unwrap().state,
        "expired"
    );
    let leaked: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM one_outbox WHERE data ? 'payload' OR data ? 'claims'",
    )
    .fetch_one(&mut *conn)
    .await
    .unwrap();
    assert_eq!(leaked, 0);
}
