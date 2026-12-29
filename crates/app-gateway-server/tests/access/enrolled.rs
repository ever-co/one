//! A second administrator cannot remove the gateway's enrolled owner.
//! Failures to audit do not leave partial holds or revoked sessions.
use super::{
    Answered, Decision, Event, Fixture, Form, HOME, Head, Peer, Shell, StoreOp, ask, cookie,
    first_setup, running, system_clock,
};
use ever_one_app_gateway_core::{Person, Session, SessionKind};
use serde_json::{Value, json};
use sqlx::{SqlitePool, sqlite::SqliteConnectOptions};

async fn update(shell: &Shell, browser: &str, action: &str, payload: Value) -> u16 {
    let start = ask(shell, "/.ever/admin/v1/access", None, Some(browser)).await;
    assert_eq!(start.status, 200);
    let form = start
        .fields
        .iter()
        .find(|(k, _)| k.eq_ignore_ascii_case("x-ever-form-token"))
        .unwrap()
        .1
        .clone();
    let head = Head {
        method: "POST".into(),
        host: HOME.into(),
        path: format!("/.ever/admin/v1/{action}"),
        query: None,
        peer: Peer::LocalSocket,
        fields: vec![
            ("cookie".into(), browser.into()),
            ("content-type".into(), "application/json".into()),
            ("origin".into(), format!("https://{HOME}").into()),
            ("x-ever-form-token".into(), form),
        ],
    };
    let mut body = Form(payload.to_string().into_bytes());
    let reply = shell
        .event(Event::Request(head), system_clock()(), &mut body)
        .await
        .unwrap();
    let Decision::Answer(reply) = reply else {
        panic!("expected an answer")
    };
    reply.status
}

async fn db(fixture: &Fixture) -> SqlitePool {
    SqlitePool::connect_with(SqliteConnectOptions::new().filename(fixture.state.join("store.db")))
        .await
        .unwrap()
}

#[tokio::test]
async fn a_workspace_administrator_cannot_remove_the_enrolled_owner() {
    let (fixture, signed) = Fixture::new();
    let (store, node, shell) = fixture.open().await;
    let owner = cookie(&first_setup(&shell, &node, &signed).await);
    let db = db(&fixture).await;
    let enrolled: String = sqlx::query_scalar("SELECT person FROM gtw_enrollment WHERE one=1")
        .fetch_one(&db)
        .await
        .unwrap();
    let at = system_clock()();
    let other = "other-admin";
    let session = Session {
        hash: running::session_hash(other),
        kind: SessionKind::Home,
        sid: "ses_other".into(),
        host: HOME.into(),
        person: Person {
            id: "per_ada".into(),
            source: "src_1".into(),
            ..Person::default()
        },
        signed_in_at: at,
        seen_at: at,
        ends_at: at + running::DAY,
    };
    let op = StoreOp::SessionPut {
        session: Box::new(session),
        replaces: None,
    };
    assert!(matches!(store.step(&op, &[]).await, Answered::Done));
    let browser = format!("__Host-ever_home={other}");
    assert_eq!(
        update(
            &shell,
            &browser,
            "people/remove",
            json!({"person":enrolled})
        )
        .await,
        403
    );
    assert_eq!(
        ask(&shell, "/.ever/admin/v1/access", None, Some(&owner))
            .await
            .status,
        200
    );
    let count: i64 =
        sqlx::query_scalar("SELECT count(*) FROM gtw_audit WHERE action = 'person.remove'")
            .fetch_one(&db)
            .await
            .unwrap();
    assert_eq!(count, 0);
    db.close().await;
    store.close().await;
}

#[tokio::test]
async fn a_failed_audit_preserves_sessions_and_a_successful_hold_survives_restart() {
    let (fixture, signed) = Fixture::new();
    let (store, node, shell) = fixture.open().await;
    let owner = cookie(&first_setup(&shell, &node, &signed).await);
    let app = running::signed_in_at(&store, "ses_second", system_clock()()).await;
    let read = StoreOp::SessionGet {
        hash: running::session_hash(&app),
    };
    let db = db(&fixture).await;
    sqlx::query("CREATE TRIGGER broken_audit BEFORE INSERT ON gtw_audit WHEN NEW.action='person.pause' BEGIN SELECT RAISE(FAIL,'fixture'); END").execute(&db).await.unwrap();
    let hold = json!({"person":"per_ben","revision":1});
    let pause = "people/pause";
    assert_eq!(update(&shell, &owner, pause, hold.clone()).await, 503);
    assert!(matches!(
        store.step(&read, &[]).await,
        Answered::Session(Some(_))
    ));
    sqlx::query("DROP TRIGGER broken_audit")
        .execute(&db)
        .await
        .unwrap();
    assert_eq!(update(&shell, &owner, pause, hold).await, 200);
    let count:i64=sqlx::query_scalar("SELECT count(*) FROM gtw_audit WHERE action='person.pause' AND target='per_ben' AND change IS NOT NULL")
        .fetch_one(&db).await.unwrap();
    assert_eq!(count, 1);
    db.close().await;
    drop(shell);
    drop(node);
    store.close().await;
    let (store, _, shell) = fixture.open().await;
    assert!(matches!(
        store.step(&read, &[]).await,
        Answered::Session(None)
    ));
    let restore = json!({"person":"per_ben","revision":2});
    assert_eq!(update(&shell, &owner, "people/resume", restore).await, 200);
    assert!(matches!(
        store.step(&read, &[]).await,
        Answered::Session(None)
    ));
    store.close().await;
}
