//! Image registries end to end (spec 032 / H11) on the assembled app, the fake registry provider
//! and real Postgres: a workspace's registries with a sealed credential that no surface shows, one
//! default push registry, the connection test, the built-in registry a workspace cannot change,
//! events and audit rows without the secret, permissions and tenancy.

use axum::http::{Method, StatusCode};
use ever_one_core::WorkspaceId;
use serde_json::{Value, json};

use super::{App, Client, app_with, join, unique};

const URL: &str = "http://localhost:8970";
const SECRET: &str = "registry-e2e-secret-value-7f3a";

async fn app() -> Option<App> {
    app_with(URL, json!({ "registry-fake": { "enabled": true } })).await
}

/// A signed-in owner of a fresh team, and the team's id.
async fn owner(app: &App, tag: &str) -> (Client, WorkspaceId) {
    let mut client = app.sign_in(&unique(tag)).await;
    let (status, team) = client
        .call(
            Method::POST,
            "/v1/teams",
            Some(json!({ "name": format!("Registry {tag}") })),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{team}");
    let ws = team["id"].as_str().unwrap().parse().unwrap();
    (client, ws)
}

async fn create(client: &mut Client, body: Value) -> (StatusCode, Value) {
    client
        .call(Method::POST, "/v1/registry/registries", Some(body))
        .await
}

async fn list(client: &mut Client) -> Value {
    let (status, body) = client
        .call(Method::GET, "/v1/registry/registries", None)
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    body
}

fn ids(listed: &Value) -> Vec<String> {
    listed["registries"]
        .as_array()
        .unwrap()
        .iter()
        .map(|r| r["id"].as_str().unwrap().to_owned())
        .collect()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_workspace_keeps_its_registries_with_a_sealed_credential() {
    let Some(app) = app().await else { return };
    let (mut alice, ws) = owner(&app, "reg-alice").await;

    let listed = list(&mut alice).await;
    assert!(
        listed["providers"]
            .as_array()
            .unwrap()
            .iter()
            .any(|p| p == "fake"),
        "{listed}"
    );

    // Create: the secret goes in, never comes out.
    let (status, main) = create(
        &mut alice,
        json!({
            "name": "Main",
            "provider": "fake",
            "flavour": "generic",
            "endpoint": "https://registry.e2e.test:5000/",
            "namespace": "acme",
            "credential": { "username": "robot", "password": SECRET },
            "default_push": true
        }),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{main}");
    assert!(!main.to_string().contains(SECRET), "{main}");
    assert_eq!(main["endpoint"], "registry.e2e.test:5000");
    assert_eq!(main["username"], "robot");
    assert_eq!(main["has_credential"], true);
    assert_eq!(main["default_push"], true);
    assert_eq!(main["builtin"], false);
    let main_id = main["id"].as_str().unwrap().to_owned();
    assert!(main_id.starts_with("reg_"), "{main_id}");

    // At rest: sealed, not the plaintext.
    let (sealed,): (Option<String>,) =
        sqlx::query_as("SELECT credential_sealed FROM p_registry.registries WHERE id = $1")
            .bind(&main_id)
            .fetch_one(app.inspect())
            .await
            .unwrap();
    let sealed = sealed.expect("a sealed credential");
    assert!(!sealed.contains(SECRET));

    let (status, shown) = alice
        .call(
            Method::GET,
            &format!("/v1/registry/registries/{main_id}"),
            None,
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{shown}");
    assert!(!shown.to_string().contains(SECRET));

    // The connection test opens the credential and reaches the provider.
    let (status, tested) = alice
        .call(
            Method::POST,
            &format!("/v1/registry/registries/{main_id}/test"),
            None,
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{tested}");
    assert_eq!(tested["ok"], true, "{tested}");
    assert_eq!(tested["capabilities"]["tag_listing"], true, "{tested}");

    // Names are unique per workspace, whatever the case.
    let (status, body) = create(
        &mut alice,
        json!({ "name": "MAIN", "provider": "fake", "flavour": "generic", "endpoint": "other.e2e.test" }),
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");

    // One default push registry: a second default takes it over.
    let (status, mirror) = create(
        &mut alice,
        json!({ "name": "Mirror", "provider": "fake", "flavour": "generic",
                "endpoint": "mirror.e2e.test", "default_push": true }),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{mirror}");
    let mirror_id = mirror["id"].as_str().unwrap().to_owned();
    assert_eq!(mirror["has_credential"], false);
    let listed = list(&mut alice).await;
    let rows = listed["registries"].as_array().unwrap();
    assert_eq!(rows[0]["id"], mirror_id.as_str(), "default first: {listed}");
    let main_row = rows.iter().find(|r| r["id"] == main_id.as_str()).unwrap();
    assert_eq!(main_row["default_push"], false, "{listed}");

    // Update: rename, clear the namespace, drop the credential.
    let (status, updated) = alice
        .call(
            Method::PATCH,
            &format!("/v1/registry/registries/{main_id}"),
            Some(json!({ "name": "Primary", "namespace": null, "credential": null })),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{updated}");
    assert_eq!(updated["name"], "Primary");
    assert_eq!(updated["namespace"], Value::Null);
    assert_eq!(updated["has_credential"], false);
    assert_eq!(updated["username"], Value::Null);
    let (sealed,): (Option<String>,) =
        sqlx::query_as("SELECT credential_sealed FROM p_registry.registries WHERE id = $1")
            .bind(&main_id)
            .fetch_one(app.inspect())
            .await
            .unwrap();
    assert_eq!(sealed, None);

    // Refused: a provider this installation lacks, the built-in kind, unknown fields.
    for (body, why) in [
        (
            json!({ "name": "X", "provider": "nope", "flavour": "generic", "endpoint": "x.e2e.test" }),
            "unknown provider",
        ),
        (
            json!({ "name": "X", "provider": "builtin", "flavour": "generic", "endpoint": "x.e2e.test" }),
            "built-in provider",
        ),
        (
            json!({ "name": "X", "provider": "fake", "flavour": "builtin", "endpoint": "x.e2e.test" }),
            "built-in flavour",
        ),
        (
            json!({ "name": "X", "provider": "fake", "flavour": "generic", "endpoint": "x.e2e.test", "token": "t" }),
            "unknown field",
        ),
    ] {
        let (status, body) = create(&mut alice, body).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{why}: {body}");
    }

    // Delete: gone from every surface.
    let (status, body) = alice
        .call(
            Method::DELETE,
            &format!("/v1/registry/registries/{mirror_id}"),
            None,
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let (status, _) = alice
        .call(
            Method::GET,
            &format!("/v1/registry/registries/{mirror_id}"),
            None,
        )
        .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert!(!ids(&list(&mut alice).await).contains(&mirror_id));

    // Events and audit rows name what changed, never the secret.
    let events: Vec<(String, Value)> =
        sqlx::query_as("SELECT event_type, data FROM one_outbox WHERE topic = $1 ORDER BY seq")
            .bind(format!("registry:{ws}"))
            .fetch_all(app.inspect())
            .await
            .unwrap();
    let kinds: Vec<&str> = events.iter().map(|(k, _)| k.as_str()).collect();
    assert_eq!(
        kinds,
        [
            "registry.created",
            // Main hands the default over to Mirror, then the rename.
            "registry.updated",
            "registry.created",
            "registry.updated",
            "registry.deleted"
        ],
        "{events:?}"
    );
    let audit: Vec<(String, Value)> = sqlx::query_as(
        "SELECT action, data FROM one_audit WHERE workspace_id = $1 AND action LIKE 'registry.%' ORDER BY at",
    )
    .bind(ws.to_string())
    .fetch_all(app.inspect())
    .await
    .unwrap();
    assert!(
        audit.iter().any(|(a, _)| a == "registry.create"),
        "{audit:?}"
    );
    assert!(
        audit.iter().any(|(a, _)| a == "registry.delete"),
        "{audit:?}"
    );
    for text in events
        .iter()
        .map(|(_, d)| d.to_string())
        .chain(audit.iter().map(|(_, d)| d.to_string()))
    {
        assert!(!text.contains(SECRET), "{text}");
    }
}

/// The sealed credential a registry keeps, if any.
#[cfg(all(feature = "plugin-assistant", feature = "plugin-model-fake"))]
async fn sealed(app: &App, id: &str) -> Option<String> {
    sqlx::query_scalar("SELECT credential_sealed FROM p_registry.registries WHERE id = $1")
        .bind(id)
        .fetch_one(app.inspect())
        .await
        .unwrap()
}

/// Spec 081: the assistant runs a call only as far as the schema it was offered allows.
/// `registry.update` is offered without `credential` (a login is given in the console, the API or
/// the CLI), and `null` there clears the login. A call that sends it anyway, as `null`, is refused,
/// names the input and leaves the login in place. Controls: an offered input sent as `null` still
/// does what it does (the namespace is cleared), and over REST the same body clears the login.
#[cfg(all(feature = "plugin-assistant", feature = "plugin-model-fake"))]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_assistant_cannot_clear_a_login_it_was_not_offered() {
    let Some(app) = app().await else { return };
    let (mut alice, _) = owner(&app, "reg-assist").await;
    let (status, made) = create(
        &mut alice,
        json!({
            "name": "Main",
            "provider": "fake",
            "flavour": "generic",
            "endpoint": "registry.e2e.test",
            "namespace": "acme",
            "credential": { "username": "robot", "password": SECRET }
        }),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{made}");
    let id = made["id"].as_str().unwrap().to_owned();
    let before = sealed(&app, &id).await.expect("a sealed credential");

    let shown = super::shown_schema(&app, &mut alice, "registry.update").await;
    assert!(
        shown.starts_with("offered: ") && !shown.contains("\"credential\""),
        "{shown}"
    );

    let convo = super::ask(
        &app,
        &mut alice,
        &format!(r#"call registry.update {{"registry":"{id}","credential":null}}"#),
    )
    .await;
    assert_eq!(convo["state"], "idle", "{convo}");
    let answered: String = sqlx::query_scalar(
        "SELECT content FROM p_assistant.messages
          WHERE conversation_id = $1 AND role = 'tool' ORDER BY created_at DESC LIMIT 1",
    )
    .bind(convo["id"].as_str().unwrap())
    .fetch_one(app.inspect())
    .await
    .unwrap();
    assert!(
        answered.starts_with("refused: ") && answered.contains("`/credential`"),
        "the answer names the input: {answered}"
    );
    assert_eq!(
        sealed(&app, &id).await.as_deref(),
        Some(before.as_str()),
        "the login stays: {answered}"
    );
    let (_, shown) = alice
        .call(Method::GET, &format!("/v1/registry/registries/{id}"), None)
        .await;
    assert_eq!(shown["has_credential"], true, "{shown}");
    assert_eq!(shown["username"], "robot", "{shown}");

    // Control: an input that is offered, sent as `null`, is passed on (it clears the namespace).
    let convo = super::ask(
        &app,
        &mut alice,
        &format!(r#"call registry.update {{"registry":"{id}","namespace":null}}"#),
    )
    .await;
    let (_, shown) = alice
        .call(Method::GET, &format!("/v1/registry/registries/{id}"), None)
        .await;
    assert_eq!(shown["namespace"], Value::Null, "{shown} {convo}");
    assert_eq!(shown["has_credential"], true, "{shown}");

    // Control: over REST the same body clears the login.
    let (status, updated) = alice
        .call(
            Method::PATCH,
            &format!("/v1/registry/registries/{id}"),
            Some(json!({ "credential": null })),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{updated}");
    assert_eq!(updated["has_credential"], false, "{updated}");
    assert_eq!(sealed(&app, &id).await, None);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_builtin_registry_is_shown_but_not_changed() {
    let Some(app) = app().await else { return };
    let (mut alice, _) = owner(&app, "reg-builtin").await;
    let id = format!("reg_e2e{}", ulid::Ulid::new().to_string().to_lowercase());
    sqlx::query(
        "INSERT INTO p_registry.registries (id, workspace_id, name, provider, flavour, endpoint)
         VALUES ($1, NULL, $2, 'builtin', 'builtin', 'registry.one.e2e.test')",
    )
    .bind(&id)
    .bind(format!("Built-in {id}"))
    .execute(app.inspect())
    .await
    .unwrap();

    let listed = list(&mut alice).await;
    let row = listed["registries"]
        .as_array()
        .unwrap()
        .iter()
        .find(|r| r["id"] == id.as_str())
        .cloned()
        .unwrap_or_else(|| panic!("the built-in registry is listed: {listed}"));
    assert_eq!(row["builtin"], true);
    let path = format!("/v1/registry/registries/{id}");
    let (status, _) = alice.call(Method::GET, &path, None).await;
    assert_eq!(status, StatusCode::OK);
    let (status, body) = alice
        .call(Method::PATCH, &path, Some(json!({ "name": "Mine now" })))
        .await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
    let (status, body) = alice.call(Method::DELETE, &path, None).await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{body}");

    sqlx::query("DELETE FROM p_registry.registries WHERE id = $1")
        .bind(&id)
        .execute(app.inspect())
        .await
        .unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn registries_follow_the_role_and_stay_in_their_workspace() {
    let Some(app) = app().await else { return };
    let (mut alice, _) = owner(&app, "reg-roles").await;
    let (status, reg) = create(
        &mut alice,
        json!({ "name": "Team", "provider": "fake", "flavour": "generic", "endpoint": "team.e2e.test",
                "credential": { "username": "u", "password": SECRET } }),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{reg}");
    let path = format!("/v1/registry/registries/{}", reg["id"].as_str().unwrap());

    // A viewer reads; a member reads; neither manages.
    for role in ["viewer", "member"] {
        let mut who = join(&app, &mut alice, &unique(&format!("reg-{role}")), role).await;
        let listed = list(&mut who).await;
        assert!(ids(&listed).contains(&reg["id"].as_str().unwrap().to_owned()));
        assert!(!listed.to_string().contains(SECRET));
        let (status, body) = create(
            &mut who,
            json!({ "name": "Mine", "provider": "fake", "flavour": "generic", "endpoint": "m.e2e.test" }),
        )
        .await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{role}: {body}");
        for (method, body) in [
            (Method::PATCH, Some(json!({ "name": "Taken" }))),
            (Method::DELETE, None),
        ] {
            let (status, out) = who.call(method.clone(), &path, body).await;
            assert_eq!(status, StatusCode::FORBIDDEN, "{role} {method}: {out}");
        }
        let (status, out) = who.call(Method::POST, &format!("{path}/test"), None).await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{role} test: {out}");
    }

    // Another workspace's owner sees nothing of it.
    let (mut mallory, _) = owner(&app, "reg-mallory").await;
    assert!(!ids(&list(&mut mallory).await).contains(&reg["id"].as_str().unwrap().to_owned()));
    for (method, body) in [
        (Method::GET, None),
        (Method::PATCH, Some(json!({ "name": "Stolen" }))),
        (Method::DELETE, None),
    ] {
        let (status, out) = mallory.call(method.clone(), &path, body).await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{method}: {out}");
    }
    let (status, out) = mallory
        .call(Method::POST, &format!("{path}/test"), None)
        .await;
    assert_eq!(status, StatusCode::NOT_FOUND, "test: {out}");
}

/// H05: a node's pull finds the registry of an image's host, in the resource's workspace only, with
/// the host written any way people write it.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_registry_is_found_by_its_host_in_its_workspace_only() {
    let Some(app) = app().await else { return };
    let (mut alice, ws) = owner(&app, "reg-host-a").await;
    let (_bob, other) = owner(&app, "reg-host-b").await;
    let (status, made) = create(
        &mut alice,
        json!({
            "name": "Pulls",
            "provider": "fake",
            "flavour": "generic",
            "endpoint": "https://pulls.e2e.test:5000/",
            "credential": { "username": "robot", "password": SECRET },
        }),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{made}");
    let readers = app
        .assembled
        .composition
        .host
        .resources()
        .get::<ever_one_image_registry_api::RegistryReaders>()
        .unwrap();
    let found = readers
        .open_by_host(ws, "PULLS.e2e.test:5000")
        .await
        .unwrap()
        .expect("found by its host");
    assert_eq!(found.endpoint(), "pulls.e2e.test:5000");
    assert!(
        readers
            .open_by_host(other, "pulls.e2e.test:5000")
            .await
            .unwrap()
            .is_none(),
        "another workspace's registry"
    );
    assert!(
        readers.open_by_host(ws, "ghcr.io").await.unwrap().is_none(),
        "no registry there: pulled as public"
    );

    // Whether there is one is answered from its row, without opening it. With a credential this
    // installation cannot open, opening it fails, and the answer stays.
    assert!(readers.has_host(ws, "PULLS.e2e.test:5000").await.unwrap());
    assert!(
        !readers
            .has_host(other, "pulls.e2e.test:5000")
            .await
            .unwrap(),
        "another workspace's registry"
    );
    assert!(!readers.has_host(ws, "none.e2e.test").await.unwrap());
    sqlx::query(
        "UPDATE p_registry.registries SET credential_sealed = 'not-a-sealed-value' WHERE id = $1",
    )
    .bind(made["id"].as_str().unwrap())
    .execute(app.inspect())
    .await
    .unwrap();
    assert!(
        readers
            .open_by_host(ws, "pulls.e2e.test:5000")
            .await
            .is_err(),
        "its credential cannot be opened"
    );
    assert!(
        readers.has_host(ws, "pulls.e2e.test:5000").await.unwrap(),
        "found without opening it"
    );
}

/// A key for the token server (PKCS#8 PEM) and its public JWK. `ring` cannot make RSA keys.
fn token_key() -> (String, Value) {
    use aws_lc_rs::encoding::AsDer as _;
    use base64::Engine as _;
    let pair = aws_lc_rs::rsa::KeyPair::generate(aws_lc_rs::rsa::KeySize::Rsa2048).unwrap();
    let der = pair.as_der().unwrap();
    let pem = format!(
        "-----BEGIN PRIVATE KEY-----\n{}\n-----END PRIVATE KEY-----\n",
        base64::engine::general_purpose::STANDARD.encode(der.as_ref())
    );
    let jwk = ever_one_crypto::RsaSigner::from_pem(&pem)
        .unwrap()
        .public_jwk();
    (pem, jwk)
}

/// A personal API key of `client`'s active workspace.
async fn api_key(client: &mut Client) -> String {
    let (status, issued) = client
        .call(
            Method::POST,
            "/v1/account/api-keys",
            Some(json!({ "name": "docker" })),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{issued}");
    issued["key"].as_str().unwrap().to_owned()
}

/// `Authorization: Basic` with `password` (what `docker login` sends).
fn basic(password: &str) -> String {
    use base64::Engine as _;
    format!(
        "Basic {}",
        base64::engine::general_purpose::STANDARD.encode(format!("docker:{password}"))
    )
}

/// The token server's answer for `query` with `authorization`, and the token's claims once its
/// signature is checked against `jwk`.
async fn token(
    app: &App,
    query: &str,
    authorization: &str,
    jwk: &Value,
) -> (StatusCode, Value, Value) {
    let (status, body) = app
        .client()
        .call_with(
            Method::GET,
            &format!("/v1/registry/token?{query}"),
            None,
            &[("authorization", authorization)],
        )
        .await;
    let Some(raw) = body["token"].as_str() else {
        return (status, body, Value::Null);
    };
    assert_eq!(body["access_token"], raw, "{body}");
    let jws = ever_one_crypto::jws::CompactJws::parse(raw).unwrap();
    assert!(
        jws.verified_by(std::slice::from_ref(jwk)),
        "signed with the token key"
    );
    assert_eq!(jws.kid(), jwk["kid"].as_str());
    (status, body, jws.claims)
}

/// The repositories and actions a token grants.
fn granted(claims: &Value) -> Vec<(String, Vec<String>)> {
    claims["access"]
        .as_array()
        .unwrap()
        .iter()
        .map(|a| {
            assert_eq!(a["type"], "repository");
            (
                a["name"].as_str().unwrap().to_owned(),
                a["actions"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .map(|x| x.as_str().unwrap().to_owned())
                    .collect(),
            )
        })
        .collect()
}

/// Decision 27, A-H11-11: the built-in registry's token server. A personal API key, as the `Basic`
/// password (`docker login`) or a `Bearer` credential, gets an RS256 token valid 5 minutes for its
/// own workspace's repositories: pull and push for an owner (`registry:push`), pull only for a
/// member (`registry:read`), never delete. Another workspace's repository, or one nested deeper, is
/// left out of the token. No key, a wrong key or a browser session alone is 401 with the `Basic`
/// challenge. Control: the same scopes asked by the other workspace's owner grant its own
/// repository.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_token_server_grants_a_keys_own_workspace_as_its_role_allows() {
    let (pem, jwk) = token_key();
    let Some(app) = app_with(
        URL,
        json!({ "registry-fake": { "enabled": true }, "registry": { "token_key": pem } }),
    )
    .await
    else {
        return;
    };
    let (mut alice, ws) = owner(&app, "tok-alice").await;
    super::switch_to(&mut alice, ws).await;
    let alice_key = api_key(&mut alice).await;
    // A member: `registry:read` and `keys:create` (a viewer cannot create a key).
    let mut member = join(&app, &mut alice, &unique("tok-member"), "member").await;
    super::switch_to(&mut member, ws).await;
    let member_key = api_key(&mut member).await;
    let (mut mallory, other) = owner(&app, "tok-mallory").await;
    super::switch_to(&mut mallory, other).await;
    let mallory_key = api_key(&mut mallory).await;

    let own = format!("{}/web", ws.to_string().to_lowercase());
    let theirs = format!("{}/web", other.to_string().to_lowercase());
    let query = format!(
        "service=registry.e2e.test&scope=repository:{own}:pull,push,delete&scope=repository:{theirs}:pull,push%20repository:{own}/deeper:pull"
    );

    // The owner: pull and push in its own repository, nothing elsewhere, never delete.
    let before = time::OffsetDateTime::now_utc().unix_timestamp();
    for authorization in [basic(&alice_key), format!("Bearer {alice_key}")] {
        let (status, body, claims) = token(&app, &query, &authorization, &jwk).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["expires_in"], 300, "{body}");
        assert_eq!(
            granted(&claims),
            [(own.clone(), vec!["pull".to_owned(), "push".to_owned()])],
            "{claims}"
        );
        assert_eq!(claims["aud"], "registry.e2e.test");
        let exp = claims["exp"].as_i64().unwrap();
        assert!((before + 300..=before + 310).contains(&exp), "{claims}");
    }

    // The member: pull only.
    let (status, body, claims) = token(&app, &query, &basic(&member_key), &jwk).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(granted(&claims), [(own.clone(), vec!["pull".to_owned()])]);

    // Control: the other workspace's owner gets its own repository from the same scopes.
    let (status, body, claims) = token(&app, &query, &basic(&mallory_key), &jwk).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(
        granted(&claims),
        [(theirs.clone(), vec!["pull".to_owned(), "push".to_owned()])]
    );

    // `docker login` asks with no scope: a token that grants nothing.
    let (status, body, claims) =
        token(&app, "service=registry.e2e.test", &basic(&alice_key), &jwk).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert!(granted(&claims).is_empty(), "{claims}");

    // No key, a wrong key, a browser session alone: 401 with the Basic challenge.
    let (status, headers, _) = app
        .client()
        .call_raw(Method::GET, &format!("/v1/registry/token?{query}"), None)
        .await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    assert!(
        headers
            .get("www-authenticate")
            .and_then(|v| v.to_str().ok())
            .is_some_and(|v| v.starts_with("Basic ")),
        "{headers:?}"
    );
    let (status, body, _) = token(&app, &query, &basic("one_not_a_key"), &jwk).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED, "{body}");
    let (status, body) = alice
        .call(Method::GET, &format!("/v1/registry/token?{query}"), None)
        .await;
    assert_eq!(
        status,
        StatusCode::UNAUTHORIZED,
        "a cookie never counts: {body}"
    );

    // A request without the registry's service name.
    let (status, body, _) = token(
        &app,
        &format!("scope=repository:{own}:pull"),
        &basic(&alice_key),
        &jwk,
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
}

/// With no token key configured, the token server says so (503) and issues nothing.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn without_a_key_the_token_server_issues_nothing() {
    let Some(app) = app().await else { return };
    let (mut alice, ws) = owner(&app, "tok-nokey").await;
    super::switch_to(&mut alice, ws).await;
    let key = api_key(&mut alice).await;
    let (status, body) = app
        .client()
        .call_with(
            Method::GET,
            "/v1/registry/token?service=registry.e2e.test",
            None,
            &[("authorization", basic(&key).as_str())],
        )
        .await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE, "{body}");
    assert!(body.get("token").is_none(), "{body}");
}

/// T8b2 (decision 27): the built-in registry is zot. The boot keeps its row (`reg_builtin`, no
/// workspace, provider `builtin`) at the configured host; `registry-zot` opens it, reaching zot at
/// its `url`, and its grants are tokens minted with the token server's key. Here a stand-in for zot
/// answers the connection test's tag listing with "unknown repository" and keeps the token it was
/// sent: signed with the key, the registry's host as its audience, pull on the probe repository
/// only, living as long as the test asked (a minute).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_built_in_registry_is_zot_and_its_grants_are_minted_with_the_token_key() {
    use std::sync::{Arc, Mutex};

    let (pem, jwk) = token_key();
    let seen: Arc<Mutex<Vec<String>>> = Arc::default();
    let kept = Arc::clone(&seen);
    let stand_in = axum::Router::new().fallback(move |headers: axum::http::HeaderMap| {
        let kept = Arc::clone(&kept);
        async move {
            if let Some(auth) = headers
                .get(axum::http::header::AUTHORIZATION)
                .and_then(|v| v.to_str().ok())
            {
                kept.lock().unwrap().push(auth.to_owned());
            }
            (
                StatusCode::NOT_FOUND,
                axum::Json(json!({ "errors": [{ "code": "NAME_UNKNOWN", "message": "repository name not known to registry" }] })),
            )
        }
    });
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let zot = listener.local_addr().unwrap();
    tokio::spawn(async move {
        let _ = axum::serve(listener, stand_in).await;
    });
    let host = format!(
        "zot-{}.e2e.test",
        ulid::Ulid::new().to_string().to_lowercase()
    );
    let Some(app) = app_with(
        URL,
        json!({
            "registry": { "token_key": pem, "builtin_host": host },
            "registry-zot": { "url": format!("http://{zot}") },
        }),
    )
    .await
    else {
        return;
    };
    let (mut alice, ws) = owner(&app, "zot-alice").await;
    super::switch_to(&mut alice, ws).await;

    let listed = list(&mut alice).await;
    let row = listed["registries"]
        .as_array()
        .unwrap()
        .iter()
        .find(|r| r["id"] == "reg_builtin")
        .cloned()
        .unwrap_or_else(|| panic!("the built-in registry is listed: {listed}"));
    assert_eq!(row["endpoint"], host.as_str(), "{row}");
    assert_eq!(row["builtin"], true);
    assert_eq!(row["provider"], "builtin");
    assert_eq!(row["flavour"], "builtin");

    let (status, tested) = alice
        .call(
            Method::POST,
            "/v1/registry/registries/reg_builtin/test",
            Some(json!({})),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{tested}");
    assert_eq!(tested["ok"], true, "{tested}");
    assert_eq!(tested["capabilities"]["referrers"], true, "{tested}");
    assert_eq!(tested["capabilities"]["delete"], true, "{tested}");

    let sent = seen.lock().unwrap().clone();
    let bearer = sent
        .iter()
        .find_map(|a| a.strip_prefix("Bearer "))
        .unwrap_or_else(|| panic!("zot was sent a bearer token: {sent:?}"));
    let jws = ever_one_crypto::jws::CompactJws::parse(bearer).unwrap();
    assert!(
        jws.verified_by(std::slice::from_ref(&jwk)),
        "signed with the token key"
    );
    assert_eq!(jws.claims["aud"], host.as_str());
    assert_eq!(jws.claims["iss"], "ever-one");
    assert_eq!(
        granted(&jws.claims),
        [(
            "ever-one-connection-test".to_owned(),
            vec!["pull".to_owned()]
        )]
    );
    let lives = jws.claims["exp"].as_i64().unwrap() - jws.claims["iat"].as_i64().unwrap();
    assert!(
        (89..=91).contains(&lives),
        "the minute asked (and the 30 s of skew): {lives}"
    );

    // The row belongs to this test's boot: leave the shared database without it.
    sqlx::query("UPDATE p_registry.registries SET deleted_at = now() WHERE id = 'reg_builtin'")
        .execute(app.inspect())
        .await
        .unwrap();
}

/// Decision 28: a workspace's own registry, provider `oci`. Here a stand-in registry on this
/// machine (the operator's `allow_private`) answers the connection test's tag listing with "unknown
/// repository" and keeps what it was sent: the row's own credential, as basic authentication. A
/// flavour a provider does not serve (`ecr` with the fake one) is refused when the row is added.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_external_registry_is_reached_with_its_own_credential() {
    use std::sync::{Arc, Mutex};

    let seen: Arc<Mutex<Vec<String>>> = Arc::default();
    let kept = Arc::clone(&seen);
    let stand_in = axum::Router::new().fallback(move |headers: axum::http::HeaderMap| {
        let kept = Arc::clone(&kept);
        async move {
            if let Some(auth) = headers
                .get(axum::http::header::AUTHORIZATION)
                .and_then(|v| v.to_str().ok())
            {
                kept.lock().unwrap().push(auth.to_owned());
            }
            (
                StatusCode::NOT_FOUND,
                axum::Json(json!({ "errors": [{ "code": "NAME_UNKNOWN", "message": "repository name not known to registry" }] })),
            )
        }
    });
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    tokio::spawn(async move {
        let _ = axum::serve(listener, stand_in).await;
    });
    let Some(app) = app_with(
        URL,
        json!({ "registry-oci": { "allow_private": true }, "registry-fake": { "enabled": true } }),
    )
    .await
    else {
        return;
    };
    let (mut alice, ws) = owner(&app, "oci-alice").await;
    super::switch_to(&mut alice, ws).await;

    let listed = list(&mut alice).await;
    assert!(
        listed["providers"]
            .as_array()
            .unwrap()
            .iter()
            .any(|p| p == "oci"),
        "{listed}"
    );
    let endpoint = format!("127.0.0.1:{}", address.port());
    let (status, refused) = create(
        &mut alice,
        json!({ "name": "ECR", "provider": "fake", "flavour": "ecr", "endpoint": "123456789012.dkr.ecr.eu-west-1.amazonaws.com",
                "credential": { "username": "AKIAEXAMPLE", "password": SECRET } }),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{refused}");
    assert!(
        refused.to_string().contains("does not serve `ecr`"),
        "{refused}"
    );
    let (status, row) = create(
        &mut alice,
        json!({ "name": "Own", "provider": "oci", "flavour": "generic", "endpoint": endpoint,
                "credential": { "username": "robot", "password": SECRET } }),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{row}");
    assert!(!row.to_string().contains(SECRET), "{row}");
    let id = row["id"].as_str().unwrap().to_owned();

    let (status, tested) = alice
        .call(
            Method::POST,
            &format!("/v1/registry/registries/{id}/test"),
            Some(json!({})),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{tested}");
    assert_eq!(tested["ok"], true, "{tested}");
    assert_eq!(tested["capabilities"]["referrers"], false, "{tested}");
    assert_eq!(tested["capabilities"]["delete"], true, "{tested}");
    assert!(!tested.to_string().contains(SECRET), "{tested}");

    let sent = seen.lock().unwrap().clone();
    let expected = {
        use base64::Engine as _;
        format!(
            "Basic {}",
            base64::engine::general_purpose::STANDARD.encode(format!("robot:{SECRET}"))
        )
    };
    assert!(
        sent.contains(&expected),
        "the registry was sent the row's credential: {} header(s)",
        sent.len()
    );
}
