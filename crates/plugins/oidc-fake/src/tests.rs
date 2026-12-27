use std::collections::HashMap;
use std::sync::Arc;
use std::time::{Duration, Instant};

use axum::Router;
use axum::body::Body;
use axum::http::{HeaderMap, Request, StatusCode, header};
use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use ever_one_http_api::{HttpSurface, PublicUrl};
use ever_one_oauth::oidc::{
    Authorize, ClientAuth, IdTokenClaims, MAX_ANSWER, Metadata, OidcError, authorize_url,
    metadata_from, token_request,
};
use ever_one_plugin_api::{Plugin, PluginContext, Resources};
use serde_json::{Value, json};
use tower::ServiceExt as _;

use super::{FakeOidcPlugin, Issuer, MANIFEST, OTHER_ISSUER, now, routes, s256, signing_key};

const PUBLIC: &str = "http://127.0.0.1:4000";
const REDIRECT: &str = "http://127.0.0.1:4000/v1/sso-oidc/callback/01J0CONFIG";
/// A PKCE verifier and its S256 challenge.
const VERIFIER: &str = "dBjftJeZ4CVP-mJ92K27uhbUJU1p1r_wW1gFWFOEjXk";
const CHALLENGE: &str = "ngF5GsXcbwljx6u133FFr3Xht9xooA_DuaX_3QwODtc";

fn app() -> Router {
    routes(Arc::new(Issuer::new(PUBLIC, signing_key().unwrap())))
}

fn issuer_of(tenant: &str) -> String {
    format!("{PUBLIC}/oidc-fake/{tenant}")
}

struct Answer {
    status: StatusCode,
    headers: HeaderMap,
    body: Vec<u8>,
}

impl Answer {
    fn json(&self) -> Value {
        serde_json::from_slice(&self.body).unwrap()
    }

    fn location(&self) -> url::Url {
        url::Url::parse(self.headers[header::LOCATION].to_str().unwrap()).unwrap()
    }

    fn redirect_query(&self) -> HashMap<String, String> {
        assert_eq!(self.status, StatusCode::FOUND, "{:?}", self.text());
        self.location().query_pairs().into_owned().collect()
    }

    fn text(&self) -> String {
        String::from_utf8_lossy(&self.body).into_owned()
    }
}

async fn send(app: &Router, request: Request<Body>) -> Answer {
    let response = app.clone().oneshot(request).await.unwrap();
    let status = response.status();
    let headers = response.headers().clone();
    let body = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .unwrap()
        .to_vec();
    Answer {
        status,
        headers,
        body,
    }
}

async fn get(app: &Router, uri: &str, bearer: Option<&str>) -> Answer {
    let mut request = Request::get(uri);
    if let Some(token) = bearer {
        request = request.header(header::AUTHORIZATION, format!("Bearer {token}"));
    }
    send(app, request.body(Body::empty()).unwrap()).await
}

async fn post_json(app: &Router, uri: &str, body: &Value) -> Answer {
    let request = Request::post(uri)
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(body.to_string()))
        .unwrap();
    send(app, request).await
}

/// The token request exactly as `ever_one_oauth::oidc::exchange` builds it.
async fn exchange(
    app: &Router,
    tenant: &str,
    client_id: &str,
    auth: ClientAuth<'_>,
    code: &str,
    verifier: &str,
    redirect_uri: &str,
) -> Answer {
    let (basic, form) = token_request(client_id, auth, code, verifier, redirect_uri);
    let body = url::form_urlencoded::Serializer::new(String::new())
        .extend_pairs(form)
        .finish();
    let mut request = Request::post(format!("/oidc-fake/{tenant}/token"))
        .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded");
    if let Some(basic) = basic {
        request = request.header(header::AUTHORIZATION, basic);
    }
    send(app, request.body(Body::from(body)).unwrap()).await
}

fn authorize_uri(tenant: &str, client_id: &str, extra: &[(&str, &str)]) -> String {
    let mut q = url::form_urlencoded::Serializer::new(String::new());
    q.extend_pairs([
        ("response_type", "code"),
        ("client_id", client_id),
        ("redirect_uri", REDIRECT),
        ("scope", "openid email profile"),
        ("state", "st"),
        ("nonce", "n0"),
        ("code_challenge", CHALLENGE),
        ("code_challenge_method", "S256"),
    ]);
    q.extend_pairs(extra);
    format!("/oidc-fake/{tenant}/authorize?{}", q.finish())
}

