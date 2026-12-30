//! Private protocol and storage tests.
use super::*;
use axum::http::Request;
use tower::ServiceExt as _;

async fn fixture() -> sqlx::Result<Arc<Local>> {
    Local::open(
        std::path::Path::new(":memory:"),
        &["NOTES".into(), "OTHER".into()],
        "run-1".into(),
    )
    .await
}

async fn call(
    local: &Arc<Local>,
    endpoint: &str,
    token: &str,
    options: Value,
    body: Vec<u8>,
) -> Response {
    let request = Request::post(format!("/v1/{endpoint}"))
        .header("x-ever-binding", token)
        .header("x-ever-options", B64.encode(options.to_string()))
        .body(Body::from(body));
    let Ok(request) = request else {
        panic!("bad fixture")
    };
    let Ok(response) = local.router().oneshot(request).await;
    response
}

#[tokio::test]
async fn only_an_authorized_namespace_receives_the_binary_value() -> Result<()> {
    let local = fixture().await?;
    let token = local.transport_key();
    let opts = json!({"key":"ü/%_?","metadata":{"id":3}});
    let key = json!({"key":"ü/%_?"});
    let value = vec![0, 255, 1, 128];
    for (name, auth) in [
        ("NOTES/put", ""),
        ("NOTES/put", "other"),
        ("UNKNOWN/put", &token),
    ] {
        assert_eq!(
            call(&local, name, auth, opts.clone(), value.clone())
                .await
                .status(),
            403
        );
    }
    assert_eq!(
        call(&local, "NOTES/put", &token, opts, value.clone())
            .await
            .status(),
        200
    );
    assert_eq!(
        call(&local, "OTHER/get", &token, key.clone(), vec![])
            .await
            .status(),
        404
    );
    let response = call(&local, "NOTES/get", &token, key.clone(), vec![]).await;
    assert_eq!(response.status(), 200);
    let meta = B64
        .decode(&response.headers()["x-ever-meta"])
        .map_err(|_| Fault::Invalid)?;
    let info: Value = serde_json::from_slice(&meta).map_err(|_| Fault::Invalid)?;
    assert_eq!(
        info,
        json!({"version":1,"expiration":null,"metadata":{"id":3}})
    );
    assert_eq!(
        to_bytes(response.into_body(), 1024)
            .await
            .map_err(|_| Fault::Invalid)?,
        value
    );
    for _ in 0..2 {
        assert_eq!(
            call(&local, "NOTES/delete", &token, key.clone(), vec![])
                .await
                .status(),
            204
        );
    }
    assert_eq!(
        call(&local, "NOTES/get", &token, key, vec![])
            .await
            .status(),
        404
    );
    Ok(())
}

#[tokio::test]
async fn concurrent_writers_and_expired_or_replaced_revisions() -> Result<()> {
    let local = fixture().await?;
    let db = &local.db;
    let mut opts = Options {
        key: Some("id".into()),
        expiration_ttl: Some(60),
        if_version: Some(0),
        ..Options::default()
    };
    let (a, b) = tokio::join!(
        store::put(db, "NOTES", &opts, b"a", 10),
        store::put(db, "NOTES", &opts, b"b", 10)
    );
    assert!(matches!(
        (a, b),
        (Ok(1), Err(Fault::Conflict)) | (Err(Fault::Conflict), Ok(1))
    ));
    assert_eq!(store::get(db, "NOTES", "id", 69).await?.1["expiration"], 70);
    assert_eq!(store::get(db, "NOTES", "id", 70).await, Err(Fault::Missing));
    assert_eq!(
        store::list(db, "NOTES", &Options::default(), 70).await?["keys"],
        json!([])
    );
    assert_eq!(store::put(db, "NOTES", &opts, b"again", 70).await?, 2);
    opts.if_version = Some(1);
    assert_eq!(
        store::put(db, "NOTES", &opts, b"stale", 70).await,
        Err(Fault::Conflict)
    );
    store::delete(db, "NOTES", "id").await?;
    opts.if_version = Some(0);
    assert_eq!(store::put(db, "NOTES", &opts, b"new", 70).await?, 3);
    store::sweep(db, 130).await?;
    assert_eq!(store::get(db, "NOTES", "id", 69).await, Err(Fault::Missing));
    Ok(())
}

