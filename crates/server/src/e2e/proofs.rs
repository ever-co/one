//! The security proofs that had none (spec 007 `security.md` §6 item 17): the headers on every
//! response, the session cookies' attributes, a signed Stripe webhook through the real route, and
//! that tables hold only hashes or ciphertext of the secrets people are given. Then device-code
//! limits (spec 007 S2), addresses a provider only implies (S3), sent mail, forged task callbacks,
//! and event streams per key (S1).

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};

use axum::body::Body;
use axum::http::{HeaderMap, Method, Request, StatusCode, header};
use ever_one_core::{JobSpec, OneError};
use ever_one_crypto::Sealer;
use ever_one_identity_provider_api::{ExternalIdentity, IdentityProvider, IdentityProviders};
use ever_one_mail_api::{Message, SEND_JOB};
use ever_one_plugin_api::JobOutcome;
use http_body_util::BodyExt as _;
use serde_json::{Value, json};
use sqlx::Row;
use tower::ServiceExt as _;

use super::{App, Client, E2E_SEAL_KEYS, app, app_with, form_post_from, rand_octet, unique};

/// One request straight through the router, for what `Client::call` does not show (headers).
async fn raw(app: &App, request: Request<Body>) -> (StatusCode, HeaderMap, Value) {
    let response = app.assembled.router.clone().oneshot(request).await.unwrap();
    let status = response.status();
    let headers = response.headers().clone();
    let bytes = response.into_body().collect().await.unwrap().to_bytes();
    (
        status,
        headers,
        serde_json::from_slice(&bytes).unwrap_or(Value::Null),
    )
}

fn header_of<'a>(headers: &'a HeaderMap, name: &str) -> &'a str {
    headers
        .get(name)
        .and_then(|v| v.to_str().ok())
        .unwrap_or_default()
}

/// The `Set-Cookie` line for `name`.
fn set_cookie(headers: &HeaderMap, name: &str) -> String {
    headers
        .get_all(header::SET_COOKIE)
        .iter()
        .filter_map(|v| v.to_str().ok())
        .find(|v| v.starts_with(&format!("{name}=")))
        .unwrap_or_else(|| panic!("no {name} cookie in {headers:?}"))
        .to_owned()
}