async fn queue(app: &Router, tenant: &str, sub: &str) {
    let identity = json!({
        "sub": sub,
        "email": format!("{sub}@acme.test"),
        "email_verified": true,
        "name": "Ada Lovelace",
    });
    let answer = post_json(app, &format!("/oidc-fake/{tenant}/next"), &identity).await;
    assert_eq!(answer.status, StatusCode::NO_CONTENT);
}

/// Queues `sub` and runs authorize: the redirect's query (`code`, `state`, `iss`).
async fn code_for(
    app: &Router,
    tenant: &str,
    client_id: &str,
    sub: &str,
) -> HashMap<String, String> {
    queue(app, tenant, sub).await;
    get(app, &authorize_uri(tenant, client_id, &[]), None)
        .await
        .redirect_query()
}

async fn knobs(app: &Router, tenant: &str, knobs: &Value) -> StatusCode {
    post_json(app, &format!("/oidc-fake/{tenant}/knobs"), knobs)
        .await
        .status
}

async fn discover(app: &Router, tenant: &str) -> Result<Metadata, OidcError> {
    let doc = get(
        app,
        &format!("/oidc-fake/{tenant}/.well-known/openid-configuration"),
        None,
    )
    .await;
    assert_eq!(doc.status, StatusCode::OK);
    metadata_from(&issuer_of(tenant), &doc.body, true, false)
}

/// The token verifies against the key the tenant's `jwks` publishes.
async fn assert_signed_by_jwks(app: &Router, tenant: &str, id_token: &str) {
    let jwks = get(app, &format!("/oidc-fake/{tenant}/jwks"), None)
        .await
        .json();
    let part = |k: &str| {
        URL_SAFE_NO_PAD
            .decode(jwks["keys"][0][k].as_str().unwrap())
            .unwrap()
    };
    let (signed, signature) = id_token.rsplit_once('.').unwrap();
    ring::signature::RsaPublicKeyComponents {
        n: part("n"),
        e: part("e"),
    }
    .verify(
        &ring::signature::RSA_PKCS1_2048_8192_SHA256,
        signed.as_bytes(),
        &URL_SAFE_NO_PAD.decode(signature).unwrap(),
    )
    .unwrap();
}

fn context(config: Value, public: &str) -> PluginContext {
    PluginContext::with_resources(
        MANIFEST.id,
        config,
        Resources::new().with(PublicUrl(public.into())),
    )
}

#[tokio::test]
async fn refuses_off_loopback() {
    for public in [
        "https://one.example.com",
        "http://127.0.0.1.nip.io:3000",
        "http://127.0.0.1@one.example.com",
        "http://10.0.0.5:3000",
        "http://[2001:db8::1]:3000",
        "ftp://localhost",
        "not a url",
        "",
    ] {
        let plugin = FakeOidcPlugin::new();
        let error = plugin
            .init(&context(json!({ "enabled": true }), public))
            .await
            .expect_err(public);
        assert!(error.to_string().contains("loopback"), "{public}: {error}");
        assert!(plugin.root_router().is_none(), "{public}");
    }
    // Off, it is inert wherever it runs.
    let plugin = FakeOidcPlugin::new();
    plugin
        .init(&context(Value::Null, "https://one.example.com"))
        .await
        .unwrap();
    assert!(plugin.root_router().is_none());
    for public in [
        "http://localhost:3000",
        "http://127.0.0.1:3000/",
        "http://[::1]:3000",
    ] {
        let plugin = FakeOidcPlugin::new();
        plugin
            .init(&context(json!({ "enabled": true }), public))
            .await
            .unwrap();
        assert!(plugin.root_router().is_some(), "{public}");
    }
    assert!(
        FakeOidcPlugin::new()
            .configure(&json!({ "enabled": true, "capture": true }))
            .is_err()
    );
}