#[tokio::test]
async fn list_uses_literal_prefix_and_exclusive_cursor() -> Result<()> {
    let local = fixture().await?;
    let db = &local.db;
    for key in ["é/%_b", "é/xxy", "é/%_a", "foo"] {
        let opts = Options {
            key: Some(key.into()),
            ..Options::default()
        };
        store::put(db, "NOTES", &opts, b"testing", 1).await?;
    }
    let mut list = Options {
        prefix: Some("é/%_".into()),
        limit: Some(1),
        ..Options::default()
    };
    let first = store::list(db, "NOTES", &list, 2).await?;
    assert_eq!(first["list_complete"], false);
    assert_eq!(first["keys"][0]["name"], "é/%_a");
    list.cursor = first["cursor"].as_str().map(str::to_owned);
    let final_page = store::list(db, "NOTES", &list, 2).await?;
    assert_eq!(final_page["list_complete"], true);
    assert_eq!(final_page["keys"][0]["name"], "é/%_b");
    assert_eq!(final_page["cursor"], Value::Null);
    list.prefix = Some("foo".into());
    assert_eq!(
        store::list(db, "NOTES", &list, 2).await,
        Err(Fault::Invalid)
    );
    Ok(())
}

#[tokio::test]
async fn enforce_limits_before_applying_a_write() -> Result<()> {
    let local = fixture().await?;
    let token = local.transport_key();
    for (opts, bytes, status) in [
        (json!({"key":""}), 0, 400),
        (json!({"key":"x","extra":true}), 0, 400),
        (
            json!({"key":"x","expiration":300,"expirationTtl":90}),
            0,
            400,
        ),
        (json!({"key":"x","expirationTtl":59}), 0, 413),
        (json!({"key":"x","metadata":"0".repeat(1023)}), 0, 413),
        (json!({"key":"é".repeat(257)}), 0, 413),
        (json!({"key":"x"}), MAX_VALUE + 1, 413),
        (
            json!({"key":"é".repeat(256),"metadata":"0".repeat(1022)}),
            MAX_VALUE,
            200,
        ),
    ] {
        let response = call(&local, "NOTES/put", &token, opts, vec![0; bytes]).await;
        assert_eq!(response.status(), status);
        if status == 413 {
            assert_eq!(
                response.headers()["content-type"],
                "application/problem+json"
            );
        }
    }
    assert_eq!(
        store::get(&local.db, "NOTES", "x", now()).await,
        Err(Fault::Missing)
    );
    assert_eq!(
        call(&local, "NOTES/list", &token, json!({"limit":1001}), vec![])
            .await
            .status(),
        413
    );
    for _ in 0..RATE {
        local.charge("OTHER")?;
    }
    assert_eq!(
        call(&local, "OTHER/get", &token, json!({"key":"x"}), vec![])
            .await
            .status(),
        429
    );
    local.charge("NOTES")?;
    Ok(())
}

#[tokio::test]
async fn only_declared_database_commands_reach_the_private_listener() -> Result<()> {
    let mut local = fixture().await?;
    Local::prepare(
        &mut local,
        vec![Database {
            name: "DB".into(),
            path: None,
            migrations: vec![(
                "0001.sql".into(),
                "CREATE TABLE messages(label TEXT)".into(),
            )],
        }],
    )
    .await
    .map_err(|_| Fault::Storage)?;
    let token = local.transport_key();
    let commands = json!([{"sql":"INSERT INTO messages(label) VALUES (?1)","args":["private"]},
        {"sql":"SELECT label FROM messages","args":[]}])
    .to_string()
    .into_bytes();
    for (route, key, expected) in [
        ("DB/query", "", 403),
        ("DB/query", "other", 403),
        ("UNKNOWN/query", &token, 403),
        ("DB/put", &token, 403),
        ("NOTES/query", &token, 413),
    ] {
        assert_eq!(
            call(&local, route, key, json!({}), commands.clone())
                .await
                .status(),
            expected
        );
    }
    let result = call(&local, "DB/query", &token, json!({}), commands).await;
    assert_eq!(result.status(), 200);
    let bytes = to_bytes(result.into_body(), MAX_VALUE)
        .await
        .map_err(|_| Fault::Storage)?;
    let report: Value = serde_json::from_slice(&bytes).map_err(|_| Fault::Invalid)?;
    assert_eq!(report[1]["results"], json!([{"label":"private"}]));
    let broken = json!([{"sql":"SELECT secret FROM confidential","args":[]}]);
    let problem = call(
        &local,
        "DB/query",
        &token,
        json!({}),
        broken.to_string().into_bytes(),
    )
    .await;
    assert_eq!(problem.status(), 400);
    let bytes = to_bytes(problem.into_body(), MAX_VALUE)
        .await
        .map_err(|_| Fault::Storage)?;
    assert!(!String::from_utf8_lossy(&bytes).contains("confidential"));
    Ok(())
}
