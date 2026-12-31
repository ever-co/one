//! A-H68-22. Use real browser sessions, the action registry, current
//! workspace selector, domain slot and signed release bytes.
use super::{Client, Method, StatusCode, Value, WorkspaceId, app, json, unique};
use crate::e2e::{full_key, keyed};
use ever_one_app_release::{
    Source,
    private::testing::{document, signed_container},
    publisher_digest, verify,
};
use ever_one_crypto::ecdsa::generate_p256;
use ever_one_deploy_api::pipeline::AppSigners;

async fn call(user: &mut Client, action: &str, input: &Value, expected: StatusCode) -> Value {
    let (status, result) = user
        .call(
            Method::POST,
            &format!("/v1/actions/app-document.signers.{action}"),
            Some(json!({"input":input})),
        )
        .await;
    assert_eq!(status, expected, "{action}: {result}");
    result
}

async fn workspace(owner: &mut Client) -> WorkspaceId {
    let (status, me) = owner.call(Method::GET, "/v1/auth/me", None).await;
    assert_eq!(status, StatusCode::OK);
    me["workspace"]["id"].as_str().unwrap().parse().unwrap()
}

fn registration(ws: WorkspaceId, pem: &str) -> Value {
    json!({"workspace_id":ws.to_string(),"name":"Example Publisher","fingerprint":publisher_digest(pem).unwrap(),"public_key":pem,
          "valid_from":"2020-01-01T00:00:00Z","valid_until":"2099-01-01T00:00:00Z"})
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn workspace_issuer_is_independent_of_personal_trust_and_live_at_each_stage() {
    let Some(app) = app().await else { return };
    let mut owner = app.sign_in(&unique("issuer")).await;
    let mut other = app.sign_in(&unique("issuer-other")).await;
    let ws = workspace(&mut owner).await;
    let foreign = workspace(&mut other).await;
    let issuers = app
        .assembled
        .composition
        .host
        .resources()
        .get::<AppSigners>()
        .unwrap();
    let mut cli = keyed(&app, &full_key(&mut owner).await);
    let (key, pem) = generate_p256().unwrap();
    let digest = publisher_digest(&pem).unwrap();
    let add = registration(ws, &pem);
    let revoke = json!({"workspace_id":ws.to_string(),"fingerprint":digest});
    let source = Source::parse("https://github.com/acme/notes").unwrap();
    let bytes = signed_container(&document(8080, "/ready"), &key).unwrap();
    assert!(verify(&source, None, &bytes, &pem).is_ok());
    assert!(issuers.approved(ws, &digest).await.is_err());
    call(&mut cli, "add", &add, StatusCode::FORBIDDEN).await;
    owner.csrf = false;
    call(&mut owner, "add", &add, StatusCode::FORBIDDEN).await;
    owner.csrf = true;
    let mut mismatch = add.clone();
    mismatch["fingerprint"] = json!(format!("sha256:{}", "0".repeat(64)));
    let invalid = call(&mut owner, "add", &mismatch, StatusCode::BAD_REQUEST).await;
    assert!(!invalid.to_string().contains("PUBLIC KEY"));
    assert!(issuers.approved(ws, &digest).await.is_err());
    for first in [true, false] {
        assert_eq!(
            call(&mut owner, "add", &add, StatusCode::OK).await["changed"],
            first
        );
    }
    let approved = issuers.approved(ws, &digest).await.unwrap();
    let package = verify(&source, None, &bytes, &approved).unwrap();
    assert_eq!(package.publisher_digest(), digest);
    assert!(issuers.approved(foreign, &digest).await.is_err());
    assert_eq!(
        call(&mut other, "list", &json!({}), StatusCode::OK).await["signers"],
        json!([])
    );
    call(&mut other, "withdraw", &revoke, StatusCode::FORBIDDEN).await;
    call(&mut other, "add", &add, StatusCode::FORBIDDEN).await;
    call(
        &mut other,
        "withdraw",
        &json!({"fingerprint":digest,"workspace_id":foreign.to_string()}),
        StatusCode::NOT_FOUND,
    )
    .await;
    let state = call(&mut cli, "list", &json!({}), StatusCode::OK).await;
    assert_eq!(state["signers"][0]["state"], "active");
    assert!(!state.to_string().contains("PUBLIC KEY"));
    let mut extended = add.clone();
    extended["valid_until"] = json!("2100-01-01T00:00:00Z");
    call(&mut owner, "add", &extended, StatusCode::CONFLICT).await;
    call(&mut cli, "withdraw", &revoke, StatusCode::FORBIDDEN).await;
    assert!(issuers.approved(ws, &digest).await.is_ok());
    for first in [true, false] {
        assert_eq!(
            call(&mut owner, "withdraw", &revoke, StatusCode::OK).await["changed"],
            first
        );
    }
    assert!(
        issuers
            .approved(ws, package.publisher_digest())
            .await
            .is_err()
    );
    call(&mut owner, "add", &add, StatusCode::CONFLICT).await;
    assert_eq!(
        call(&mut owner, "list", &json!({}), StatusCode::OK).await["signers"][0]["state"],
        "withdrawn"
    );
    let rows: Vec<(String, Value)> = sqlx::query_as(
        "SELECT event_type,data FROM one_outbox WHERE data->>'fingerprint'=$1 ORDER BY event_type",
    )
    .bind(&digest)
    .fetch_all(app.inspect())
    .await
    .unwrap();
    assert_eq!(rows.len(), 2);
    assert_eq!(rows[0].0, "app_document.signer_added");
    assert_eq!(rows[1].0, "app_document.signer_withdrawn");
    assert!(
        rows.iter()
            .all(|(_, v)| v["workspace_id"] == ws.to_string()
                && !v.to_string().contains("PUBLIC KEY"))
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn workspace_signer_window_and_stored_key_must_both_match() {
    let Some(app) = app().await else { return };
    let mut owner = app.sign_in(&unique("issuer-time")).await;
    let ws = workspace(&mut owner).await;
    let issuers = app
        .assembled
        .composition
        .host
        .resources()
        .get::<AppSigners>()
        .unwrap();
    let (_, pem) = generate_p256().unwrap();
    let digest = publisher_digest(&pem).unwrap();
    let mut request = registration(ws, &pem);
    request["valid_from"] = json!("2098-01-01T00:00:00Z");
    call(&mut owner, "add", &request, StatusCode::OK).await;
    assert!(issuers.approved(ws, &digest).await.is_err());
    assert_eq!(
        call(&mut owner, "list", &json!({}), StatusCode::OK).await["signers"][0]["state"],
        "scheduled"
    );
    sqlx::query("UPDATE p_app_document.signers SET from_at=now()-INTERVAL '2 days',until_at=now()-INTERVAL '1 day' WHERE workspace_id=$1")
        .bind(ws.to_string()).execute(app.inspect()).await.unwrap();
    assert!(issuers.approved(ws, &digest).await.is_err());
    assert_eq!(
        call(&mut owner, "list", &json!({}), StatusCode::OK).await["signers"][0]["state"],
        "expired"
    );
    // Change the key without changing the registered digest.
    let (_, different) = generate_p256().unwrap();
    let mut jwk = ever_one_crypto::ecdsa::public_jwk(&different).unwrap();
    jwk["kid"] = json!(ever_one_crypto::ecdsa::kid_of(&pem).unwrap());
    sqlx::query("UPDATE p_app_document.signers SET until_at=now()+INTERVAL '1 day',public_jwk=$2 WHERE workspace_id=$1")
        .bind(ws.to_string()).bind(jwk).execute(app.inspect()).await.unwrap();
    assert!(issuers.approved(ws, &digest).await.is_err());
}

async fn check_public_release(client: &mut Client, input: &Value, expected: StatusCode) -> Value {
    let (status, data) = client
        .call(
            Method::POST,
            "/v1/actions/app-document.packages.verify",
            Some(json!({"input":input})),
        )
        .await;
    assert_eq!(status, expected);
    assert!(!data.to_string().contains("PUBLIC KEY"));
    assert!(!data.to_string().contains("signature"));
    data
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn workspace_package_checks_reopen_every_byte_without_granting_rights() {
    let Some(app) = app().await else { return };
    let mut owner = app.sign_in(&unique("pkg-owner")).await;
    let mut other = app.sign_in(&unique("pkg-other")).await;
    let ws = workspace(&mut owner).await;
    let foreign = workspace(&mut other).await;
    let mut cli = keyed(&app, &full_key(&mut owner).await);
    let (key, pem) = generate_p256().unwrap();
    let digest = publisher_digest(&pem).unwrap();
    let source = Source::parse("https://github.com/acme/notes").unwrap();
    let mut bytes = signed_container(&document(8080, "/ready"), &key).unwrap();
    bytes.push(b'\n');
    let signed = verify(&source, None, &bytes, &pem).unwrap();
    let input = json!({"workspace_id":ws.to_string(),
        "repository":source.repository(),"tag":signed.details().tag,"publisher":digest,
        "package":signed.details().digest, "attachment":signed.envelope_digest(),
        "release":std::str::from_utf8(&bytes).unwrap()});
    check_public_release(&mut cli, &input, StatusCode::FORBIDDEN).await;
    call(&mut owner, "add", &registration(ws, &pem), StatusCode::OK).await;
    let report = check_public_release(&mut cli, &input, StatusCode::OK).await;
    assert_eq!(report["workspace"], ws.to_string());
    assert_eq!(report["status"], "verified");
    for field in ["repository", "tag", "publisher", "package", "attachment"] {
        assert_eq!(report["identity"][field], input[field]);
    }
    assert_eq!(report["identity"]["document"], signed.document_digest());
    assert_eq!(report["identity"]["form"], "container");
    assert!(report["identity"].get("release").is_none());
    check_public_release(&mut other, &input, StatusCode::FORBIDDEN).await;
    let mut swapped = input.clone();
    swapped["workspace_id"] = json!(foreign.to_string());
    check_public_release(&mut other, &swapped, StatusCode::FORBIDDEN).await;
    for (field, replacement) in [
        ("repository", json!("https://github.com/acme/other")),
        ("tag", json!("v2.0.0")),
        ("attachment", input["package"].clone()),
        ("package", input["attachment"].clone()),
        (
            "release",
            json!(input["release"].as_str().unwrap().trim_end()),
        ),
        (
            "release",
            json!(
                input["release"]
                    .as_str()
                    .unwrap()
                    .replace("v1.0.0", "v1.0.1")
            ),
        ),
    ] {
        let mut wrong = input.clone();
        wrong[field] = replacement;
        check_public_release(&mut cli, &wrong, StatusCode::BAD_REQUEST).await;
    }
    let (_, other_key) = generate_p256().unwrap();
    call(
        &mut owner,
        "add",
        &registration(ws, &other_key),
        StatusCode::OK,
    )
    .await;
    let mut wrong = input.clone();
    wrong["publisher"] = json!(publisher_digest(&other_key).unwrap());
    check_public_release(&mut cli, &wrong, StatusCode::BAD_REQUEST).await;
    call(
        &mut owner,
        "withdraw",
        &json!({"workspace_id":ws.to_string(),"fingerprint":digest}),
        StatusCode::OK,
    )
    .await;
    check_public_release(&mut cli, &input, StatusCode::FORBIDDEN).await;
}