fn attributes(cookie: &str) -> Vec<String> {
    cookie
        .split(';')
        .skip(1)
        .map(|a| a.trim().to_ascii_lowercase())
        .collect()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn security_headers_and_cookie_attributes() {
    let Some(app) = app_with("https://localhost:8970", json!({})).await else {
        return;
    };
    let ip = format!("10.250.{}.{}", super::rand_octet(), super::rand_octet());
    let get = |path: &str| {
        Request::builder()
            .method(Method::GET)
            .uri(path)
            .header("cf-connecting-ip", &ip)
            .body(Body::empty())
            .unwrap()
    };

    // Every response carries them: an API answer, a refusal, an unknown path, the SPA shell.
    for path in [
        "/v1/auth/providers",
        "/v1/auth/me",
        "/v1/no-such-route",
        "/projects",
    ] {
        let (status, headers, _) = raw(&app, get(path)).await;
        for (name, expected) in [
            ("content-security-policy", crate::security::CSP),
            ("x-content-type-options", "nosniff"),
            ("referrer-policy", "strict-origin-when-cross-origin"),
            ("x-frame-options", "DENY"),
            (
                "strict-transport-security",
                "max-age=31536000; includeSubDomains",
            ),
            (
                "permissions-policy",
                "camera=(), microphone=(self), geolocation=(), payment=()",
            ),
            ("cross-origin-opener-policy", "same-origin"),
        ] {
            assert_eq!(
                header_of(&headers, name),
                expected,
                "{name} on {path} ({status})"
            );
        }
        assert!(
            crate::security::CSP.contains("frame-ancestors 'none'")
                && crate::security::CSP.contains("object-src 'none'")
        );
    }

    // Signing in over https: the session cookie is HttpOnly, Secure and SameSite=Lax; the CSRF
    // cookie is readable by the page (double submit) but otherwise the same.
    let email = unique("cookies");
    let mut client = app.client();
    client.ip.clone_from(&ip);
    let before = app.latest_mail(&email).await;
    let (status, body) = client
        .call(
            Method::POST,
            "/v1/auth/email",
            Some(json!({ "email": email })),
        )
        .await;
    assert_eq!(status, StatusCode::ACCEPTED, "{body}");
    let link = app.link_after(&email, "/auth/verify?token=", before).await;
    let token = link.split("token=").nth(1).unwrap().to_owned();
    let (status, headers, body) = raw(
        &app,
        Request::builder()
            .method(Method::POST)
            .uri("/v1/auth/verify")
            .header("cf-connecting-ip", &ip)
            .header(header::CONTENT_TYPE, "application/json")
            .body(Body::from(json!({ "token": token }).to_string()))
            .unwrap(),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let session = set_cookie(&headers, "one_session");
    let csrf = set_cookie(&headers, "one_csrf");
    let s = attributes(&session);
    for wanted in ["httponly", "secure", "samesite=lax", "path=/"] {
        assert!(s.iter().any(|a| a == wanted), "{wanted} in {session}");
    }
    let max_age: i64 = s
        .iter()
        .find_map(|a| a.strip_prefix("max-age="))
        .and_then(|v| v.parse().ok())
        .unwrap_or_default();
    assert!(max_age > 0, "a lasting session: {session}");
    assert!(
        !s.iter().any(|a| a.starts_with("domain=")),
        "host-only: {session}"
    );
    let c = attributes(&csrf);
    for wanted in ["secure", "samesite=lax", "path=/"] {
        assert!(c.iter().any(|a| a == wanted), "{wanted} in {csrf}");
    }
    assert!(
        !c.iter().any(|a| a == "httponly"),
        "the page reads it: {csrf}"
    );

    // Signing out clears both.
    let value = |line: &str| line.split(';').next().unwrap().to_owned();
    let (status, headers, _) = raw(
        &app,
        Request::builder()
            .method(Method::POST)
            .uri("/v1/auth/sign-out")
            .header("cf-connecting-ip", &ip)
            .header(
                header::COOKIE,
                format!("{}; {}", value(&session), value(&csrf)),
            )
            .header("x-one-csrf", value(&csrf).split_once('=').unwrap().1)
            .body(Body::empty())
            .unwrap(),
    )
    .await;
    assert!(status.is_success(), "{status}");
    for name in ["one_session", "one_csrf"] {
        let cleared = set_cookie(&headers, name);
        assert!(
            attributes(&cleared).iter().any(|a| a == "max-age=0"),
            "{cleared}"
        );
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_signed_stripe_webhook_is_verified() {
    // The Stripe plugin reads its key and signing secret from named environment variables, and a
    // test cannot set one (`unsafe_code` is forbidden), so this names one every process has. No
    // call reaches Stripe: the customer below is no one's, which billing acknowledges unseen.
    let secret = std::env::var("PATH").expect("PATH is set");
    let Some(app) = app_with(
        "http://localhost:8970",
        json!({ "payments-stripe": {
            "secret_key_env": "PATH",
            "webhook_secret_env": "PATH",
            "api_base": "http://127.0.0.1:9"
        } }),
    )
    .await
    else {
        return;
    };
    let id = format!("evt_{}", ulid::Ulid::new());
    let body = json!({
        "id": id,
        "type": "customer.subscription.updated",
        "data": { "object": { "customer": format!("cus_{}", ulid::Ulid::new()) } }
    })
    .to_string();
    let now = time::OffsetDateTime::now_utc().unix_timestamp();
    let deliver = |body: String, signature: Option<String>| {
        let mut request = Request::builder()
            .method(Method::POST)
            .uri("/api/webhooks/stripe")
            .header(header::CONTENT_TYPE, "application/json");
        if let Some(signature) = signature {
            request = request.header("stripe-signature", signature);
        }
        request.body(Body::from(body)).unwrap()
    };
    let sign = |secret: &str, at: i64, body: &str| {
        ever_one_plugin_payments_stripe::webhook::sign_for_test(secret, at, body.as_bytes())
    };

    let (status, _, answer) =
        raw(&app, deliver(body.clone(), Some(sign(&secret, now, &body)))).await;
    assert_eq!(status, StatusCode::OK, "{answer}");
    assert_eq!(answer["received"], id.as_str(), "{answer}");

    let tampered = body.replace("subscription.updated", "subscription.deleted");
    for (what, request) in [
        ("no signature", deliver(body.clone(), None)),
        (
            "another secret",
            deliver(body.clone(), Some(sign("whsec_other", now, &body))),
        ),
        (
            "a changed body",
            deliver(tampered, Some(sign(&secret, now, &body))),
        ),
        (
            "an old timestamp",
            deliver(body.clone(), Some(sign(&secret, now - 3600, &body))),
        ),
    ] {
        let (status, _, answer) = raw(&app, request).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{what}: {answer}");
    }
}

/// Where each needle is stored, searched in every column of every base table: `schema.table` for
/// each table that holds it, then `schema.table.column` for each column found to hold it. A whole
/// row cast to text shows every column in its text form (arrays, `citext`, `char(n)`, enums and
/// JSON as they are, `bytea` as hex), so each needle is looked for as itself and as hex. One
/// statement reads every table in one pass: each row becomes text once and every needle is
/// tested against that text, however many needles there are. Only a table that holds one is read
/// again, a pass per column in one statement, to name the column. That second read is a later
/// snapshot (another test's worker may have rewritten the row since), so a table hit is recorded
/// from the first pass and never dropped, whether or not the second finds the column.
pub(super) async fn stored(
    pool: &sqlx::PgPool,
    needles: &[String],
) -> BTreeMap<String, Vec<String>> {
    let tables: Vec<(String, String)> = sqlx::query_as(
        "SELECT n.nspname::text, c.relname::text FROM pg_class c
           JOIN pg_namespace n ON n.oid = c.relnamespace
          WHERE c.relkind IN ('r', 'p')
            AND n.nspname <> 'information_schema' AND n.nspname NOT LIKE 'pg_%'
          ORDER BY 1, 2",
    )
    .fetch_all(pool)
    .await
    .unwrap();
    assert!(!tables.is_empty(), "the search sees the tables");
    // The needles that `value` holds in `from`, tagged `i`, in one sequential scan: `OFFSET 0`
    // makes each row's text once (the planner would otherwise fold it into the test, once per
    // needle), and the needles, a short list in memory, are tested against it per row. Postgres
    // 17 plans a pass as Seq Scan (loops=1) → Result (the text, once per row) → the needles'
    // SubPlan per row.
    let pass = |i: usize, from: &str, value: &str| {
        format!(
            "SELECT {i} AS i, hit FROM (
                 SELECT DISTINCT unnest(ARRAY(SELECT needles.n FROM needles
                                               WHERE strpos(row_text.t, needles.n) > 0
                                                  OR strpos(row_text.t, needles.hex) > 0)) AS hit
                   FROM {from}
                  CROSS JOIN LATERAL (SELECT {value} AS t OFFSET 0) row_text) pass_{i}"
        )
    };
    // Passes as one statement: one round trip and one list of needles, whatever their count.
    let search = |passes: Vec<String>| {
        sqlx::AssertSqlSafe(format!(
            "WITH needles AS MATERIALIZED (
                 SELECT n, encode(convert_to(n, 'UTF8'), 'hex') AS hex
                   FROM unnest($1::text[]) n)
             {}",
            passes.join("\n UNION ALL ")
        ))
    };
    let from = |schema: &str, table: &str| format!("\"{schema}\".\"{table}\" r");
    let held: Vec<(i32, String)> = sqlx::query_as(search(
        tables
            .iter()
            .enumerate()
            // `(r.*)`, not `r`: a column named `r` would win over the row.
            .map(|(i, (schema, table))| pass(i, &from(schema, table), "(r.*)::text"))
            .collect(),
    ))
    .bind(needles)
    .fetch_all(pool)
    .await
    .unwrap();
    let mut by_table: BTreeMap<usize, Vec<String>> = BTreeMap::new();
    for (i, hit) in held {
        by_table
            .entry(usize::try_from(i).unwrap())
            .or_default()
            .push(hit);
    }
    let mut found: BTreeMap<String, Vec<String>> = BTreeMap::new();
    for (i, hits) in by_table {
        let (schema, table) = tables.get(i).unwrap();
        for hit in &hits {
            found
                .entry(hit.clone())
                .or_default()
                .push(format!("{schema}.{table}"));
        }
        let columns: Vec<String> = sqlx::query_scalar(
            "SELECT a.attname::text FROM pg_attribute a
               JOIN pg_class c ON c.oid = a.attrelid
               JOIN pg_namespace n ON n.oid = c.relnamespace
              WHERE n.nspname = $1 AND c.relname = $2 AND a.attnum > 0 AND NOT a.attisdropped
              ORDER BY a.attnum",
        )
        .bind(schema)
        .bind(table)
        .fetch_all(pool)
        .await
        .unwrap();
        let in_columns: Vec<(i32, String)> = sqlx::query_as(search(
            columns
                .iter()
                .enumerate()
                .map(|(c, column)| pass(c, &from(schema, table), &format!("r.\"{column}\"::text")))
                .collect(),
        ))
        .bind(&hits)
        .fetch_all(pool)
        .await
        .unwrap();
        for (c, needle) in in_columns {
            let column = columns.get(usize::try_from(c).unwrap()).unwrap();
            found
                .entry(needle)
                .or_default()
                .push(format!("{schema}.{table}.{column}"));
        }
    }
    found
}

/// Item 17: the secrets people are given rest only as hashes or ciphertext, in any table and any
/// column type. Covered: session tokens, API keys (whole, without `one_`, and the random part
/// alone), sign-in link and invitation tokens, secret values, CLI device codes and webhook signing
/// secrets, and a team's SSO client secret. The tokens work runs with and the connections people
/// make are [`job_and_connection_tokens_rest_only_as_hashes_or_ciphertext`]'s.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn secrets_rest_only_as_hashes_or_ciphertext() {
    // Served: connecting an identity provider fetches its discovery document over HTTP.
    let Some((app, base)) = super::sso::sso_app().await else {
        return;
    };
    let tag = ulid::Ulid::new().to_string().to_lowercase()[20..].to_owned();
    let email = unique("atrest");
    let before = app.latest_mail(&email).await;
    let mut alice = app.sign_in(&email).await;
    let sign_in_link = app.link_after(&email, "/auth/verify?token=", before).await;
    let sign_in_token = sign_in_link.split("token=").nth(1).unwrap().to_owned();
    let (status, body) = alice
        .call(
            Method::POST,
            "/v1/teams",
            Some(json!({ "name": format!("At rest {tag}") })),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    let team = body["id"].as_str().unwrap().to_owned();
    super::sso::enterprise(&app, &team).await;
    let idp = super::sso::Idp::new(&app, &base).await;
    super::sso::connect(&mut alice, &team, &idp).await;
    let (status, issued) = alice
        .call(
            Method::POST,
            "/v1/account/api-keys",
            Some(json!({ "name": "proof", "scopes": ["teams:read"] })),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{issued}");
    let invitee = unique("invitee");
    let (status, body) = alice
        .call(
            Method::POST,
            "/v1/teams/current/invitations",
            Some(json!({ "email": invitee, "role": "member" })),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    let invite_token = app
        .link_for(&invitee, "/invite/")
        .await
        .rsplit('/')
        .next()
        .unwrap()
        .to_owned();
    let project = format!("atrest-{tag}");
    let (status, body) = alice
        .call(
            Method::POST,
            "/v1/projects",
            Some(json!({ "name": project, "provider": "fake" })),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    let secret_value = format!("proof-secret-{}", ulid::Ulid::new());
    let (status, body) = alice
        .call(
            Method::PUT,
            "/v1/secrets",
            Some(json!({ "project": project, "environment": "production",
                         "name": "PROOF_TOKEN", "value": secret_value })),
        )
        .await;
    assert_eq!(status, StatusCode::NO_CONTENT, "{body}");
    let (status, hook) = alice
        .call(
            Method::POST,
            "/v1/webhooks",
            Some(json!({ "url": "http://127.0.0.1:9/at-rest" })),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{hook}");
    let (status, device) = form_post_from(
        &app,
        "/oauth/device/code",
        "client_id=ever-cli",
        &format!("10.251.{}.{}", rand_octet(), rand_octet()),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{device}");
    app.drain_consumers().await;

    let key = issued["key"].as_str().unwrap().to_owned();
    let without_scheme = key.strip_prefix("one_").unwrap().to_owned();
    let random = key.splitn(3, '_').nth(2).unwrap().to_owned();
    // The sign-in link's token, and its random part without `osin_`.
    let sign_in = with_parts("the sign-in link token", &sign_in_token);
    assert_eq!(sign_in.len(), 2, "{sign_in:?}");
    // Mail capture (development only) keeps sent mail as sent, links included: only link tokens
    // may be there, and nothing else ever.
    let in_mail_only: Vec<String> = sign_in
        .iter()
        .map(|(_, token)| token.clone())
        .chain([invite_token.clone()])
        .collect();
    let mut needles: Vec<(String, String)> = [
        ("the session token", alice.cookies["one_session"].clone()),
        ("the API key", key.clone()),
        ("the API key without `one_`", without_scheme),
        ("the API key's random part", random),
        ("the invitation token", invite_token),
        ("a secret's value", secret_value),
        (
            "a webhook signing secret",
            hook["secret"].as_str().unwrap().to_owned(),
        ),
        (
            "a CLI device code",
            device["device_code"].as_str().unwrap().to_owned(),
        ),
        ("a team's SSO client secret", idp.secret.clone()),
    ]
    .into_iter()
    .map(|(what, needle)| (what.to_owned(), needle))
    .collect();
    needles.extend(sign_in);
    for (what, needle) in &needles {
        // Longer than any prefix a table keeps to show (an API key's 8 characters).
        assert!(needle.len() >= 32, "{what} is a whole secret: {needle}");
    }
    let all: Vec<String> = needles.iter().map(|(_, n)| n.clone()).collect();
    let found = stored(app.inspect(), &all).await;
    for (what, needle) in &needles {
        let places: Vec<&String> = found
            .get(needle)
            .into_iter()
            .flatten()
            .filter(|c| {
                !(in_mail_only.contains(needle)
                    && (c.as_str() == "p_mail.captured" || c.starts_with("p_mail.captured.")))
            })
            .collect();
        assert!(
            places.is_empty(),
            "{what} is stored in the clear in {places:?}"
        );
    }
}

/// Spec 081: a sign-in link's token carries its prefix (`osin_`), so a link pasted into the chat is
/// kept with its token as a label, and the token is in no table, with its prefix or without it, as
/// itself or as hex (it rests as its hash; the development mail capture keeps the mail as sent, as
/// above). Pasting it does not use it: it signs in, once; without its prefix it neither previews
/// nor signs in. Control: a link issued without the prefix still previews and signs in until it
/// expires; an expired one does not.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_pasted_sign_in_link_is_kept_as_a_label_and_one_from_before_still_signs_in() {
    let Some(app) = app().await else { return };
    let email = unique("pasted-link");
    let before = app.latest_mail(&email).await;
    let (status, body) = app
        .client()
        .call(
            Method::POST,
            "/v1/auth/email",
            Some(json!({ "email": email })),
        )
        .await;
    assert_eq!(status, StatusCode::ACCEPTED, "{body}");
    let link = app.link_after(&email, "/auth/verify?token=", before).await;
    let token = link.split("token=").nth(1).unwrap().to_owned();
    assert!(token.starts_with("osin_"), "{link}");
    assert_eq!(token.len(), "osin_".len() + 43, "{link}");
    #[cfg(all(feature = "plugin-assistant", feature = "plugin-model-fake"))]
    {
        let mut alice = app.sign_in(&unique("pastes")).await;
        let said = format!("here is my sign-in link: {link}");
        let conversation = super::say(&mut alice, &said).await;
        assert_eq!(super::assistant_rows_with(&app, &token).await, 0);
        // What is kept is the link with its token as a label, exactly: nothing of the token is left
        // beside it.
        let kept: String = sqlx::query_scalar(
            "SELECT content FROM p_assistant.messages
              WHERE conversation_id = $1 AND role = 'user' ORDER BY created_at LIMIT 1",
        )
        .bind(conversation["id"].as_str().unwrap())
        .fetch_one(app.inspect())
        .await
        .unwrap();
        assert_eq!(
            kept,
            said.replace(&token, ever_one_secrets_api::redact::KEY_LABEL)
        );
    }
    // The token is in no table, with its prefix or without it (`osin_` is public: the rest is the
    // secret), whatever the features: issuing the link stores none of it, nor (with the
    // assistant) does pasting it. The mail capture keeps the mail as sent.
    app.drain_consumers().await;
    let needles = with_parts("the sign-in link token", &token);
    assert_eq!(needles.len(), 2, "{needles:?}");
    let all: Vec<String> = needles.iter().map(|(_, n)| n.clone()).collect();
    let found = stored(app.inspect(), &all).await;
    for (what, needle) in &needles {
        let places: Vec<&String> = found
            .get(needle)
            .into_iter()
            .flatten()
            .filter(|c| !(c.as_str() == "p_mail.captured" || c.starts_with("p_mail.captured.")))
            .collect();
        assert!(places.is_empty(), "{what} is stored in {places:?}");
    }
    let (app, email) = (&app, email.as_str());
    let verify = move |token: String| async move {
        app.client()
            .call(
                Method::POST,
                "/v1/auth/verify",
                Some(json!({ "token": token })),
            )
            .await
    };
    // The token without its prefix is not the token. It neither previews nor signs in, and the link
    // still does.
    let stripped = token["osin_".len()..].to_owned();
    let (status, body) = verify(stripped.clone()).await;
    assert_eq!(
        status,
        StatusCode::BAD_REQUEST,
        "signed in without its prefix: {body}"
    );
    let (status, body) = app
        .client()
        .call(
            Method::POST,
            "/v1/auth/verify/preview",
            Some(json!({ "token": stripped })),
        )
        .await;
    assert_eq!(
        status,
        StatusCode::BAD_REQUEST,
        "previewed without its prefix: {body}"
    );
    let (status, body) = verify(token.clone()).await;
    assert_eq!(status, StatusCode::OK, "the pasted link signs in: {body}");
    let (status, _) = verify(token).await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "once");

    // An older link has no prefix: it is found by the hash of the whole token, as a new one is, and
    // works until it expires.
    let issued_before = move |minutes: i32| async move {
        let token = ever_one_auth::tokens::generate();
        sqlx::query(
            "INSERT INTO one_login_tokens (token_hash, email, expires_at)
             VALUES ($1, $2, now() + make_interval(mins => $3))",
        )
        .bind(ever_one_auth::tokens::hash(&token))
        .bind(email)
        .bind(minutes)
        .execute(app.inspect())
        .await
        .unwrap();
        token
    };
    let old = issued_before(15).await;
    assert!(!old.starts_with("osin_"), "{old}");
    let (status, preview) = app
        .client()
        .call(
            Method::POST,
            "/v1/auth/verify/preview",
            Some(json!({ "token": old })),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{preview}");
    assert_eq!(preview["email"], email, "{preview}");
    let (status, body) = verify(old.clone()).await;
    assert_eq!(
        status,
        StatusCode::OK,
        "an older link without the prefix: {body}"
    );
    let (status, _) = verify(old).await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "once");
    let expired = issued_before(-1).await;
    let (status, _) = verify(expired).await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "an expired older link");
}

/// Each grant's access and refresh token, in order, per host.
type Grants = BTreeMap<&'static str, Vec<(String, String)>>;

/// What the stand-in Git hosts granted.
#[derive(Clone, Default)]
struct Issued(Arc<Mutex<Grants>>);

/// The authorization code the stand-in Git hosts accept, once.
const HOST_CODE: &str = "c0de";

impl Issued {
    /// A fresh access and refresh token from `host` (`prefixes` tell them apart), when the request
    /// presents what the host expects: its code, once, or the refresh token it granted last (each
    /// works once: GitHub and GitLab rotate them). `None` for anything else.
    fn grant(
        &self,
        host: &'static str,
        prefixes: (&str, &str),
        form: &BTreeMap<String, String>,
    ) -> Option<(String, String)> {
        let mut hosts = self.0.lock().unwrap();
        let grants = hosts.entry(host).or_default();
        let expected = match form.get("refresh_token") {
            Some(presented) => grants.last().is_some_and(|(_, last)| last == presented),
            None => grants.is_empty() && form.get("code").map(String::as_str) == Some(HOST_CODE),
        };
        if !expected {
            return None;
        }
        let pair = (
            format!("{}{}", prefixes.0, ever_one_auth::tokens::generate()),
            format!("{}{}", prefixes.1, ever_one_auth::tokens::generate()),
        );
        grants.push(pair.clone());
        Some(pair)
    }

    /// What `host` granted, in order.
    fn of(&self, host: &str) -> Vec<(String, String)> {
        self.0
            .lock()
            .unwrap()
            .get(host)
            .cloned()
            .unwrap_or_default()
    }
}

/// A stand-in GitHub and GitLab on one address. Each answers a token request as the real one
/// does: a fresh access and refresh token for its code or for the refresh token it granted last,
/// and an error for anything else (`bad_verification_code` or `bad_refresh_token` from GitHub,
/// `invalid_grant` from GitLab). The prefixes are the stand-in's own, to tell its tokens apart.
async fn mock_git_hosts() -> (String, Issued) {
    use axum::extract::State;
    use axum::routing::{get, post};

    type Form = axum::Form<BTreeMap<String, String>>;
    async fn github(State(issued): State<Issued>, axum::Form(form): Form) -> axum::Json<Value> {
        axum::Json(match issued.grant("github", ("ghu_", "ghr_"), &form) {
            Some((access, refresh)) => {
                json!({ "access_token": access, "refresh_token": refresh,
                        "expires_in": 28_800, "refresh_token_expires_in": 15_897_600,
                        "token_type": "bearer" })
            }
            None if form.contains_key("refresh_token") => {
                json!({ "error": "bad_refresh_token",
                        "error_description": "not the refresh token granted last" })
            }
            None => {
                json!({ "error": "bad_verification_code",
                        "error_description": "not a code this host issued" })
            }
        })
    }
    async fn gitlab(
        State(issued): State<Issued>,
        axum::Form(form): Form,
    ) -> (StatusCode, axum::Json<Value>) {
        match issued.grant("gitlab", ("glpat-", "glrt-"), &form) {
            Some((access, refresh)) => (
                StatusCode::OK,
                axum::Json(json!({ "access_token": access, "refresh_token": refresh,
                                   "expires_in": 7_200, "token_type": "Bearer" })),
            ),
            None => (
                StatusCode::BAD_REQUEST,
                axum::Json(json!({ "error": "invalid_grant",
                                   "error_description": "not a code or refresh token this host issued" })),
            ),
        }
    }

    let issued = Issued::default();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://127.0.0.1:{}", listener.local_addr().unwrap().port());
    let hosts = axum::Router::new()
        .route("/login/oauth/access_token", post(github))
        .route(
            "/user",
            get(|| async { axum::Json(json!({ "id": 1, "login": "octo", "avatar_url": null })) }),
        )
        .route("/oauth/token", post(gitlab))
        .route(
            "/api/v4/user",
            get(|| async { axum::Json(json!({ "id": 7, "username": "gl-alice" })) }),
        )
        .with_state(issued.clone());
    tokio::spawn(async move {
        let _ = axum::serve(listener, hosts).await;
    });
    (base, issued)
}

/// The installation's key ring.
fn key_ring(app: &App) -> Arc<Sealer> {
    app.assembled
        .composition
        .host
        .resources()
        .get::<Arc<Sealer>>()
        .unwrap()
}

/// The environment queued for a BYO server's agent for `job`: sealed, opened here with its
/// row-bound associated data.
async fn queued_env(app: &App, job: &str) -> BTreeMap<String, String> {
    let sealed: Option<String> = sqlx::query_scalar(
        "SELECT env_sealed FROM p_compute.server_jobs WHERE id = $1 AND state = 'queued'",
    )
    .bind(job)
    .fetch_one(app.inspect())
    .await
    .unwrap();
    let opened = key_ring(app)
        .open_str(
            &sealed.expect("a queued job keeps its environment"),
            &format!("compute:job:{job}"),
        )
        .unwrap();
    serde_json::from_str(&opened).unwrap()
}

/// The person's connection to `host` (`github`, `gitlab`) holds exactly `granted`, each token
/// sealed under its row-bound associated data and never as itself.
async fn connection_holds(app: &App, host: &str, account: &str, granted: &(String, String)) {
    let row = sqlx::query(sqlx::AssertSqlSafe(format!(
        "SELECT access_token, refresh_token FROM p_vcs_{host}.connections WHERE account_id = $1"
    )))
    .bind(account)
    .fetch_one(app.inspect())
    .await
    .unwrap();
    for (column, which, plain) in [
        ("access_token", "access", &granted.0),
        ("refresh_token", "refresh", &granted.1),
    ] {
        let kept: String = row.get(column);
        assert_ne!(&kept, plain, "{host}'s {column} is kept as itself");
        assert_eq!(
            &key_ring(app)
                .open_str(&kept, &format!("vcs-{host}:{which}:{account}"))
                .unwrap(),
            plain,
            "{host}'s {column} is the granted token, sealed for its row"
        );
    }
}

/// The OTLP token in a console program's trace endpoint (`…/v1/console/otlp/{token}/v1/traces`).
fn otlp_token(env: &BTreeMap<String, String>) -> String {
    env["OTEL_EXPORTER_OTLP_TRACES_ENDPOINT"]
        .split("/v1/console/otlp/")
        .nth(1)
        .and_then(|rest| rest.split('/').next())
        .unwrap()
        .to_owned()
}

/// `token` as needles: itself, and each part of it that could be kept alone. A prefixed token
/// also without its prefix; an API key also without `one_` and as its random part.
fn with_parts(what: &str, token: &str) -> Vec<(String, String)> {
    let mut parts = vec![(what.to_owned(), token.to_owned())];
    if let Some(rest) = token.strip_prefix("one_") {
        parts.push((format!("{what} without `one_`"), rest.to_owned()));
        parts.push((
            format!("{what}'s random part"),
            token.splitn(3, '_').nth(2).unwrap().to_owned(),
        ));
    } else if let Some(prefix) = [
        "onej_", "ghu_", "ghr_", "glpat-", "glrt-", "dop_v1_",
        // Spec 081: the platform's tokens minted with a prefix from then on.
        "osrv_", "oenr_", "olog_", "otrc_",
        // Spec 081: `osin_` is public, so the rest is the secret.
        "osin_",
    ]
    .into_iter()
    .find(|p| token.starts_with(p))
    {
        parts.push((
            format!("{what} without `{prefix}`"),
            token[prefix.len()..].to_owned(),
        ));
    }
    parts
}

/// None of `needles` is stored in the clear anywhere, now.
async fn none_in_the_clear(app: &App, needles: &[(String, String)], when: &str) {
    for (what, needle) in needles {
        // Longer than any prefix a table keeps to show (an API key's 8 characters).
        assert!(needle.len() >= 32, "{what} is a whole secret: {needle}");
    }
    let all: Vec<String> = needles.iter().map(|(_, n)| n.clone()).collect();
    let found = stored(app.inspect(), &all).await;
    let clear: Vec<String> = needles
        .iter()
        .filter_map(|(what, needle)| {
            found
                .get(needle)
                .map(|places| format!("{what} in {places:?}"))
        })
        .collect();
    assert!(clear.is_empty(), "{when}, stored in the clear: {clear:#?}");
}

/// Item 17, the rest: the tokens work runs with and the connections people make rest only as
/// hashes or ciphertext too. Each is minted through the flow that issues it (and most are used
/// once), then searched for whole and without its prefix, in every column of every base table as
/// above:
/// - MCP OAuth: an authorization code still waiting and one exchanged, the access tokens (API
///   keys) and refresh tokens, spent and current;
/// - a console session's runner (relay) token, its `EVER_AUTH_TOKEN` and its OTLP token;
/// - a task's callback token and its `EVER_AUTH_TOKEN`;
/// - the same, queued for a BYO server's agent, sealed with the job's AAD in
///   `p_compute.server_jobs`;
/// - a BYO server's token (first and rotated), a cloud server's enrolment token and the server
///   token it enrols for, and a connected cloud's API token;
/// - a log ingest token. It is the exception: nothing outside this test calls the logs plugin's
///   `LogSinks::ingest_token` yet, so it is minted through that call, and where a runtime would
///   keep it is untested;
/// - GitHub and GitLab access and refresh tokens, from connecting and from a refresh. Each
///   connection is also read back: it holds exactly the granted tokens, sealed for its row.
///
/// The search runs before anything replaces the row a token was written to (an MCP refresh, a BYO
/// token's rotation, a Git host's refresh), so a token kept in the clear and then overwritten is
/// still caught. It runs once more at the end, after the durable consumers have run, so what
/// they write late is caught too. The final search does not run the queued jobs first: the queue
/// is shared with every other test, and a due job of theirs run by this app goes to this test's
/// stand-in GitHub, GitLab and DigitalOcean (a refused GitHub refresh could mark another test's
/// watch inaccessible). That is not avoided altogether: signing in (`pro_team` → `sign_in` →
/// `link_after`) already runs due jobs while the stand-ins are configured; the final search only
/// adds no further run. What a job carries is searched as it waits in the queue.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn job_and_connection_tokens_rest_only_as_hashes_or_ciphertext() {
    use ever_one_runner_api::{TaskSpec, Tasks};

    let (git, issued) = mock_git_hosts().await;
    let (cloud, droplets) = super::mock_digitalocean().await;
    let Some(app) = app_with(
        "http://localhost:8970",
        json!({
            "vcs-github": { "client_id": "cid", "client_secret": "cs",
                            "api_base": git, "web_base": git },
            "vcs-gitlab": { "client_id": "cid", "client_secret": "cs", "url": git },
            "cloud-digitalocean": { "api_base": cloud, "enabled": true },
        }),
    )
    .await
    else {
        return;
    };
    let resources = app.assembled.composition.host.resources();
    let capture = super::Capture::install(&app);
    let tag = ulid::Ulid::new().to_string().to_lowercase()[20..].to_owned();
    let (mut alice, ws) =
        super::pro_team(&app, &unique("atrest-jobs"), &format!("At rest jobs {tag}")).await;
    let (_, me) = alice.call(Method::GET, "/v1/auth/me", None).await;
    let account: ever_one_core::AccountId = me["account"]["id"].as_str().unwrap().parse().unwrap();
    let name = format!("jobs-{tag}");
    let (status, project) = alice
        .call(
            Method::POST,
            "/v1/projects",
            Some(json!({ "name": name, "provider": "fake" })),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{project}");
    let project_id = project["id"].as_str().unwrap().to_owned();
    let mut needles: Vec<(String, String)> = Vec::new();

    // MCP OAuth (spec 006 decision 9): one code is left waiting, one is exchanged, and the first
    // refresh token is spent on a rotation.
    let redirect = "http://127.0.0.1:9999/callback";
    let (status, _, registered) = raw(
        &app,
        Request::builder()
            .method(Method::POST)
            .uri("/oauth/register")
            .header(header::CONTENT_TYPE, "application/json")
            .body(Body::from(
                json!({ "redirect_uris": [redirect], "client_name": "At rest" }).to_string(),
            ))
            .unwrap(),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{registered}");
    let client_id = registered["client_id"].as_str().unwrap().to_owned();
    let verifier = ever_one_auth::tokens::generate();
    let challenge = ever_one_auth::tokens::pkce_challenge(&verifier);
    let workspace = ws.to_string();
    let waiting =
        super::mcp_consent(&mut alice, &client_id, redirect, &challenge, &workspace).await;
    let code = super::mcp_consent(&mut alice, &client_id, redirect, &challenge, &workspace).await;
    let form = |pairs: &[(&str, &str)]| {
        url::form_urlencoded::Serializer::new(String::new())
            .extend_pairs(pairs)
            .finish()
    };
    let (status, first) = super::form_post(
        &app,
        "/oauth/mcp/token",
        &form(&[
            ("grant_type", "authorization_code"),
            ("code", &code),
            ("redirect_uri", redirect),
            ("client_id", &client_id),
            ("code_verifier", &verifier),
        ]),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{first}");
    let spent_refresh = first["refresh_token"].as_str().unwrap().to_owned();
    needles.extend(with_parts(
        "an MCP authorization code still waiting",
        &waiting,
    ));
    needles.extend(with_parts("an exchanged MCP authorization code", &code));
    needles.extend(with_parts(
        "an MCP access token (revoked on rotation)",
        first["access_token"].as_str().unwrap(),
    ));
    needles.extend(with_parts("a spent MCP refresh token", &spent_refresh));
    none_in_the_clear(&app, &needles, "before an MCP refresh").await;
    let (status, rotated) = super::form_post(
        &app,
        "/oauth/mcp/token",
        &form(&[
            ("grant_type", "refresh_token"),
            ("refresh_token", &spent_refresh),
            ("client_id", &client_id),
        ]),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{rotated}");
    let access = rotated["access_token"].as_str().unwrap().to_owned();
    let (status, _, tools) = super::bearer_call(
        &app,
        Method::POST,
        "/mcp",
        &access,
        Some(json!({ "jsonrpc": "2.0", "id": 1, "method": "tools/list" })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "the access token works: {tools}");
    needles.extend(with_parts("a live MCP access token", &access));
    needles.extend(with_parts(
        "a current MCP refresh token",
        rotated["refresh_token"].as_str().unwrap(),
    ));

    // A console session and a task, on a runner that keeps the environment it is given: the
    // runner (relay) and callback tokens, each program's identity, the session's OTLP token.
    let (status, session) = alice
        .call(
            Method::POST,
            "/v1/console/sessions",
            Some(json!({ "project": name })),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{session}");
    assert_eq!(session["runner"], "capture");
    let session_id = session["id"].as_str().unwrap().to_owned();
    let console = capture.env_of(&session_id);
    let (status, _, who) = super::bearer_call(
        &app,
        Method::GET,
        "/v1/ever-auth/whoami",
        &console["EVER_AUTH_TOKEN"],
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{who}");
    let (status, _, exported) = raw(
        &app,
        Request::builder()
            .method(Method::POST)
            .uri(format!(
                "/v1/console/otlp/{}/v1/traces",
                otlp_token(&console)
            ))
            .header(header::CONTENT_TYPE, "application/json")
            .body(Body::from(json!({ "resourceSpans": [] }).to_string()))
            .unwrap(),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{exported}");
    let tasks = resources.get::<Tasks>().unwrap();
    let spec = || TaskSpec {
        purpose: "plugins".into(),
        workspace: ws,
        project_id: Some(project_id.clone()),
        actor: Some(account),
        started_by_actor: true,
        command: "0 plugin list".into(),
        ..TaskSpec::default()
    };
    let task = tasks.start(spec()).await.unwrap();
    let task_env = capture.env_of(&task.id);
    let (status, _, logged) = super::bearer_call(
        &app,
        Method::POST,
        &format!("/v1/tasks/{}/log", task.id),
        &task_env["ONE_RUNNER_TOKEN"],
        Some(json!({ "lines": [{ "stream": "stdout", "text": "at rest" }] })),
    )
    .await;
    assert_eq!(status, StatusCode::NO_CONTENT, "{logged}");
    needles.extend(with_parts(
        "a console session's runner (relay) token",
        &console["ONE_RUNNER_TOKEN"],
    ));
    needles.extend(with_parts(
        "a console session's EVER_AUTH_TOKEN",
        &console["EVER_AUTH_TOKEN"],
    ));
    needles.extend(with_parts(
        "a console session's OTLP token",
        &otlp_token(&console),
    ));
    needles.extend(with_parts(
        "a task's callback token",
        &task_env["ONE_RUNNER_TOKEN"],
    ));
    needles.extend(with_parts(
        "a task's EVER_AUTH_TOKEN",
        &task_env["EVER_AUTH_TOKEN"],
    ));

    // A BYO server: its token as first shown (searched before a rotation replaces its row's
    // hash) and as rotated; the rotated one connects it.
    let (status, server) = alice
        .call(
            Method::POST,
            "/v1/compute/servers",
            Some(json!({ "name": "box-1" })),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{server}");
    let server_id = server["id"].as_str().unwrap().to_owned();
    needles.extend(with_parts(
        "a BYO server's first token",
        server["token"].as_str().unwrap(),
    ));
    none_in_the_clear(&app, &needles, "before a BYO server's token is rotated").await;
    let (status, rotated_server) = alice
        .call(
            Method::POST,
            &format!("/v1/compute/servers/{server_id}/token"),
            None,
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{rotated_server}");
    let server_token = rotated_server["token"].as_str().unwrap().to_owned();
    let (status, _, beat) = super::bearer_call(
        &app,
        Method::POST,
        "/v1/compute/agent/heartbeat",
        &server_token,
        Some(json!({})),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{beat}");
    needles.extend(with_parts("a BYO server's rotated token", &server_token));

    // Work on that server waits for its agent with its environment sealed (AAD `compute:job:`
    // and the job's id): a console session's and a task's tokens, as the agent would get them.
    let runner = format!("byo:{server_id}");
    let (status, body) = alice
        .call(
            Method::PUT,
            "/v1/compute",
            Some(json!({ "runner": runner })),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let (status, queued_session) = alice
        .call(
            Method::POST,
            "/v1/console/sessions",
            Some(json!({ "project": name })),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{queued_session}");
    assert_eq!(queued_session["runner"], runner.as_str());
    let queued_session_id = queued_session["id"].as_str().unwrap().to_owned();
    let queued_console = queued_env(&app, &queued_session_id).await;
    let queued_task = tasks.start(spec()).await.unwrap();
    assert_eq!(queued_task.runner, runner);
    let queued_task_env = queued_env(&app, &queued_task.id).await;
    needles.extend(with_parts(
        "a queued console session's runner token",
        &queued_console["ONE_RUNNER_TOKEN"],
    ));
    needles.extend(with_parts(
        "a queued console session's EVER_AUTH_TOKEN",
        &queued_console["EVER_AUTH_TOKEN"],
    ));
    needles.extend(with_parts(
        "a queued console session's OTLP token",
        &otlp_token(&queued_console),
    ));
    needles.extend(with_parts(
        "a queued task's callback token",
        &queued_task_env["ONE_RUNNER_TOKEN"],
    ));
    needles.extend(with_parts(
        "a queued task's EVER_AUTH_TOKEN",
        &queued_task_env["EVER_AUTH_TOKEN"],
    ));

    // A connected cloud (its API token sealed) and a server the platform creates in it: the
    // cloud-init carries a single-use enrolment token, exchanged for the server's own token.
    let cloud_token = format!("dop_v1_{}", ever_one_auth::tokens::generate());
    let (status, body) = alice
        .call(
            Method::PUT,
            "/v1/compute/clouds/digitalocean",
            Some(json!({ "token": cloud_token })),
        )
        .await;
    assert_eq!(status, StatusCode::NO_CONTENT, "{body}");
    let (status, node) = alice
        .call(
            Method::POST,
            "/v1/compute/servers",
            Some(json!({ "name": "node-1", "kind": "cloud", "provider": "digitalocean" })),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{node}");
    let user_data = droplets.lock().unwrap().last().unwrap()["user_data"]
        .as_str()
        .unwrap()
        .to_owned();
    let enroll = user_data
        .split("ONE_AGENT_ENROLL=")
        .nth(1)
        .and_then(|rest| rest.split_whitespace().next())
        .unwrap_or_else(|| panic!("an enrolment token in {user_data}"))
        .to_owned();
    let (status, _, enrolled) = super::bearer_call(
        &app,
        Method::POST,
        "/v1/compute/agent/enroll",
        &enroll,
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{enrolled}");
    assert_eq!(enrolled["server"], node["id"]);
    needles.extend(with_parts("a connected cloud's API token", &cloud_token));
    needles.extend(with_parts("a cloud server's enrolment token", &enroll));
    needles.extend(with_parts(
        "the token a cloud server enrolled for",
        enrolled["token"].as_str().unwrap(),
    ));

    // A log ingest token, minted through the logs plugin's own call (`LogSinks::ingest_token`).
    // Nothing outside this test calls it yet, so where a runtime would keep it is untested; the
    // logs plugin's own row is searched, and the token ingests once.
    let project_ref = resources
        .get::<ever_one_project_registry_api::ProjectDirectory>()
        .unwrap()
        .by_id(&project_id)
        .await
        .unwrap();
    let ingest = resources
        .get::<ever_one_logs_api::LogSinks>()
        .unwrap()
        .ingest_token(&project_ref, "production")
        .await
        .unwrap()
        .expect("logs are on");
    let now = time::OffsetDateTime::now_utc()
        .format(&time::format_description::well_known::Rfc3339)
        .unwrap();
    let (status, _, body) = super::bearer_call(
        &app,
        Method::POST,
        "/v1/logs/ingest",
        &ingest,
        Some(
            json!({ "entries": [{ "timestamp": now, "level": "info", "source": "runtime",
                                   "message": "at rest" }] }),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::ACCEPTED, "{body}");
    needles.extend(with_parts("a log ingest token", &ingest));
    // A token issued before spec 081 (no prefix) still ingests: a token is found by the hash of the
    // whole token, whatever its form.
    let old_ingest = ever_one_auth::tokens::generate();
    let copied = sqlx::query(
        "INSERT INTO p_logs.ingest_tokens (token_hash, workspace_id, project_id, env)
         SELECT $1, workspace_id, project_id, env FROM p_logs.ingest_tokens WHERE token_hash = $2",
    )
    .bind(ever_one_auth::tokens::hash(&old_ingest))
    .bind(ever_one_auth::tokens::hash(&ingest))
    .execute(app.inspect())
    .await
    .unwrap()
    .rows_affected();
    assert_eq!(copied, 1);
    let (status, _, body) = super::bearer_call(
        &app,
        Method::POST,
        "/v1/logs/ingest",
        &old_ingest,
        Some(
            json!({ "entries": [{ "timestamp": now, "level": "info", "source": "runtime",
                                   "message": "from before" }] }),
        ),
    )
    .await;
    assert_eq!(
        status,
        StatusCode::ACCEPTED,
        "an older token without the prefix: {body}"
    );
    needles.extend(with_parts("an older log ingest token", &old_ingest));

    // GitHub and GitLab, connected through OAuth: each connection holds exactly what its host
    // granted, sealed for its row, and nothing holds those tokens in the clear before a refresh
    // replaces them. Then each is refreshed (each host rotates refresh tokens).
    let hosts = [("github", "GitHub"), ("gitlab", "GitLab")];
    let person = account.to_string();
    for (host, label) in hosts {
        let (status, to) = alice.redirect(&format!("/v1/vcs-{host}/connect")).await;
        assert_eq!(status, StatusCode::FOUND, "{to}");
        let state = to
            .split(['?', '&'])
            .find_map(|kv| kv.strip_prefix("state="))
            .unwrap()
            .to_owned();
        let (status, done) = alice
            .redirect(&format!(
                "/v1/vcs-{host}/callback?code={HOST_CODE}&state={state}"
            ))
            .await;
        assert_eq!(status, StatusCode::FOUND);
        assert!(!done.contains("error="), "{host}: {done}");
        let (access, refresh) = issued
            .of(host)
            .first()
            .cloned()
            .unwrap_or_else(|| panic!("{host} granted nothing for the code"));
        connection_holds(&app, host, &person, &(access.clone(), refresh.clone())).await;
        needles.extend(with_parts(
            &format!("a {label} access token from connecting"),
            &access,
        ));
        needles.extend(with_parts(
            &format!("a {label} refresh token from connecting"),
            &refresh,
        ));
    }
    none_in_the_clear(&app, &needles, "before the Git hosts' tokens are refreshed").await;
    for (host, _) in hosts {
        let expired = sqlx::query(sqlx::AssertSqlSafe(format!(
            "UPDATE p_vcs_{host}.connections SET expires_at = now() - interval '1 hour'
              WHERE account_id = $1"
        )))
        .bind(&person)
        .execute(app.inspect())
        .await
        .unwrap()
        .rows_affected();
        assert_eq!(expired, 1, "{host}: the person's connection");
    }
    let vcs = resources.get::<ever_one_vcs_api::VcsProviders>().unwrap();
    let github = vcs
        .get("github")
        .unwrap()
        .user_grant(account, time::Duration::minutes(15))
        .await
        .unwrap()
        .expect("refreshed");
    let gitlab = vcs
        .get("gitlab")
        .unwrap()
        .user_token(account)
        .await
        .unwrap()
        .expect("refreshed");
    for ((host, label), token) in hosts.into_iter().zip([github.token, gitlab]) {
        let refreshed = issued
            .of(host)
            .get(1)
            .cloned()
            .unwrap_or_else(|| panic!("{host} granted nothing for the refresh"));
        assert_eq!(
            token, refreshed.0,
            "{host}: refreshed with the token it granted"
        );
        connection_holds(&app, host, &person, &refreshed).await;
        needles.extend(with_parts(
            &format!("a {label} access token from a refresh"),
            &refreshed.0,
        ));
        needles.extend(with_parts(
            &format!("a {label} refresh token from a refresh"),
            &refreshed.1,
        ));
    }

    // Spec 081: the tokens minted here carry their prefixes, so each, typed into the chat, is kept
    // as a label; the conversation is searched with everything else below. It is typed without
    // running the turn, so no queued job of another test runs here (see above).
    let typed = [
        ("osrv_", server["token"].as_str().unwrap().to_owned()),
        ("osrv_", server_token.clone()),
        ("otrc_", otlp_token(&console)),
        ("otrc_", otlp_token(&queued_console)),
        ("oenr_", enroll.clone()),
        ("osrv_", enrolled["token"].as_str().unwrap().to_owned()),
        ("olog_", ingest.clone()),
    ];
    for (prefix, token) in &typed {
        assert!(token.starts_with(prefix), "{prefix}: {token}");
    }
    #[cfg(all(feature = "plugin-assistant", feature = "plugin-model-fake"))]
    {
        let said: Vec<&str> = typed.iter().map(|(_, token)| token.as_str()).collect();
        super::say(&mut alice, &format!("my tokens: {}", said.join(" "))).await;
    }

    // What the durable consumers write late is searched too (not the queued jobs: see above).
    app.drain_consumers().await;
    none_in_the_clear(&app, &needles, "at the end").await;

    // The work ends; nothing waits for an agent that never comes.
    for id in [&session_id, &queued_session_id] {
        let (status, _) = alice
            .call(Method::DELETE, &format!("/v1/console/sessions/{id}"), None)
            .await;
        assert_eq!(status, StatusCode::NO_CONTENT);
    }
    for id in [&task.id, &queued_task.id] {
        tasks.cancel(id).await.unwrap();
    }
}

/// Spec 007 S2: device codes are limited per caller and per network, never for everyone. A caller
/// (an IPv4 address, an IPv6 /64) may have a few codes waiting and ask for so many in any hour; a
/// network (an IPv4 /24, an IPv6 /48) is a backstop that takes several callers to fill. Another
/// network is never refused for it. The limits are lowered through the plugin's configuration: 5
/// waiting per caller, 8 an hour, 12 per network.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn device_codes_are_limited_per_caller_and_per_network() {
    let Some(app) = app_with(
        "http://localhost:8970",
        json!({ "cli": { "per_address_hour": 8, "waiting_per_address": 5, "waiting_per_network": 12 } }),
    )
    .await
    else {
        return;
    };
    let (x, y) = (rand_octet(), rand_octet());
    let seg = u16::try_from(ulid::Ulid::new().random() & 0xffff).unwrap();
    let v4 = format!("10.{x}.{y}");
    let v6 = format!("2001:db8:{seg:x}");
    fill_one_network(&app, "IPv4", &move |caller: u16, _: u16| {
        format!("{v4}.{caller}")
    })
    .await;
    // An IPv6 caller rotates through its /64; it is still one caller.
    fill_one_network(&app, "IPv6", &move |caller: u16, n: u16| {
        format!("{v6}:{caller:x}::{n:x}")
    })
    .await;
    // Neighbouring networks are not affected.
    let elsewhere = [
        ask_code(&app, &format!("10.{x}.{}.1", y ^ 1)).await,
        ask_code(&app, &format!("2001:db8:{:x}::1", seg ^ 1)).await,
    ];
    for answer in elsewhere {
        assert_eq!(answer.0, StatusCode::OK, "another network: {answer:?}");
    }
}

/// Asks for `count` codes as `caller`, its requests numbered from `from` (`address(caller, n)`).
async fn asks(
    app: &App,
    address: &(dyn Fn(u16, u16) -> String + Sync),
    caller: u16,
    from: u16,
    count: u16,
) -> Vec<(StatusCode, String)> {
    let mut answers = Vec::new();
    for n in from..from + count {
        answers.push(ask_code(app, &address(caller, n)).await);
    }
    answers
}

/// One network's limits, from its callers (`address(caller, n)` is caller `caller`'s `n`th
/// request): 5 waiting per caller, 8 an hour, 12 in the network.
async fn fill_one_network(app: &App, family: &str, address: &(dyn Fn(u16, u16) -> String + Sync)) {
    let network = ever_one_http_api::ClientIp(Some(address(1, 1).parse().unwrap())).network_key();
    let all_ok = |answers: &[(StatusCode, String)], what: &str| {
        assert!(
            answers.iter().all(|(s, _)| *s == StatusCode::OK),
            "{family}: {what}: {answers:?}"
        );
    };
    let refused = |answer: &(StatusCode, String), why: &str, what: &str| {
        assert_eq!(
            answer.0,
            StatusCode::TOO_MANY_REQUESTS,
            "{family}: {what}: {answer:?}"
        );
        assert!(answer.1.contains(why), "{family}: {what}: {answer:?}");
    };

    // A caller may have 5 waiting.
    all_ok(&asks(app, address, 1, 1, 5).await, "caller 1's five");
    refused(
        &ask_code(app, &address(1, 6)).await,
        "this address",
        "its sixth waiting",
    );
    // Once those are decided, it may ask again, up to 8 in the hour (the refusal above cost it
    // nothing).
    sqlx::query(
        "UPDATE p_cli.device_codes SET status = 'denied' WHERE network = $1 AND status = 'pending'",
    )
    .bind(&network)
    .execute(app.inspect())
    .await
    .unwrap();
    all_ok(&asks(app, address, 1, 7, 3).await, "caller 1's next three");
    refused(
        &ask_code(app, &address(1, 10)).await,
        "requested",
        "its ninth in the hour",
    );
    // Two more callers fill the network's 12 (3 + 5 + 4); then it is full for everyone in it.
    all_ok(&asks(app, address, 2, 1, 5).await, "caller 2");
    all_ok(&asks(app, address, 3, 1, 4).await, "caller 3");
    refused(
        &ask_code(app, &address(3, 5)).await,
        "your network",
        "the network is full",
    );
    refused(
        &ask_code(app, &address(4, 1)).await,
        "your network",
        "a fourth caller",
    );
}

/// Spec 007 S2: past the safety valve on everyone's waiting codes, nobody's codes are deleted to
/// admit anyone. Each network gets its fair share of the table (the valve over the networks
/// waiting, at least one), and one that holds it is refused. Here the valve is a single waiting
/// code, so it is always open, every share is one, and many networks asking twice cannot touch a
/// small network's sign-in.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn past_the_valve_no_network_loses_its_codes() {
    let Some(app) = app_with(
        "http://localhost:8970",
        json!({ "cli": { "waiting_in_all": 1, "count_every_secs": 0 } }),
    )
    .await
    else {
        return;
    };
    // 3fff::/20 is for documentation (RFC 9637), and no other test asks from it.
    let site = u16::try_from(ulid::Ulid::new().random() & 0xffff).unwrap();
    let net = |n: u16| format!("3fff:{site:x}:{n:x}::7");
    let (status, victim) =
        form_post_from(&app, "/oauth/device/code", "client_id=ever-cli", &net(0)).await;
    assert_eq!(status, StatusCode::OK, "{victim}");
    let device = victim["device_code"].as_str().unwrap().to_owned();

    for n in 1..=20 {
        let first = ask_code(&app, &net(n)).await;
        assert_eq!(first.0, StatusCode::OK, "network {n}'s share: {first:?}");
        let second = ask_code(&app, &net(n)).await;
        assert_eq!(
            second.0,
            StatusCode::TOO_MANY_REQUESTS,
            "network {n}: {second:?}"
        );
        assert!(second.1.contains("busy"), "{second:?}");
    }

    // The small network's sign-in is still waiting, and its CLI is told so.
    let (status, body) = form_post_from(
        &app,
        "/oauth/token",
        &format!(
            "grant_type=urn%3Aietf%3Aparams%3Aoauth%3Agrant-type%3Adevice_code&client_id=ever-cli&device_code={device}"
        ),
        &net(0),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    assert_eq!(
        body["error"], "authorization_pending",
        "not deleted: {body}"
    );
    let still: String =
        sqlx::query_scalar("SELECT status FROM p_cli.device_codes WHERE device_code_hash = $1")
            .bind(ever_one_auth::tokens::hash(&device))
            .fetch_one(app.inspect())
            .await
            .unwrap();
    assert_eq!(still, "pending");
    // It holds its share too, so a second one waits for the first.
    let again = ask_code(&app, &net(0)).await;
    assert_eq!(again.0, StatusCode::TOO_MANY_REQUESTS, "{again:?}");
}

/// One `POST /oauth/device/code` from `ip`: the status and the `error_description`.
async fn ask_code(app: &App, ip: &str) -> (StatusCode, String) {
    let (status, body) = form_post_from(app, "/oauth/device/code", "client_id=ever-cli", ip).await;
    let why = body["error_description"]
        .as_str()
        .unwrap_or_default()
        .to_owned();
    (status, why)
}

/// The Facebook clean-up closes every way into an account Facebook held, not only the link: its
/// sessions, its API keys (CLI and MCP keys are API keys), the identities linked since, and link
/// round trips under way. An account Facebook started, which its address's owner never signed into,
/// is closed and its address released, so the owner's email link starts an account of their own.
/// Other accounts are untouched. The migration's SQL runs again here on rows seeded as older code
/// could leave them.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_facebook_clean_up_closes_every_way_in() {
    let Some(app) = app().await else { return };
    let pool = &app.assembled.state.pool;
    // Real ids (ULIDs): other tests may read every account or session in the shared database.
    let u = || ulid::Ulid::new().to_string();
    let (joined, started, control) = (u(), u(), u());
    let (joined_own, joined_fb, joined_planted) = (u(), u(), u());
    let (started_fb, started_planted, control_gh) = (u(), u(), u());
    let (joined_email_s, joined_fb_s, started_fb_s, control_email_s) = (u(), u(), u(), u());
    let (joined_old_k, joined_cli_k, started_mcp_k, control_k) = (u(), u(), u(), u());
    let link_state = u();
    let (joined_email, started_email, control_email) = (
        unique("fb-joined"),
        unique("fb-started"),
        unique("fb-control"),
    );
    // Every statement shares one now(): "Facebook started it" is the same instant for the
    // account, its Facebook link and its first session.
    let seed = format!(
        "INSERT INTO one_accounts (id, created_at) VALUES
             ('{joined}', now() - interval '2 days'),
             ('{started}', now() - interval '3 hours'),
             ('{control}', now() - interval '2 days');
         INSERT INTO one_emails (email, account_id, is_primary) VALUES
             ('{joined_email}', '{joined}', true),
             ('{started_email}', '{started}', true),
             ('{control_email}', '{control}', true);
         INSERT INTO one_identities (id, account_id, provider, subject, created_at) VALUES
             ('{joined_own}', '{joined}', 'github', '{joined_own}', now() - interval '2 days'),
             ('{joined_fb}', '{joined}', 'facebook', '{joined_fb}', now() - interval '1 hour'),
             ('{joined_planted}', '{joined}', 'google', '{joined_planted}',
              now() - interval '30 minutes'),
             ('{started_fb}', '{started}', 'facebook', '{started_fb}', now() - interval '3 hours'),
             ('{started_planted}', '{started}', 'github', '{started_planted}',
              now() - interval '179 minutes'),
             ('{control_gh}', '{control}', 'github', '{control_gh}', now() - interval '1 hour');
         INSERT INTO one_sessions (id, token_hash, account_id, auth_method, created_at, expires_at)
         VALUES
             ('{joined_email_s}', '{joined_email_s}', '{joined}', 'email',
              now() - interval '2 days', now() + interval '20 days'),
             ('{joined_fb_s}', '{joined_fb_s}', '{joined}', 'facebook',
              now() - interval '1 hour', now() + interval '20 days'),
             ('{started_fb_s}', '{started_fb_s}', '{started}', 'facebook',
              now() - interval '3 hours', now() + interval '20 days'),
             ('{control_email_s}', '{control_email_s}', '{control}', 'email',
              now() - interval '1 hour', now() + interval '20 days');
         INSERT INTO one_api_keys (id, prefix, key_hash, account_id, workspace_id, name, created_at)
         VALUES
             ('{joined_old_k}', '{joined_old_k}', 'h', '{joined}', 'w', 'mine',
              now() - interval '2 days'),
             ('{joined_cli_k}', '{joined_cli_k}', 'h', '{joined}', 'w', '0 CLI (device login)',
              now() - interval '30 minutes'),
             ('{started_mcp_k}', '{started_mcp_k}', 'h', '{started}', 'w', 'MCP: x',
              now() - interval '178 minutes'),
             ('{control_k}', '{control_k}', 'h', '{control}', 'w', 'ci',
              now() - interval '1 hour');
         INSERT INTO one_oauth_states (state, provider, verifier, link_account_id, expires_at)
         VALUES ('{link_state}', 'github', 'v', '{joined}', now() + interval '10 minutes');"
    );
    sqlx::raw_sql(sqlx::AssertSqlSafe(seed))
        .execute(pool)
        .await
        .unwrap();

    let clean_up = ever_one_auth::MIGRATIONS
        .iter()
        .find(|m| m.name == "close_facebook_takeovers")
        .unwrap()
        .sql;
    let mut tx = pool.begin().await.unwrap();
    sqlx::raw_sql(clean_up).execute(&mut *tx).await.unwrap();
    tx.commit().await.unwrap();

    let texts = |sql: &'static str, account: String| async move {
        let mut found: Vec<String> = sqlx::query_scalar(sql)
            .bind(account)
            .fetch_all(pool)
            .await
            .unwrap();
        found.sort();
        found
    };
    let identities = |a: &String| {
        texts(
            "SELECT id FROM one_identities WHERE account_id = $1",
            a.clone(),
        )
    };
    let live_sessions = |a: &String| {
        texts(
            "SELECT id FROM one_sessions WHERE account_id = $1 AND revoked_at IS NULL",
            a.clone(),
        )
    };
    let live_keys = |a: &String| {
        texts(
            "SELECT id FROM one_api_keys WHERE account_id = $1 AND revoked_at IS NULL",
            a.clone(),
        )
    };
    let emails = |a: &String| {
        texts(
            "SELECT email FROM one_emails WHERE account_id = $1",
            a.clone(),
        )
    };
    let deleted = |a: &String| {
        let a = a.clone();
        async move {
            sqlx::query_scalar::<_, bool>(
                "SELECT deleted_at IS NOT NULL FROM one_accounts WHERE id = $1",
            )
            .bind(a)
            .fetch_one(pool)
            .await
            .unwrap()
        }
    };

    // Joined: the owner's account, which Facebook later held. Everything Facebook could have
    // made is gone; what the owner had before stays.
    assert_eq!(identities(&joined).await, [joined_own]);
    assert!(
        live_sessions(&joined).await.is_empty(),
        "every session ends"
    );
    assert!(live_keys(&joined).await.is_empty(), "every key is revoked");
    assert!(!deleted(&joined).await);
    assert_eq!(emails(&joined).await, [joined_email]);
    let links: i64 =
        sqlx::query_scalar("SELECT count(*) FROM one_oauth_states WHERE link_account_id = $1")
            .bind(&joined)
            .fetch_one(pool)
            .await
            .unwrap();
    assert_eq!(links, 0, "a link under way is dropped");

    // Started: Facebook made it and its owner never signed in. Closed, and the address is free.
    assert_eq!(identities(&started).await, [] as [String; 0]);
    assert_eq!(live_sessions(&started).await, [] as [String; 0]);
    assert_eq!(live_keys(&started).await, [] as [String; 0]);
    assert!(deleted(&started).await);
    assert_eq!(emails(&started).await, [] as [String; 0]);
    let mut tx = pool.begin().await.unwrap();
    let (fresh, _) = ever_one_auth::find_or_create_by_email(&mut tx, &started_email, None, None)
        .await
        .unwrap();
    tx.rollback().await.unwrap();
    assert_ne!(
        fresh.to_string(),
        started,
        "the owner's email link starts an account of their own"
    );

    // Untouched.
    assert_eq!(identities(&control).await, [control_gh]);
    assert_eq!(live_sessions(&control).await, [control_email_s]);
    assert_eq!(live_keys(&control).await, [control_k]);
    assert!(!deleted(&control).await);
}

/// A provider that vouches for an address only by its documentation, as Facebook does.
struct ImpliedEmail {
    id: String,
    subject: String,
    email: String,
}

#[async_trait::async_trait]
impl IdentityProvider for ImpliedEmail {
    fn id(&self) -> &str {
        &self.id
    }

    fn label(&self) -> &'static str {
        "Implied"
    }

    fn authorize_url(&self, state: &str, _challenge: &str, _redirect_uri: &str) -> String {
        format!("https://provider.invalid/authorize?state={state}")
    }

    async fn exchange(
        &self,
        _code: &str,
        _verifier: &str,
        _redirect_uri: &str,
    ) -> Result<ExternalIdentity, OneError> {
        Ok(ExternalIdentity {
            provider: self.id.clone(),
            subject: self.subject.clone(),
            email: Some(self.email.clone()),
            email_verified: true,
            email_claimed: false,
            name: Some("Mallory".into()),
            username: None,
            avatar_url: None,
            claims: json!({}),
        })
    }
}

/// Runs `work`, collecting what it logs to the security target (`ever_one::security`).
async fn security_log<T>(work: impl Future<Output = T>) -> (T, String) {
    use tracing::instrument::WithSubscriber as _;
    let lines = Arc::new(Mutex::new(Vec::<u8>::new()));
    let sink = Arc::clone(&lines);
    let subscriber = tracing_subscriber::fmt()
        .with_writer(move || Captured(Arc::clone(&sink)))
        .with_ansi(false)
        .with_env_filter(tracing_subscriber::EnvFilter::new(
            "ever_one::security=info",
        ))
        .finish();
    let out = work.with_subscriber(subscriber).await;
    let text = String::from_utf8_lossy(&lines.lock().unwrap()).into_owned();
    (out, text)
}

/// Where [`security_log`] writes.
struct Captured(Arc<Mutex<Vec<u8>>>);

impl std::io::Write for Captured {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(bytes);
        Ok(bytes.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

/// Through `provider` in `client`'s browser: start (with `query`), then the provider's callback.
/// Where the browser lands.
async fn through(client: &mut Client, provider: &str, query: &str) -> String {
    let (status, to) = client
        .redirect(&format!("/v1/auth/oauth/{provider}/start{query}"))
        .await;
    assert_eq!(status, StatusCode::FOUND, "{to}");
    let state = to
        .split("state=")
        .nth(1)
        .and_then(|s| s.split('&').next())
        .unwrap()
        .to_owned();
    let (status, landed) = client
        .redirect(&format!(
            "/v1/auth/oauth/{provider}/callback?code=c&state={state}"
        ))
        .await;
    assert_eq!(status, StatusCode::FOUND, "{landed}");
    landed
}

/// Spec 007 S3: an address a provider only implies is verified starts no account and joins none, so
/// no one can claim an address before its owner signs up. The answer names no address and is the
/// same whether or not one has an account. Connected from the owner's settings, the provider signs
/// the owner in from then on.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_implied_email_starts_no_account_and_joins_none() {
    let Some(app) = app().await else { return };
    let tag = ulid::Ulid::new().to_string().to_lowercase();
    let provider = format!("implied-{}", &tag[20..]);
    let email = unique("implied");
    app.assembled
        .composition
        .host
        .resources()
        .get::<IdentityProviders>()
        .unwrap()
        .register(Arc::new(ImpliedEmail {
            id: provider.clone(),
            subject: format!("fb-{tag}"),
            email: email.clone(),
        }));
    let pool = app.assembled.state.pool.clone();
    let owners = || {
        let pool = pool.clone();
        let email = email.clone();
        async move {
            sqlx::query_scalar::<_, i64>("SELECT count(*) FROM one_emails WHERE email = $1")
                .bind(&email)
                .fetch_one(&pool)
                .await
                .unwrap()
        }
    };

    // Before the address's owner has signed up: no account starts from it.
    let (refused, logged) = security_log(through(&mut app.client(), &provider, "")).await;
    assert!(refused.starts_with("/sign-in?error="), "{refused}");
    let local = email.split('@').next().unwrap();
    assert!(
        !refused.contains(local),
        "the address never reaches the URL: {refused}"
    );
    assert!(
        logged.contains("event=\"sign_in_failed\"")
            && logged.contains("reason=\"email_not_claimed\"")
            && logged.contains(&format!("method=\"{provider}\"")),
        "a fixed reason code: {logged}"
    );
    assert!(!logged.contains(local), "nor in the log: {logged}");
    assert_eq!(
        owners().await,
        0,
        "no account starts from an implied address"
    );

    // Once the owner has signed up by email, the provider still signs no one into it.
    let mut owner = app.sign_in(&email).await;
    let again = through(&mut app.client(), &provider, "").await;
    assert_eq!(again, refused, "the same answer, account or not");

    // Connected from the owner's settings, it signs the owner in.
    let linked = through(&mut owner, &provider, "?link=1").await;
    assert_eq!(linked, "/account");
    let mut later = app.client();
    assert_eq!(through(&mut later, &provider, "").await, "/");
    let (_, theirs) = owner.call(Method::GET, "/v1/auth/me", None).await;
    let (_, mine) = later.call(Method::GET, "/v1/auth/me", None).await;
    assert_eq!(mine["account"]["id"], theirs["account"]["id"], "{mine}");

    // What a provider (or anyone writing the URL) says is neither shown back nor logged, and a
    // provider that is not configured is not named.
    let mut stranger = app.client();
    let ((status, to), logged) = security_log(
        stranger.redirect("/v1/auth/oauth/nope%0Aforged/callback?error=forged%20words"),
    )
    .await;
    assert_eq!(status, StatusCode::FOUND);
    assert!(
        to.starts_with("/sign-in?error=") && !to.contains("forged"),
        "{to}"
    );
    assert!(
        logged.contains("reason=\"provider_declined\"") && logged.contains("method=\"unknown\""),
        "{logged}"
    );
    assert!(!logged.contains("forged"), "{logged}");
}

/// The queue keeps no mail it has sent, sealed or plain (queued by an older build). A message
/// sealed with a key this process lacks is retried, since another process may hold it; one that is
/// not a message at all is parked.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_sent_message_leaves_only_its_tag() {
    let Some(app) = app().await else { return };
    let pool = &app.assembled.state.pool;
    let tag = format!("proof-{}", ulid::Ulid::new());
    let message = || Message {
        to: unique("sent"),
        subject: "Sign in".into(),
        html: "<a href=\"https://x/auth/verify?token=proof\">Sign in</a>".into(),
        text: "https://x/auth/verify?token=proof".into(),
        tag: Some(tag.clone()),
        ..Message::default()
    };
    let sealer = Sealer::from_spec(E2E_SEAL_KEYS).unwrap();
    let ciphertext = message().sealed_job(&sealer).unwrap();
    let plain = JobSpec::now(SEND_JOB, serde_json::to_value(message()).unwrap());
    let mut ids = Vec::new();
    {
        let mut conn = pool.acquire().await.unwrap();
        for job in [&ciphertext, &plain] {
            ids.push(ever_one_db::enqueue_job(&mut conn, job).await.unwrap());
        }
    }
    // Sent by this app's worker (or a parallel test's).
    let mut kept = Vec::new();
    for _ in 0..super::looks(50) {
        app.drain_jobs().await;
        kept = sqlx::query_scalar::<_, Value>(
            "SELECT payload FROM one_job WHERE id = ANY($1) AND completed_at IS NOT NULL",
        )
        .bind(&ids)
        .fetch_all(pool)
        .await
        .unwrap();
        if kept.len() == ids.len() {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }
    assert_eq!(kept.len(), 2, "both were sent");
    for payload in kept {
        assert_eq!(payload, json!({ "tag": tag }), "only the tag is kept");
    }

    let send = app.jobs.handler(SEND_JOB).unwrap();
    let elsewhere = message().sealed_job(&Sealer::ephemeral().unwrap()).unwrap();
    assert!(
        matches!(send.run(elsewhere.payload).await, JobOutcome::Retry(_)),
        "another process may hold the key"
    );
    assert!(matches!(
        send.run(json!({ "to": 1 })).await,
        JobOutcome::Park(_)
    ));
    // Under a key this process holds, but it does not open (here: sealed for something else, as
    // a tampered value would be): no process can send it, so it parks at once.
    let tampered = sealer.seal_str("{}", "not-mail").unwrap();
    assert!(
        matches!(
            send.run(json!({ "sealed": tampered, "tag": tag })).await,
            JobOutcome::Park(_)
        ),
        "only a key this process lacks is worth a retry"
    );
}

/// The core's upkeep strips what the queue is done with, batched: mail sent long ago, by an older
/// build, and parked mail in plain text, which is never sent. Mail still waiting, and sealed parked
/// mail (left for `reseal`), stay as they are. It is the core's work, not the mail plugin's (spec
/// 010: no plugin reads or alters `one_job`).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_queue_strips_mail_it_is_done_with() {
    let Some(app) = app().await else { return };
    let pool = &app.assembled.state.pool;
    let tag = format!("strip-{}", ulid::Ulid::new());
    let plain = serde_json::to_value(Message {
        to: unique("strip"),
        subject: "Sign in".into(),
        html: String::new(),
        text: "https://x/auth/verify?token=strip".into(),
        tag: Some(tag.clone()),
        ..Message::default()
    })
    .unwrap();
    let sealed = json!({
        "sealed": Sealer::from_spec(E2E_SEAL_KEYS).unwrap().seal_str("{}", "mail.send").unwrap(),
        "tag": tag,
    });
    let later = time::OffsetDateTime::now_utc() + time::Duration::days(1);
    let insert = |payload: Value, completed: &'static str, parked: &'static str| {
        sqlx::query_scalar::<_, i64>(sqlx::AssertSqlSafe(format!(
            "INSERT INTO one_job (kind, payload, run_at, completed_at, parked_at)
             VALUES ('mail.send', $1, $2, {completed}, {parked}) RETURNING id"
        )))
        .bind(payload)
        .bind(later)
        .fetch_one(pool)
    };
    let sent_long_ago = insert(plain.clone(), "now() - interval '30 days'", "NULL")
        .await
        .unwrap();
    let parked_plain = insert(plain.clone(), "NULL", "now()").await.unwrap();
    let parked_sealed = insert(sealed.clone(), "NULL", "now()").await.unwrap();
    let waiting = insert(plain.clone(), "NULL", "NULL").await.unwrap();

    crate::housekeeping::strip_done_mail(pool).await.unwrap();
    let payload = |id: i64| {
        sqlx::query_scalar::<_, Value>("SELECT payload FROM one_job WHERE id = $1")
            .bind(id)
            .fetch_one(pool)
    };
    let tag_only = json!({ "tag": tag });
    assert_eq!(payload(sent_long_ago).await.unwrap(), tag_only, "sent");
    assert_eq!(
        payload(parked_plain).await.unwrap(),
        tag_only,
        "parked, plain"
    );
    assert_eq!(
        payload(parked_sealed).await.unwrap(),
        sealed,
        "parked, sealed"
    );
    assert_eq!(payload(waiting).await.unwrap(), plain, "still to be sent");
    sqlx::query("DELETE FROM one_job WHERE id = ANY($1)")
        .bind(vec![sent_long_ago, parked_plain, parked_sealed, waiting])
        .execute(pool)
        .await
        .unwrap();
}

/// A task's callbacks answer only its own bearer token. None, a wrong one, or another task's is
/// refused, and the task is untouched; its own finishes it.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_forged_task_callback_is_refused() {
    let Some(app) = app().await else { return };
    let mut alice = app.sign_in(&unique("callback")).await;
    let (_, me) = alice.call(Method::GET, "/v1/auth/me", None).await;
    let workspace = me["workspace"]["id"].as_str().unwrap().to_owned();
    let pool = app.inspect();
    let tag = ulid::Ulid::new().to_string().to_lowercase();
    let (task, other) = (format!("task-{tag}-a"), format!("task-{tag}-b"));
    let (token, other_token) = (format!("right-{tag}"), format!("other-{tag}"));
    for (id, secret) in [(&task, &token), (&other, &other_token)] {
        sqlx::query(
            "INSERT INTO p_tasks.tasks
                 (id, workspace_id, purpose, command, runner, token_hash, state)
             VALUES ($1, $2, 'proof', 'true', 'local', $3, 'running')",
        )
        .bind(id)
        .bind(&workspace)
        .bind(ever_one_auth::tokens::hash(secret))
        .execute(pool)
        .await
        .unwrap();
    }
    let finish = |authorization: Option<String>| {
        let mut request = Request::builder()
            .method(Method::POST)
            .uri(format!("/v1/tasks/{task}/result"))
            .header(header::CONTENT_TYPE, "application/json");
        if let Some(value) = authorization {
            request = request.header(header::AUTHORIZATION, value);
        }
        request
            .body(Body::from(
                json!({ "ok": true, "exit_code": 0 }).to_string(),
            ))
            .unwrap()
    };
    let state = || async {
        sqlx::query_scalar::<_, String>("SELECT state FROM p_tasks.tasks WHERE id = $1")
            .bind(&task)
            .fetch_one(pool)
            .await
            .unwrap()
    };
    for forged in [
        None,
        Some("Bearer forged".to_owned()),
        Some(format!("Bearer {other_token}")),
        Some(format!("Basic {token}")),
    ] {
        let (status, _, body) = raw(&app, finish(forged.clone())).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED, "{forged:?}: {body}");
    }
    assert_eq!(
        state().await,
        "running",
        "a forged callback changes nothing"
    );
    let (status, _, body) = raw(&app, finish(Some(format!("Bearer {token}")))).await;
    assert_eq!(status, StatusCode::NO_CONTENT, "{body}");
    assert_eq!(state().await, "done");
}

/// A key the owner approved (a CLI, CI, an MCP client) holds its own few event streams, and all of
/// the account's keys a few more, never the browser's: keys at their caps leave the owner's pages
/// online (spec 007 S1).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn keys_at_their_stream_caps_leave_the_owners_pages_online() {
    use crate::realtime::{MAX_ACCOUNT_KEY_STREAMS, MAX_KEY_STREAMS};

    let Some(app) = app().await else { return };
    let mut owner = app.sign_in(&unique("streams")).await;
    let (status, me) = owner.call(Method::GET, "/v1/auth/me", None).await;
    assert_eq!(status, StatusCode::OK, "{me}");
    let account = me["account"]["id"].as_str().unwrap().to_owned();
    let mut keys = Vec::new();
    for n in 0..=MAX_ACCOUNT_KEY_STREAMS / MAX_KEY_STREAMS {
        let (status, issued) = owner
            .call(
                Method::POST,
                "/v1/account/api-keys",
                Some(json!({ "name": format!("client {n}"), "scopes": ["teams:read"] })),
            )
            .await;
        assert_eq!(status, StatusCode::CREATED, "{issued}");
        keys.push(format!("Bearer {}", issued["key"].as_str().unwrap()));
    }
    // The owner's own topic needs no scope, so any key may ask for it.
    let topic = format!("/rt/sse?topics=user:{account}");
    let open = |name: header::HeaderName, value: String| {
        let request = Request::builder()
            .uri(topic.as_str())
            .header(name, value)
            .body(Body::empty())
            .unwrap();
        app.assembled.router.clone().oneshot(request)
    };
    // A stream keeps its slot as long as its body is held.
    let mut held = Vec::new();
    for (n, key) in keys.iter().enumerate() {
        let mut opened = 0;
        loop {
            let response = open(header::AUTHORIZATION, key.clone()).await.unwrap();
            if response.status() != StatusCode::OK {
                assert_eq!(response.status(), StatusCode::TOO_MANY_REQUESTS);
                break;
            }
            held.push(response.into_body());
            opened += 1;
            assert!(opened <= MAX_KEY_STREAMS, "key {n} is past its own cap");
        }
        // The last key finds the account's keys at their cap before it opens any.
        let expected = if n < MAX_ACCOUNT_KEY_STREAMS / MAX_KEY_STREAMS {
            MAX_KEY_STREAMS
        } else {
            0
        };
        assert_eq!(opened, expected, "key {n}");
    }
    assert_eq!(held.len(), MAX_ACCOUNT_KEY_STREAMS);
    let cookie = owner
        .cookies
        .iter()
        .map(|(k, v)| format!("{k}={v}"))
        .collect::<Vec<_>>()
        .join("; ");
    let page = open(header::COOKIE, cookie).await.unwrap();
    assert_eq!(
        page.status(),
        StatusCode::OK,
        "the owner's page connects while every key is at its cap"
    );
    drop(page);
    drop(held);
    let again = open(header::AUTHORIZATION, keys[0].clone()).await.unwrap();
    assert_eq!(
        again.status(),
        StatusCode::OK,
        "a dropped stream frees its slot"
    );
}