#[tokio::test]
async fn codes_are_single_use_and_pkce_bound() {
    let app = app();
    let t = "single";
    assert_eq!(s256(VERIFIER), CHALLENGE);

    // A wrong verifier is refused, and the attempt spends the code.
    let q = code_for(&app, t, "web", "u1").await;
    assert_eq!(q["state"], "st");
    let wrong = "x".repeat(43);
    let a = exchange(
        &app,
        t,
        "web",
        ClientAuth::None,
        &q["code"],
        &wrong,
        REDIRECT,
    )
    .await;
    assert_eq!(a.status, StatusCode::BAD_REQUEST);
    assert_eq!(a.json()["error"], "invalid_grant");
    let a = exchange(
        &app,
        t,
        "web",
        ClientAuth::None,
        &q["code"],
        VERIFIER,
        REDIRECT,
    )
    .await;
    assert_eq!(
        a.json()["error"],
        "invalid_grant",
        "spent by its first exchange"
    );

    // The right verifier works once.
    let q = code_for(&app, t, "web", "u1").await;
    let a = exchange(
        &app,
        t,
        "web",
        ClientAuth::None,
        &q["code"],
        VERIFIER,
        REDIRECT,
    )
    .await;
    assert_eq!(a.status, StatusCode::OK, "{}", a.text());
    assert_eq!(a.headers[header::CACHE_CONTROL], "no-store");
    assert!(a.json()["id_token"].is_string());
    let replay = exchange(
        &app,
        t,
        "web",
        ClientAuth::None,
        &q["code"],
        VERIFIER,
        REDIRECT,
    )
    .await;
    assert_eq!(replay.json()["error"], "invalid_grant");

    // A code is bound to its redirect URI and its client, and needs a verifier.
    let q = code_for(&app, t, "web", "u1").await;
    let elsewhere = "http://127.0.0.1:4000/v1/sso-oidc/callback/OTHER";
    let a = exchange(
        &app,
        t,
        "web",
        ClientAuth::None,
        &q["code"],
        VERIFIER,
        elsewhere,
    )
    .await;
    assert_eq!(a.json()["error"], "invalid_grant");
    let q = code_for(&app, t, "web", "u1").await;
    let a = exchange(
        &app,
        t,
        "other",
        ClientAuth::None,
        &q["code"],
        VERIFIER,
        REDIRECT,
    )
    .await;
    assert_eq!(a.json()["error"], "invalid_grant");
    let q = code_for(&app, t, "web", "u1").await;
    let a = exchange(&app, t, "web", ClientAuth::None, &q["code"], "", REDIRECT).await;
    assert_eq!(a.json()["error"], "invalid_grant");

    // Without S256, authorize answers the client with an error and no code.
    queue(&app, t, "u1").await;
    let plain = authorize_uri(t, "web", &[("code_challenge_method", "plain")]);
    let back = get(
        &app,
        &plain.replace("&code_challenge_method=S256", ""),
        None,
    )
    .await
    .redirect_query();
    assert_eq!(back["error"], "invalid_request");
    assert_eq!(back["state"], "st");
    assert!(!back.contains_key("code"));
}

#[tokio::test]
async fn the_oidc_client_accepts_what_it_issues() {
    let app = app();
    let issuer = issuer_of("acme");
    let secret = "s3cret: &+%";
    let client = json!({ "client_id": "one", "client_secret": secret, "auth": "basic" });
    let a = post_json(&app, "/oidc-fake/acme/clients", &client).await;
    assert_eq!(a.status, StatusCode::NO_CONTENT);

    let meta = discover(&app, "acme").await.unwrap();
    assert_eq!(meta.signing_algs, ["RS256"]);
    assert!(meta.iss_param_supported);
    assert_eq!(meta.token_endpoint, format!("{issuer}/token"));
    assert_eq!(meta.userinfo_endpoint, Some(format!("{issuer}/userinfo")));

    queue(&app, "acme", "ada").await;
    let url = authorize_url(
        &meta,
        &Authorize {
            client_id: "one",
            redirect_uri: REDIRECT,
            state: "st",
            nonce: "n0",
            challenge: CHALLENGE,
            login_hint: Some("ada@acme.test"),
        },
    );
    let url = url::Url::parse(&url).unwrap();
    let a = get(
        &app,
        &format!("{}?{}", url.path(), url.query().unwrap()),
        None,
    )
    .await;
    assert!(a.location().as_str().starts_with(REDIRECT));
    let q = a.redirect_query();
    assert_eq!(
        (q["state"].as_str(), q["iss"].as_str()),
        ("st", issuer.as_str())
    );

    // A Basic client must use Basic, with its secret; neither failure spends the code.
    let code = q["code"].as_str();
    let a = exchange(
        &app,
        "acme",
        "one",
        ClientAuth::Post(secret),
        code,
        VERIFIER,
        REDIRECT,
    )
    .await;
    assert_eq!(
        (a.status, a.json()["error"].clone()),
        (StatusCode::UNAUTHORIZED, json!("invalid_client"))
    );
    let a = exchange(
        &app,
        "acme",
        "one",
        ClientAuth::Basic("nope"),
        code,
        VERIFIER,
        REDIRECT,
    )
    .await;
    assert_eq!(a.status, StatusCode::UNAUTHORIZED);
    let a = exchange(
        &app,
        "acme",
        "one",
        ClientAuth::Basic(secret),
        code,
        VERIFIER,
        REDIRECT,
    )
    .await;
    assert_eq!(a.status, StatusCode::OK, "{}", a.text());
    let answer = a.json();
    assert_eq!(answer["token_type"], "Bearer");
    assert_eq!(answer["expires_in"], 3600);

    let id_token = answer["id_token"].as_str().unwrap();
    let claims = IdTokenClaims::parse(id_token).unwrap();
    claims.validate(&meta, "one", "n0", now()).unwrap();
    assert_eq!(claims.alg, "RS256");
    assert_eq!(claims.sub, "ada");
    assert_eq!(claims.email.as_deref(), Some("ada@acme.test"));
    assert_eq!(claims.email_verified, Some(true));
    assert_eq!(claims.name.as_deref(), Some("Ada Lovelace"));

    assert_signed_by_jwks(&app, "acme", id_token).await;

    // Userinfo answers the bearer with the same subject; anyone else gets 401.
    let access = answer["access_token"].as_str().unwrap();
    let info = get(&app, "/oidc-fake/acme/userinfo", Some(access))
        .await
        .json();
    assert_eq!(info["sub"], "ada");
    assert_eq!(info["email"], "ada@acme.test");
    let a = get(&app, "/oidc-fake/acme/userinfo", Some("guess")).await;
    assert_eq!(a.status, StatusCode::UNAUTHORIZED);
    let a = get(&app, "/oidc-fake/acme/userinfo", None).await;
    assert_eq!(a.status, StatusCode::UNAUTHORIZED);

    // A tenant is a path segment of plain characters.
    let a = get(&app, "/oidc-fake/a%20b/jwks", None).await;
    assert_eq!(a.status, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn knobs_bend_discovery_and_tokens() {
    let app = app();
    let t = "bent";
    assert_eq!(
        knobs(
            &app,
            t,
            &json!({ "issuer_override": "https://impostor.example" })
        )
        .await,
        StatusCode::NO_CONTENT
    );
    assert_eq!(discover(&app, t).await, Err(OidcError::IssuerMismatch));

    knobs(&app, t, &json!({ "discovery_redirect": true })).await;
    let path = format!("/oidc-fake/{t}/.well-known/openid-configuration");
    let a = get(&app, &path, None).await;
    assert_eq!(a.status, StatusCode::FOUND);
    let moved = a.location();
    let a = get(
        &app,
        &format!("{}?{}", moved.path(), moved.query().unwrap()),
        None,
    )
    .await;
    assert_eq!(a.status, StatusCode::OK);

    knobs(&app, t, &json!({ "oversize": true })).await;
    assert!(get(&app, &path, None).await.body.len() > MAX_ANSWER);

    knobs(&app, t, &json!({ "delay_ms": 60 })).await;
    let started = Instant::now();
    get(&app, &path, None).await;
    assert!(started.elapsed() >= Duration::from_millis(60));

    knobs(&app, t, &json!({ "iss_param": "none" })).await;
    assert!(!discover(&app, t).await.unwrap().iss_param_supported);
    assert!(!code_for(&app, t, "one", "ada").await.contains_key("iss"));
    knobs(&app, t, &json!({ "iss_param": "wrong" })).await;
    assert_eq!(code_for(&app, t, "one", "ada").await["iss"], OTHER_ISSUER);
    knobs(&app, t, &json!({ "iss_param": "missing" })).await;
    assert!(discover(&app, t).await.unwrap().iss_param_supported);
    assert!(!code_for(&app, t, "one", "ada").await.contains_key("iss"));

    // A typo is refused rather than ignored.
    assert_eq!(
        knobs(&app, t, &json!({ "nonse": "omit" })).await,
        StatusCode::UNPROCESSABLE_ENTITY
    );

    let token = async |bent: Value| {
        assert_eq!(knobs(&app, t, &bent).await, StatusCode::NO_CONTENT);
        let q = code_for(&app, t, "one", "ada").await;
        let a = exchange(
            &app,
            t,
            "one",
            ClientAuth::None,
            &q["code"],
            VERIFIER,
            REDIRECT,
        )
        .await;
        a.json()
    };
    let meta = discover(&app, t).await.unwrap();
    let answer = token(json!({
        "nonce": "omit",
        "aud": "multi_without_azp",
        "expired": true,
        "userinfo_sub": "other",
        "email": "userinfo",
    }))
    .await;
    let claims = IdTokenClaims::parse(answer["id_token"].as_str().unwrap()).unwrap();
    assert_eq!(claims.nonce, None);
    assert_eq!(claims.aud, ["one", "someone-else"]);
    assert_eq!(claims.azp, None);
    assert!(claims.exp < now() - 60);
    assert_eq!(
        (claims.email.as_deref(), claims.email_verified),
        (None, None)
    );
    assert_eq!(
        claims.validate(&meta, "one", "n0", now()),
        Err(OidcError::BadToken("azp"))
    );
    let info = get(
        &app,
        &format!("/oidc-fake/{t}/userinfo"),
        answer["access_token"].as_str(),
    )
    .await
    .json();
    assert_eq!(info["sub"], "ada-other");
    assert_eq!(info["email"], "ada@acme.test");

    let answer = token(json!({ "aud": "wrong", "nonce": "wrong" })).await;
    let claims = IdTokenClaims::parse(answer["id_token"].as_str().unwrap()).unwrap();
    assert_eq!(claims.aud, ["someone-else"]);
    assert_eq!(claims.nonce.as_deref(), Some("n0-wrong"));
    assert_eq!(
        claims.validate(&meta, "one", "n0", now()),
        Err(OidcError::BadToken("aud"))
    );

    // `{}` puts every knob back.
    let answer = token(json!({})).await;
    let claims = IdTokenClaims::parse(answer["id_token"].as_str().unwrap()).unwrap();
    claims.validate(&meta, "one", "n0", now()).unwrap();
}

#[tokio::test]
async fn with_nothing_queued_authorize_asks_who_you_are() {
    let app = app();
    let t = "dev";
    let ask = authorize_uri(t, "one", &[("login_hint", "\"<b>@acme.test")]);
    let a = get(&app, &ask, None).await;
    assert_eq!(a.status, StatusCode::OK);
    assert!(
        a.headers[header::CONTENT_TYPE]
            .to_str()
            .unwrap()
            .starts_with("text/html")
    );
    let page = a.text();
    assert!(page.contains("name=\"fake_sub\""));
    assert!(page.contains("<input type=\"hidden\" name=\"state\" value=\"st\">"));
    assert!(page.contains("&quot;&lt;b&gt;@acme.test") && !page.contains("\"<b>"));

    let answered = authorize_uri(
        t,
        "one",
        &[
            ("fake_sub", "dev-1"),
            ("fake_email", "dev@acme.test"),
            ("fake_email_verified", "true"),
        ],
    );
    let q = get(&app, &answered, None).await.redirect_query();
    let a = exchange(
        &app,
        t,
        "one",
        ClientAuth::None,
        &q["code"],
        VERIFIER,
        REDIRECT,
    )
    .await;
    let claims = IdTokenClaims::parse(a.json()["id_token"].as_str().unwrap()).unwrap();
    assert_eq!(claims.sub, "dev-1");
    assert_eq!(claims.email.as_deref(), Some("dev@acme.test"));
    assert_eq!(claims.email_verified, Some(true));
}

/// The installation's own rule of "this machine" (`PublicUrl::is_loopback`).
/// A user name in front of the host is not loopback; any `127/8` address and a `.localhost` name
/// are.
#[test]
fn only_a_loopback_public_url_is_this_machine() {
    for url in [
        "http://localhost:8970",
        "http://127.0.0.2:3000",
        "http://[::1]:80",
        "http://one.localhost:8970",
    ] {
        assert!(super::is_loopback(url), "{url}");
    }
    for url in [
        "https://one.example.com",
        "http://admin@localhost:8970",
        "http://localhost:80@evil.example.com",
        "http://127.0.0.1@one.example.com",
        "not a url",
    ] {
        assert!(!super::is_loopback(url), "{url}");
    }
}

/// The refusal names the public URL without the user name or password
/// written in it.
#[test]
fn its_refusal_never_shows_the_public_urls_user_name_or_password() {
    let text = super::refusal("http://admin:s3cret@localhost:8970");
    for secret in ["admin", "s3cret"] {
        assert!(!text.contains(secret), "{secret}: {text}");
    }
    assert!(text.contains("http://localhost:8970"), "{text}");
}
