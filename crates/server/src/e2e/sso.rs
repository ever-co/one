//! Workspace single sign-on end to end (rule R24, spec 011 §3). The apps are served on a loopback
//! port, so the server's public-only client reaches `oidc-fake` over HTTP as it would a real
//! identity provider; `dns-fake` answers the domain proofs.

use axum::body::Body;
use axum::http::{Method, Request, StatusCode, header};
use ever_one_crypto::Sealer;
use http_body_util::BodyExt as _;
use serde_json::{Value, json};
use tower::ServiceExt as _;

use super::{
    App, Capture, Client, E2E_SEAL_KEYS, apps_at_once, base_config, bearer_call, database,
    device_key, form_post, join, personal_key, slot, slots, unique,
};
use crate::app::assemble;
use crate::worker::Jobs;

/// An app served on a loopback port with `oidc-fake` on (and `extra` merged over the defaults),
/// with the base URL the issuer lives under.
async fn sso_app_with(extra: Value) -> Option<(App, String)> {
    sso_app_holding(extra, 1).await
}

/// [`sso_app_with`], holding every app slot, so that no other test's app runs meanwhile.
pub(super) async fn sso_app_alone(extra: Value) -> Option<(App, String)> {
    sso_app_holding(extra, apps_at_once()).await
}

/// [`sso_app_with`], holding `n` app slots.
async fn sso_app_holding(extra: Value, n: usize) -> Option<(App, String)> {
    let Some((database_url, db_roles)) = database().await else {
        eprintln!("DATABASE_URL not set; skipping (run `just db`)");
        return None;
    };
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://127.0.0.1:{}", listener.local_addr().unwrap().port());
    let mut plugins = json!({ "oidc-fake": { "enabled": true } });
    if let (Some(p), Some(e)) = (plugins.as_object_mut(), extra.as_object()) {
        for (k, v) in e {
            p.insert(k.clone(), v.clone());
        }
    }
    let config = base_config(database_url, db_roles, &base, &plugins);
    let slot = slots(n).await;
    let assembled = assemble(&config).await.expect("assemble");
    let jobs = Jobs::from_host(&assembled.composition.host);
    let router = assembled.router.clone();
    tokio::spawn(async move {
        let _ = axum::serve(listener, router).await;
    });
    let app = App::new(&config, assembled, jobs, slot);
    app.drain_consumers().await;
    Some((app, base))
}

pub(super) async fn sso_app() -> Option<(App, String)> {
    sso_app_with(json!({})).await
}

fn lower_ulid() -> String {
    ulid::Ulid::new().to_string().to_lowercase()
}

/// One tenant of the fake issuer: an identity provider of its own.
#[derive(Clone)]
pub(super) struct Idp {
    tenant: String,
    pub(super) issuer: String,
    pub(super) client_id: String,
    pub(super) secret: String,
}

impl Idp {
    pub(super) async fn new(app: &App, base: &str) -> Self {
        let tenant = lower_ulid();
        let idp = Self {
            issuer: format!("{base}/oidc-fake/{tenant}"),
            tenant,
            client_id: "ever-one".into(),
            secret: format!("s3cret-{}", lower_ulid()),
        };
        idp.post(
            app,
            "clients",
            json!({ "client_id": idp.client_id, "client_secret": idp.secret, "auth": "basic" }),
        )
        .await;
        idp
    }

    /// Programs the issuer (from a client without a session, so no CSRF applies).
    pub(super) async fn post(&self, app: &App, what: &str, body: Value) {
        let (status, answer) = app
            .client()
            .call(
                Method::POST,
                &format!("/oidc-fake/{}/{what}", self.tenant),
                Some(body),
            )
            .await;
        assert_eq!(status, StatusCode::NO_CONTENT, "{what}: {answer}");
    }

    /// The next sign-in at this issuer is `sub`, asserting `email`, verified.
    async fn next(&self, app: &App, sub: &str, email: &str) {
        self.post(
            app,
            "next",
            json!({ "sub": sub, "email": email, "email_verified": true, "name": "Ana Lima" }),
        )
        .await;
    }

    async fn knobs(&self, app: &App, knobs: Value) {
        self.post(app, "knobs", knobs).await;
    }
}

/// Puts a workspace on the Enterprise plan (single sign-on's gate).
pub(super) async fn enterprise(app: &App, workspace: &str) {
    sqlx::query(
        "INSERT INTO p_billing.accounts (workspace_id, plan, status, period_start, period_end)
         VALUES ($1, 'enterprise', 'active', now(), now() + interval '30 days')
         ON CONFLICT (workspace_id) DO UPDATE SET plan = 'enterprise', status = 'active'",
    )
    .bind(workspace)
    .execute(app.inspect())
    .await
    .unwrap();
}

/// An Enterprise team with a connected (still draft) identity provider.
struct Team {
    owner: Client,
    email: String,
    id: String,
    idp: Idp,
    config: String,
}

async fn new_team(app: &App, who: &str) -> (Client, String, String, String) {
    let email = unique(who);
    let mut owner = app.sign_in(&email).await;
    let (status, team) = owner
        .call(
            Method::POST,
            "/v1/teams",
            Some(json!({ "name": format!("{who} {}", lower_ulid()) })),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{team}");
    let (_, me) = owner.call(Method::GET, "/v1/auth/me", None).await;
    let account = me["account"]["id"].as_str().unwrap().to_owned();
    let id = team["id"].as_str().unwrap().to_owned();
    enterprise(app, &id).await;
    (owner, email, id, account)
}

async fn sso_team_on(app: &App, idp: &Idp, who: &str) -> Team {
    let (mut owner, email, id, _) = new_team(app, who).await;
    let config = connect(&mut owner, &id, idp).await;
    Team {
        owner,
        email,
        id,
        idp: idp.clone(),
        config,
    }
}

async fn sso_team(app: &App, base: &str, who: &str) -> Team {
    let idp = Idp::new(app, base).await;
    sso_team_on(app, &idp, who).await
}

fn config_body(idp: &Idp) -> Value {
    json!({
        "label": "Acme SSO",
        "issuer": idp.issuer,
        "client_id": idp.client_id,
        "client_secret": idp.secret,
    })
}

pub(super) async fn connect(owner: &mut Client, team: &str, idp: &Idp) -> String {
    let (status, body) = owner
        .call(
            Method::POST,
            &format!("/v1/sso-oidc/teams/{team}"),
            Some(config_body(idp)),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    assert!(
        body["redirect_uri"].as_str().unwrap().ends_with(&format!(
            "/v1/sso-oidc/callback/{}",
            body["id"].as_str().unwrap()
        )),
        "{body}"
    );
    body["id"].as_str().unwrap().to_owned()
}

async fn patch(owner: &mut Client, team: &str, changes: Value) -> Value {
    let (status, body) = owner
        .call(
            Method::PATCH,
            &format!("/v1/sso-oidc/teams/{team}"),
            Some(changes),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    body
}

async fn enforce(client: &mut Client, team: &str, on: bool) -> (StatusCode, Value) {
    client
        .call(
            Method::PUT,
            &format!("/v1/sso-oidc/teams/{team}/enforcement"),
            Some(json!({ "enforced": on })),
        )
        .await
}

/// The path and query of an absolute URL (the router answers both the issuer and the API).
fn path_of(url: &str) -> String {
    url.split_once("://").map_or_else(
        || url.to_owned(),
        |(_, rest)| {
            rest.find('/')
                .map_or_else(|| "/".to_owned(), |i| rest[i..].to_owned())
        },
    )
}

/// Start, then the issuer's authorize: the callback the issuer sends the browser to, or where
/// `start` sent it instead (a refusal before the issuer).
async fn to_callback(client: &mut Client, start: &str) -> String {
    let (status, to) = client.redirect(start).await;
    assert_eq!(status, StatusCode::FOUND, "start {start}: {to}");
    if !to.contains("/oidc-fake/") {
        return to;
    }
    let (status, back) = client.redirect(&path_of(&to)).await;
    assert_eq!(status, StatusCode::FOUND, "authorize: {back}");
    path_of(&back)
}

/// A whole round trip: where the browser lands.
async fn round_trip(client: &mut Client, start: &str) -> String {
    let callback = to_callback(client, start).await;
    if !callback.starts_with("/v1/sso-oidc/callback/") {
        return callback;
    }
    let (status, done) = client.redirect(&callback).await;
    assert_eq!(status, StatusCode::FOUND, "callback: {done}");
    done
}

fn refused(location: &str) -> bool {
    location.starts_with("/sign-in/sso?error=")
}

fn sign_in_at(config: &str) -> String {
    format!("/v1/sso-oidc/start?config={config}&redirect=%2Fprojects")
}

fn link_at(config: &str) -> String {
    format!("/v1/sso-oidc/start?config={config}&link=1&redirect=%2Fsettings%2Fsso")
}

/// The owner's "Test and connect": binds their account to `sub` and proves the method on their
/// session (which makes a draft config active).
async fn test_and_connect(app: &App, team: &mut Team, sub: &str) {
    team.idp.next(app, sub, &team.email).await;
    let at = round_trip(&mut team.owner, &link_at(&team.config)).await;
    assert_eq!(at, "/settings/sso");
}

/// A verified address domain of the team: `(name, id)`.
async fn verified_domain(owner: &mut Client, team: &str) -> (String, String) {
    let name = format!("sso-{}.com", lower_ulid());
    let (status, d) = owner
        .call(
            Method::POST,
            &format!("/v1/sso-oidc/teams/{team}/domains"),
            Some(json!({ "name": name })),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{d}");
    assert_eq!(d["status"], "pending");
    assert_eq!(d["record_name"], format!("_ever-sso.{name}"));
    assert!(d["created_at"].is_string(), "{d}");
    let id = d["id"].as_str().unwrap().to_owned();
    set_txt(
        owner,
        d["record_name"].as_str().unwrap(),
        &[d["record_value"].clone()],
    )
    .await;
    let (status, d) = owner
        .call(
            Method::POST,
            &format!("/v1/sso-oidc/teams/{team}/domains/{id}/verify"),
            None,
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{d}");
    assert_eq!(d["status"], "verified");
    (name, id)
}

async fn set_txt(client: &mut Client, name: &str, values: &[Value]) {
    let (status, body) = client
        .call(
            Method::PUT,
            "/v1/dns-fake/records",
            Some(json!({ "name": name, "type": "TXT", "values": values })),
        )
        .await;
    assert_eq!(status, StatusCode::NO_CONTENT, "{body}");
}

/// A team ready for sign-ins: active, a verified domain, JIT as `member`. Returns the domain.
async fn ready(app: &App, team: &mut Team) -> String {
    test_and_connect(app, team, &format!("owner-{}", lower_ulid())).await;
    let (domain, _) = verified_domain(&mut team.owner, &team.id).await;
    patch(&mut team.owner, &team.id, json!({ "jit_role": "member" })).await;
    domain
}

/// A new person signed in by single sign-on (JIT): their browser and account id.
async fn jit(app: &App, team: &Team, domain: &str, who: &str) -> (Client, String) {
    let email = format!("{who}-{}@{domain}", lower_ulid());
    team.idp
        .next(app, &format!("{who}-{}", lower_ulid()), &email)
        .await;
    let mut browser = app.client();
    let at = round_trip(&mut browser, &sign_in_at(&team.config)).await;
    assert_eq!(at, "/projects");
    let (status, me) = browser.call(Method::GET, "/v1/auth/me", None).await;
    assert_eq!(status, StatusCode::OK, "{me}");
    let account = me["account"]["id"].as_str().unwrap().to_owned();
    (browser, account)
}

fn is_sso_required(status: StatusCode, body: &Value) -> bool {
    status == StatusCode::FORBIDDEN
        && body["type"]
            .as_str()
            .unwrap_or_default()
            .ends_with("sso-required")
}

async fn personal_workspace(app: &App, account: &str) -> String {
    sqlx::query_scalar(
        "SELECT w.id FROM one_workspaces w
          WHERE w.owner_account_id = $1 AND w.personal AND w.deleted_at IS NULL",
    )
    .bind(account)
    .fetch_one(app.inspect())
    .await
    .unwrap()
}

async fn count(app: &App, sql: &str, bind: &str) -> i64 {
    sqlx::query_scalar(sqlx::AssertSqlSafe(sql.to_owned()))
        .bind(bind)
        .fetch_one(app.inspect())
        .await
        .unwrap()
}

// ── configuration ────────────────────────────────────────────────────────────

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn sso_requires_enterprise_a_team_and_sso_manage() {
    let Some((app, base)) = sso_app().await else {
        return;
    };
    let idp = Idp::new(&app, &base).await;
    let email = unique("gate");
    let mut owner = app.sign_in(&email).await;
    let (_, team) = owner
        .call(Method::POST, "/v1/teams", Some(json!({ "name": "Gate" })))
        .await;
    let team = team["id"].as_str().unwrap().to_owned();
    let path = format!("/v1/sso-oidc/teams/{team}");

    // Hobby: refused, and it says why.
    let (status, body) = owner
        .call(Method::POST, &path, Some(config_body(&idp)))
        .await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
    assert!(
        body["detail"]
            .as_str()
            .unwrap_or_default()
            .contains("Enterprise"),
        "{body}"
    );
    enterprise(&app, &team).await;

    // Members and viewers do not hold `sso-oidc:manage`.
    for role in ["member", "viewer"] {
        let mut person = join(&app, &mut owner, &unique(role), role).await;
        let (status, body) = person
            .call(Method::POST, &path, Some(config_body(&idp)))
            .await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{role}: {body}");
        let (status, _) = person.call(Method::GET, &path, None).await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{role} reads the config");
    }

    // A personal workspace, even on Enterprise.
    let (_, me) = owner.call(Method::GET, "/v1/auth/me", None).await;
    let personal = personal_workspace(&app, me["account"]["id"].as_str().unwrap()).await;
    enterprise(&app, &personal).await;
    let (status, body) = owner
        .call(
            Method::POST,
            &format!("/v1/sso-oidc/teams/{personal}"),
            Some(config_body(&idp)),
        )
        .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");

    // An API key never configures it.
    let key = personal_key(&mut owner, json!(["teams:read"])).await;
    let (status, _, body) =
        bearer_call(&app, Method::POST, &path, &key, Some(config_body(&idp))).await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{body}");

    // The owner, in the browser.
    let (status, body) = owner
        .call(Method::POST, &path, Some(config_body(&idp)))
        .await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    let (status, again) = owner
        .call(Method::POST, &path, Some(config_body(&idp)))
        .await;
    assert_eq!(status, StatusCode::CONFLICT, "one per team: {again}");

    // Deleting is never gated: back on Hobby, it still goes.
    sqlx::query("UPDATE p_billing.accounts SET plan = 'hobby' WHERE workspace_id = $1")
        .bind(&team)
        .execute(app.inspect())
        .await
        .unwrap();
    let (status, body) = owner.call(Method::DELETE, &path, None).await;
    assert_eq!(status, StatusCode::NO_CONTENT, "{body}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn sso_config_secrets_are_write_only_and_sealed() {
    let Some((app, base)) = sso_app().await else {
        return;
    };
    let mut t = sso_team(&app, &base, "sealed").await;
    let secret = t.idp.secret.clone();
    let (status, shown) = t
        .owner
        .call(Method::GET, &format!("/v1/sso-oidc/teams/{}", t.id), None)
        .await;
    assert_eq!(status, StatusCode::OK, "{shown}");
    assert_eq!(shown["config"]["has_secret"], true);
    assert_eq!(shown["config"]["status"], "draft");
    assert!(!shown.to_string().contains(&secret), "{shown}");

    // Rotating it answers without it too.
    let rotated = format!("s3cret-{}", lower_ulid());
    let view = patch(&mut t.owner, &t.id, json!({ "client_secret": rotated })).await;
    assert!(!view.to_string().contains(&rotated), "{view}");

    // No audit row and no event holds either value.
    let audit: Vec<String> =
        sqlx::query_scalar("SELECT data::text FROM one_audit WHERE workspace_id = $1")
            .bind(&t.id)
            .fetch_all(app.inspect())
            .await
            .unwrap();
    assert!(!audit.is_empty());
    let events: Vec<String> =
        sqlx::query_scalar("SELECT data::text FROM one_outbox WHERE topic = $1")
            .bind(format!("team:{}", t.id))
            .fetch_all(app.inspect())
            .await
            .unwrap();
    for row in audit.iter().chain(&events) {
        assert!(!row.contains(&secret) && !row.contains(&rotated), "{row}");
    }

    // The column holds the current one, sealed under the row's own AAD.
    let sealed: String =
        sqlx::query_scalar("SELECT client_secret_sealed FROM p_sso_oidc.configs WHERE id = $1")
            .bind(&t.config)
            .fetch_one(app.inspect())
            .await
            .unwrap();
    assert!(!sealed.contains(&rotated));
    let keys = Sealer::from_spec(E2E_SEAL_KEYS).unwrap();
    let aad = format!("sso-oidc:{}:{}", t.id, t.config);
    assert_eq!(keys.open_str(&sealed, &aad).unwrap(), rotated);
    assert!(keys.open_str(&sealed, "sso-oidc:other:row").is_err());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn sso_issuer_and_client_cannot_change_in_place() {
    let Some((app, base)) = sso_app().await else {
        return;
    };
    let mut t = sso_team(&app, &base, "inplace").await;
    let domain = ready(&app, &mut t).await;
    let (mut ana, _) = jit(&app, &t, &domain, "ana").await;
    let path = format!("/v1/sso-oidc/teams/{}", t.id);
    for change in [
        json!({ "issuer": format!("{base}/oidc-fake/elsewhere") }),
        json!({ "client_id": "another" }),
        json!({ "label": "Renamed", "client_id": "another" }),
    ] {
        let (status, body) = t.owner.call(Method::PATCH, &path, Some(change)).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    }
    let (_, shown) = t.owner.call(Method::GET, &path, None).await;
    assert_eq!(shown["config"]["label"], "Acme SSO", "nothing changed");
    assert_eq!(shown["config"]["issuer"], t.idp.issuer);

    // A new secret keeps the sessions it signed in.
    let rotated = format!("s3cret-{}", lower_ulid());
    patch(
        &mut t.owner,
        &t.id,
        json!({ "client_secret": rotated, "label": "Acme" }),
    )
    .await;
    let (status, me) = ana.call(Method::GET, "/v1/auth/me", None).await;
    assert_eq!(status, StatusCode::OK, "{me}");
    let (status, _) = ana
        .call(Method::GET, &format!("/v1/teams/{}", t.id), None)
        .await;
    assert_eq!(status, StatusCode::OK);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn discovery_refuses_impostor_issuers_redirects_and_oversized_answers() {
    super::with_a_longer_time(1_500, 20_000, discovery_with_a_timeout_of).await;
}

/// The test above, with an issuer given `timeout_ms` to answer.
async fn discovery_with_a_timeout_of(timeout_ms: u64) {
    let settings = json!({ "sso-oidc": { "timeout_ms": timeout_ms } });
    let Some((app, base)) = sso_app_with(settings).await else {
        return;
    };
    let (mut owner, _, team, _) = new_team(&app, "discovery").await;
    let path = format!("/v1/sso-oidc/teams/{team}");
    for knobs in [
        json!({ "issuer_override": "https://impostor.example" }),
        json!({ "discovery_redirect": true }),
        json!({ "oversize": true }),
        json!({ "delay_ms": timeout_ms * 2 }),
    ] {
        let idp = Idp::new(&app, &base).await;
        idp.knobs(&app, knobs.clone()).await;
        let (status, body) = owner
            .call(Method::POST, &path, Some(config_body(&idp)))
            .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{knobs}: {body}");
        // A coarse reason: never the document, never the issuer's own words.
        let detail = body["detail"].as_str().unwrap_or_default();
        assert!(!detail.is_empty() && detail.len() < 200, "{detail}");
        assert!(!detail.contains("impostor"), "{detail}");
    }
    // The same issuer, behaving: accepted.
    let idp = Idp::new(&app, &base).await;
    let (status, body) = owner
        .call(Method::POST, &path, Some(config_body(&idp)))
        .await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn discovery_refuses_private_addresses_off_loopback() {
    let Some((database_url, db_roles)) = database().await else {
        return;
    };
    // Off loopback: a seal key of its own (the public test key is refused there) and an address
    // rule, as `serve` insists. The fakes `base_config` switches on serve loopback installations
    // only, so this one switches them all off.
    let mut config = base_config(
        database_url,
        db_roles,
        "https://one.example.test",
        &json!({
            "mail": { "capture": false, "transport": "log" },
            "model-fake": { "enabled": false },
            "vcs-fake": { "enabled": false },
            "dns-fake": { "enabled": false },
            "backup-fake": { "enabled": false },
            "notify-fake": { "enabled": false },
            "deploy-fake": { "enabled": false },
            "payments-fake": { "enabled": false },
        }),
    );
    config.seal_keys = Some(ever_one_crypto::generate_key_spec("sso").unwrap());
    config.client_address =
        ever_one_http_api::ClientAddressRule::parse(None, Some("none")).unwrap();
    let slot = slot().await;
    let assembled = assemble(&config).await.expect("assemble");
    let jobs = Jobs::from_host(&assembled.composition.host);
    let app = App::new(&config, assembled, jobs, slot);
    // The owner is made directly: this app's mail would be sealed under its own key, which the
    // other test apps sharing the job queue cannot open.
    let mut conn = app.inspect().acquire().await.unwrap();
    let (account, _) =
        ever_one_auth::accounts::find_or_create_by_email(&mut conn, &unique("private"), None, None)
            .await
            .unwrap();
    let team = ever_one_tenancy::workspaces::create(&mut conn, account, "Private", false)
        .await
        .unwrap();
    let session = ever_one_auth::sessions::create(
        &mut conn,
        account,
        Some(team),
        ever_one_auth::sessions::Kind::account_wide("email"),
        None,
        None,
        time::OffsetDateTime::now_utc(),
    )
    .await
    .unwrap();
    drop(conn);
    let team = team.to_string();
    enterprise(&app, &team).await;
    let mut owner = app.client();
    owner.cookies.insert("one_session".into(), session.token);
    owner.cookies.insert("one_csrf".into(), session.csrf);
    for issuer in [
        "http://idp.example.test",
        "https://127.0.0.1/realms/acme",
        "https://10.0.0.8/realms/acme",
        "https://[::1]/realms/acme",
        "https://localhost/realms/acme",
    ] {
        let (status, body) = owner
            .call(
                Method::POST,
                &format!("/v1/sso-oidc/teams/{team}"),
                Some(json!({ "label": "Acme", "issuer": issuer, "client_id": "c", "client_secret": "s" })),
            )
            .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{issuer}: {body}");
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn domains_verify_by_txt_and_belong_to_one_team() {
    let Some((app, base)) = sso_app().await else {
        return;
    };
    let mut t = sso_team(&app, &base, "domains").await;
    let domain = ready(&app, &mut t).await;

    // A second team cannot verify the same name, even with its own record in place.
    let mut other = sso_team(&app, &base, "domains-other").await;
    let (status, d) = other
        .owner
        .call(
            Method::POST,
            &format!("/v1/sso-oidc/teams/{}/domains", other.id),
            Some(json!({ "name": domain.to_uppercase() })),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{d}");
    assert_eq!(d["name"], domain, "names are lower-cased");
    let theirs = d["id"].as_str().unwrap().to_owned();
    let (_, ours) = t
        .owner
        .call(
            Method::GET,
            &format!("/v1/sso-oidc/teams/{}/domains", t.id),
            None,
        )
        .await;
    let our_value = ours[0]["record_value"].clone();
    set_txt(
        &mut other.owner,
        &format!("_ever-sso.{domain}"),
        &[our_value.clone(), d["record_value"].clone()],
    )
    .await;
    let (status, body) = other
        .owner
        .call(
            Method::POST,
            &format!("/v1/sso-oidc/teams/{}/domains/{theirs}/verify", other.id),
            None,
        )
        .await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");

    // Public suffixes and the platform's own zones are refused.
    for name in [
        "com",
        "co.uk",
        "github.io",
        "acme.ever.sh",
        "acme.ever.app",
        "not a name",
    ] {
        let (status, body) = t
            .owner
            .call(
                Method::POST,
                &format!("/v1/sso-oidc/teams/{}/domains", t.id),
                Some(json!({ "name": name })),
            )
            .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{name}: {body}");
    }

    // JIT works while the name is verified...
    jit(&app, &t, &domain, "before").await;
    // ...and a removed record makes it `failed`, which stops JIT.
    set_txt(
        &mut t.owner,
        &format!("_ever-sso.{domain}"),
        &[json!("unrelated")],
    )
    .await;
    let (_, list) = t
        .owner
        .call(
            Method::GET,
            &format!("/v1/sso-oidc/teams/{}/domains", t.id),
            None,
        )
        .await;
    let id = list[0]["id"].as_str().unwrap().to_owned();
    let (status, d) = t
        .owner
        .call(
            Method::POST,
            &format!("/v1/sso-oidc/teams/{}/domains/{id}/verify", t.id),
            None,
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{d}");
    assert_eq!(d["status"], "failed");
    let email = format!("after-{}@{domain}", lower_ulid());
    t.idp.next(&app, &lower_ulid(), &email).await;
    let at = round_trip(&mut app.client(), &sign_in_at(&t.config)).await;
    assert!(refused(&at), "{at}");
    assert_eq!(
        count(
            &app,
            "SELECT count(*) FROM one_emails WHERE email = $1",
            &email
        )
        .await,
        0
    );
}

// ── sign-in ──────────────────────────────────────────────────────────────────

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn sso_oidc_signs_in_jit_members_of_verified_domains() {
    let Some((app, base)) = sso_app().await else {
        return;
    };
    let mut t = sso_team(&app, &base, "jit").await;
    let domain = ready(&app, &mut t).await;

    // Found by the address's verified domain, with a mixed-case address.
    let email = format!("Ana-{}@{}", lower_ulid(), domain.to_uppercase());
    t.idp.next(&app, "ana-sub", &email).await;
    let mut ana = app.client();
    let at = round_trip(
        &mut ana,
        &format!(
            "/v1/sso-oidc/start?email={}&redirect=%2Fprojects",
            email.replace('@', "%40")
        ),
    )
    .await;
    assert_eq!(at, "/projects");
    let (_, me) = ana.call(Method::GET, "/v1/auth/me", None).await;
    assert_eq!(me["session"]["method"], format!("sso:{}", t.config), "{me}");
    assert_eq!(me["session"]["scope_workspace_id"], t.id);
    assert_eq!(me["workspace"]["id"], t.id);
    assert_eq!(me["workspace"]["role"], "member");
    assert_eq!(me["workspaces"].as_array().unwrap().len(), 1, "{me}");
    assert_eq!(me["account"]["email"], email.to_lowercase());
    let account = me["account"]["id"].as_str().unwrap().to_owned();

    // An account, its personal workspace, the membership and the binding.
    personal_workspace(&app, &account).await;
    let role: String = sqlx::query_scalar(
        "SELECT role FROM one_memberships WHERE workspace_id = $1 AND account_id = $2",
    )
    .bind(&t.id)
    .bind(&account)
    .fetch_one(app.inspect())
    .await
    .unwrap();
    assert_eq!(role, "member");
    let via: String = sqlx::query_scalar(
        "SELECT via FROM p_sso_oidc.identities WHERE config_id = $1 AND subject = 'ana-sub'",
    )
    .bind(&t.config)
    .fetch_one(app.inspect())
    .await
    .unwrap();
    assert_eq!(via, "jit");
    let scope: Option<String> = sqlx::query_scalar(
        "SELECT scope_workspace_id FROM one_sessions
          WHERE account_id = $1 AND revoked_at IS NULL",
    )
    .bind(&account)
    .fetch_one(app.inspect())
    .await
    .unwrap();
    assert_eq!(scope.as_deref(), Some(t.id.as_str()));

    // The next sign-in is the same person (R1), by the team's slug or id as well.
    t.idp.next(&app, "ana-sub", &email).await;
    let mut again = app.client();
    let at = round_trip(
        &mut again,
        &format!("/v1/sso-oidc/start?team={}&redirect=%2F", t.id),
    )
    .await;
    assert_eq!(at, "/");
    let (_, me) = again.call(Method::GET, "/v1/auth/me", None).await;
    assert_eq!(me["account"]["id"], account);

    // JIT never gives owner or admin.
    for role in ["owner", "admin", "no-such-role"] {
        let (status, body) = t
            .owner
            .call(
                Method::PATCH,
                &format!("/v1/sso-oidc/teams/{}", t.id),
                Some(json!({ "jit_role": role })),
            )
            .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{role}: {body}");
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_idp_cannot_claim_an_existing_account_by_email() {
    let Some((app, base)) = sso_app().await else {
        return;
    };
    // The attacker's team: active, a verified domain, JIT on, trusting its IdP's claim.
    let mut t = sso_team(&app, &base, "attacker").await;
    let domain = ready(&app, &mut t).await;

    // Victims: one outside the attacker's domains (in a team of their own), one inside them.
    let outside = unique("victim");
    let (mut victim, _, victim_team, victim_account) = {
        let email = outside.clone();
        let mut client = app.sign_in(&email).await;
        let (_, team) = client
            .call(Method::POST, "/v1/teams", Some(json!({ "name": "Victim" })))
            .await;
        let (_, me) = client.call(Method::GET, "/v1/auth/me", None).await;
        (
            client,
            email,
            team["id"].as_str().unwrap().to_owned(),
            me["account"]["id"].as_str().unwrap().to_owned(),
        )
    };
    let inside = format!("bob-{}@{domain}", lower_ulid());
    let mut bob = app.sign_in(&inside).await;
    let (_, me) = bob.call(Method::GET, "/v1/auth/me", None).await;
    let bob_account = me["account"]["id"].as_str().unwrap().to_owned();

    let sessions = |account: String| {
        let app = &app;
        async move {
            count(
                app,
                "SELECT count(*) FROM one_sessions WHERE account_id = $1",
                &account,
            )
            .await
        }
    };
    let audit = |account: String| {
        let app = &app;
        async move {
            count(
                app,
                "SELECT count(*) FROM one_audit WHERE target = 'account:' || $1",
                &account,
            )
            .await
        }
    };
    let before = (
        sessions(victim_account.clone()).await,
        sessions(bob_account.clone()).await,
        audit(victim_account.clone()).await,
        audit(bob_account.clone()).await,
    );

    for (sub, email, owned) in [
        ("claim-outside", &outside, false),
        ("claim-inside", &inside, true),
    ] {
        t.idp.next(&app, sub, email).await;
        let mut attacker = app.client();
        let at = round_trip(&mut attacker, &sign_in_at(&t.config)).await;
        assert!(refused(&at), "{email}: {at}");
        assert!(!attacker.cookies.contains_key("one_session"));
        // R4: the address's owner is offered to sign in their usual way and connect.
        assert_eq!(
            at.ends_with(&format!("&connect={}", t.config)),
            owned,
            "{email}: {at}"
        );
        // With email trust widened to the domain as well.
        patch(&mut t.owner, &t.id, json!({ "email_trust": "domain" })).await;
    }
    for account in [&victim_account, &bob_account] {
        assert_eq!(
            count(
                &app,
                "SELECT count(*) FROM p_sso_oidc.identities WHERE account_id = $1",
                account
            )
            .await,
            0
        );
    }
    let after = (
        sessions(victim_account.clone()).await,
        sessions(bob_account.clone()).await,
        audit(victim_account.clone()).await,
        audit(bob_account.clone()).await,
    );
    assert_eq!(before, after);

    // The victim's team knows nothing of the attacker, and the victim's own session still works.
    let (status, _) = t
        .owner
        .call(Method::GET, &format!("/v1/teams/{victim_team}"), None)
        .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    let (status, _) = t
        .owner
        .call(
            Method::GET,
            &format!("/v1/teams/{victim_team}/members"),
            None,
        )
        .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    let (status, _) = victim.call(Method::GET, "/v1/auth/me", None).await;
    assert_eq!(status, StatusCode::OK);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_idp_cannot_create_accounts_outside_verified_domains() {
    let Some((app, base)) = sso_app().await else {
        return;
    };
    let mut t = sso_team(&app, &base, "outside").await;
    ready(&app, &mut t).await;
    let email = format!("eve@unverified-{}.com", lower_ulid());
    t.idp.next(&app, "eve-sub", &email).await;
    let at = round_trip(&mut app.client(), &sign_in_at(&t.config)).await;
    assert!(refused(&at), "{at}");
    assert_eq!(
        count(
            &app,
            "SELECT count(*) FROM one_emails WHERE email = $1",
            &email
        )
        .await,
        0,
        "no pre-made account"
    );
    // The address's owner later signs up by email and gets a clean account.
    let mut eve = app.sign_in(&email).await;
    let (_, me) = eve.call(Method::GET, "/v1/auth/me", None).await;
    let account = me["account"]["id"].as_str().unwrap().to_owned();
    assert_eq!(me["workspaces"].as_array().unwrap().len(), 1, "{me}");
    assert_eq!(
        count(
            &app,
            "SELECT count(*) FROM p_sso_oidc.identities WHERE account_id = $1",
            &account
        )
        .await,
        0
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn linking_needs_the_accounts_own_session() {
    let Some((app, base)) = sso_app().await else {
        return;
    };
    let mut t = sso_team(&app, &base, "linking").await;

    // Signed out: 401.
    let (status, _) = app.client().redirect(&link_at(&t.config)).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);

    let bob_email = unique("bob");
    let mut bob = join(&app, &mut t.owner, &bob_email, "member").await;

    // Only an admin tests a draft: a member's link would make it live (refused before the issuer).
    let (status, at) = bob.redirect(&link_at(&t.config)).await;
    assert_eq!(status, StatusCode::FOUND);
    assert_eq!(at, "/sign-in/sso?error=no-sso");
    let (_, shown) = t
        .owner
        .call(Method::GET, &format!("/v1/sso-oidc/teams/{}", t.id), None)
        .await;
    assert_eq!(shown["config"]["status"], "draft");

    // A link callback carried into another person's browser (with the flow cookie too).
    t.idp.next(&app, "owner-sub", &t.email).await;
    let callback = to_callback(&mut t.owner, &link_at(&t.config)).await;
    let flow = t.owner.cookies.get("one_flow").cloned().unwrap();
    bob.cookies.insert("one_flow".into(), flow);
    let (status, at) = bob.redirect(&callback).await;
    assert_eq!(status, StatusCode::FOUND);
    assert!(refused(&at), "{at}");

    // The owner links for real.
    test_and_connect(&app, &mut t, "owner-sub").await;
    // R2: Bob cannot take the owner's identity.
    t.idp.next(&app, "owner-sub", &bob_email).await;
    let at = round_trip(&mut bob, &link_at(&t.config)).await;
    assert!(refused(&at), "{at}");
    // R3: the owner cannot add a second identity at the same provider.
    t.idp.next(&app, "owner-second-sub", &t.email).await;
    let at = round_trip(&mut t.owner, &link_at(&t.config)).await;
    assert!(refused(&at), "{at}");
    assert_eq!(
        count(
            &app,
            "SELECT count(*) FROM p_sso_oidc.identities WHERE config_id = $1",
            &t.config
        )
        .await,
        1
    );
    // A non-member cannot link at all.
    let mut stranger = app.sign_in(&unique("stranger")).await;
    t.idp
        .next(&app, "stranger-sub", "stranger@example.com")
        .await;
    let at = round_trip(&mut stranger, &link_at(&t.config)).await;
    assert!(refused(&at), "{at}");
    // Linking mailed the owner.
    let (_, mail) = app
        .client()
        .call(
            Method::GET,
            &format!("/v1/mail/captured?to={}&limit=5", t.email),
            None,
        )
        .await;
    assert!(
        mail.as_array()
            .unwrap()
            .iter()
            .any(|m| m["tag"] == "sso-connected"),
        "{mail}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_sso_session_reaches_its_team_only() {
    let Some((app, base)) = sso_app().await else {
        return;
    };
    let mut t = sso_team(&app, &base, "scoped").await;
    let domain = ready(&app, &mut t).await;
    let (mut ana, account) = jit(&app, &t, &domain, "ana").await;
    let personal = personal_workspace(&app, &account).await;

    // Its team works; the personal workspace and other teams do not exist for it.
    let (status, _) = ana
        .call(Method::GET, &format!("/v1/teams/{}", t.id), None)
        .await;
    assert_eq!(status, StatusCode::OK);
    let (_, other_team, _, _) = new_team(&app, "elsewhere").await;
    for team in [&personal, &other_team] {
        let (status, body) = ana
            .call(Method::GET, &format!("/v1/teams/{team}"), None)
            .await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{team}: {body}");
    }
    let (_, me) = ana.call(Method::GET, "/v1/auth/me", None).await;
    assert_eq!(me["workspaces"].as_array().unwrap().len(), 1, "{me}");

    // What needs the full account.
    for (method, path, body) in [
        (Method::GET, "/v1/account/api-keys".to_owned(), None),
        (Method::GET, "/v1/vcs-github/repos".to_owned(), None),
        (
            Method::POST,
            "/v1/teams".to_owned(),
            Some(json!({ "name": "Escape" })),
        ),
        (
            Method::POST,
            "/v1/teams/switch".to_owned(),
            Some(json!({ "workspace_id": personal })),
        ),
        (Method::GET, "/v1/admin/accounts".to_owned(), None),
        (Method::GET, "/v1/sso-oidc/mine".to_owned(), None),
    ] {
        let (status, answer) = ana.call(method.clone(), &path, body).await;
        assert!(
            matches!(
                status,
                StatusCode::FORBIDDEN | StatusCode::BAD_REQUEST | StatusCode::NOT_FOUND
            ),
            "{method} {path}: {status} {answer}"
        );
    }
    // An invitation to another team cannot be accepted from it.
    let (mut inviter, _, _, _) = new_team(&app, "inviter").await;
    let ana_email = me["account"]["email"].as_str().unwrap().to_owned();
    let (status, body) = inviter
        .call(
            Method::POST,
            "/v1/teams/current/invitations",
            Some(json!({ "email": ana_email, "role": "member" })),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    let token = app
        .link_for(&ana_email, "/invite/")
        .await
        .rsplit('/')
        .next()
        .unwrap()
        .to_owned();
    let (status, body) = ana
        .call(
            Method::POST,
            &format!("/v1/teams/invitations/{token}/accept"),
            None,
        )
        .await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{body}");

    // CSRF applies to it: a write without the header is refused, with it signs out.
    ana.csrf = false;
    let (status, _) = ana.call(Method::POST, "/v1/auth/sign-out", None).await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    ana.csrf = true;
    let (status, body) = ana.call(Method::POST, "/v1/auth/sign-out", None).await;
    assert!(status.is_success(), "{status} {body}");
    let (status, _) = ana.call(Method::GET, "/v1/auth/me", None).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_step_up_admits_the_team_and_keeps_the_rest() {
    let Some((app, base)) = sso_app().await else {
        return;
    };
    let mut t = sso_team(&app, &base, "stepup").await;
    let bob_email = unique("bob");
    let mut bob = join(&app, &mut t.owner, &bob_email, "member").await;
    test_and_connect(&app, &mut t, "owner-sub").await;
    let (status, body) = enforce(&mut t.owner, &t.id, true).await;
    assert_eq!(status, StatusCode::NO_CONTENT, "{body}");

    // Bob's email session: the team asks for its sign-in; the rest of his account is his.
    let (status, body) = bob
        .call(Method::GET, &format!("/v1/teams/{}", t.id), None)
        .await;
    assert!(is_sso_required(status, &body), "{status} {body}");
    let (status, required) = bob
        .call(
            Method::GET,
            &format!("/v1/sso-oidc/required?team={}", t.id),
            None,
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{required}");
    assert_eq!(required["satisfied"], false);
    assert_eq!(required["kind"], "workspace");
    let (_, me) = bob.call(Method::GET, "/v1/auth/me", None).await;
    let bob_account = me["account"]["id"].as_str().unwrap().to_owned();
    let personal = personal_workspace(&app, &bob_account).await;
    let (status, _) = bob
        .call(Method::GET, &format!("/v1/teams/{personal}"), None)
        .await;
    assert_eq!(status, StatusCode::OK);

    // The step-up: a link flow adds a proof to his session.
    t.idp.next(&app, "bob-sub", &bob_email).await;
    let connect_url = required["connect_url"].as_str().unwrap().to_owned();
    let at = round_trip(&mut bob, &connect_url).await;
    assert_eq!(at, "/");
    for team in [&t.id, &personal] {
        let (status, body) = bob
            .call(Method::GET, &format!("/v1/teams/{team}"), None)
            .await;
        assert_eq!(status, StatusCode::OK, "{team}: {body}");
    }
    let (status, own) = bob
        .call(Method::POST, "/v1/teams", Some(json!({ "name": "Bob's" })))
        .await;
    assert_eq!(status, StatusCode::CREATED, "{own}");
    let (status, _) = bob
        .call(
            Method::GET,
            &format!("/v1/teams/{}", own["id"].as_str().unwrap()),
            None,
        )
        .await;
    assert_eq!(status, StatusCode::OK);
    let (_, required) = bob
        .call(
            Method::GET,
            &format!("/v1/sso-oidc/required?team={}", t.id),
            None,
        )
        .await;
    assert_eq!(required["satisfied"], true);

    // The proof lasts `session_hours`: past it, the team asks again.
    sqlx::query(
        "UPDATE one_session_proofs SET expires_at = now() - interval '1 minute'
          WHERE method = $1
            AND session_id IN (SELECT id FROM one_sessions WHERE account_id = $2)",
    )
    .bind(format!("sso:{}", t.config))
    .bind(&bob_account)
    .execute(app.inspect())
    .await
    .unwrap();
    let (status, body) = bob
        .call(Method::GET, &format!("/v1/teams/{}", t.id), None)
        .await;
    assert!(is_sso_required(status, &body), "{status} {body}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_same_subject_in_two_teams_is_two_people() {
    let Some((app, base)) = sso_app().await else {
        return;
    };
    let idp = Idp::new(&app, &base).await;
    let mut a = sso_team_on(&app, &idp, "two-a").await;
    let mut b = sso_team_on(&app, &idp, "two-b").await;
    let domain_a = ready(&app, &mut a).await;
    let domain_b = ready(&app, &mut b).await;

    idp.next(&app, "same-sub", &format!("ana@{domain_a}")).await;
    let mut in_a = app.client();
    assert_eq!(
        round_trip(&mut in_a, &sign_in_at(&a.config)).await,
        "/projects"
    );
    idp.next(&app, "same-sub", &format!("ana@{domain_b}")).await;
    let mut in_b = app.client();
    assert_eq!(
        round_trip(&mut in_b, &sign_in_at(&b.config)).await,
        "/projects"
    );

    let (_, me_a) = in_a.call(Method::GET, "/v1/auth/me", None).await;
    let (_, me_b) = in_b.call(Method::GET, "/v1/auth/me", None).await;
    assert_ne!(me_a["account"]["id"], me_b["account"]["id"]);
    let bindings: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM p_sso_oidc.identities WHERE subject = 'same-sub'
            AND config_id IN ($1, $2)",
    )
    .bind(&a.config)
    .bind(&b.config)
    .fetch_one(app.inspect())
    .await
    .unwrap();
    assert_eq!(bindings, 2);
    for (client, own, other) in [(&mut in_a, &a.id, &b.id), (&mut in_b, &b.id, &a.id)] {
        let (status, _) = client
            .call(Method::GET, &format!("/v1/teams/{own}"), None)
            .await;
        assert_eq!(status, StatusCode::OK);
        let (status, _) = client
            .call(Method::GET, &format!("/v1/teams/{other}"), None)
            .await;
        assert_eq!(status, StatusCode::NOT_FOUND);
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_callback_is_single_use_browser_bound_and_per_config() {
    let Some((app, base)) = sso_app().await else {
        return;
    };
    let mut a = sso_team(&app, &base, "callback-a").await;
    let domain = ready(&app, &mut a).await;
    let mut b = sso_team(&app, &base, "callback-b").await;
    ready(&app, &mut b).await;
    let next = |who: &str| format!("{who}-{}@{domain}", lower_ulid());

    // Replay: the same callback, flow cookie and all, a second time.
    a.idp.next(&app, &lower_ulid(), &next("replay")).await;
    let mut browser = app.client();
    let callback = to_callback(&mut browser, &sign_in_at(&a.config)).await;
    let flow = browser.cookies.get("one_flow").cloned().unwrap();
    let (_, at) = browser.redirect(&callback).await;
    assert_eq!(at, "/projects");
    let mut replay = app.client();
    replay.cookies.insert("one_flow".into(), flow);
    let (_, at) = replay.redirect(&callback).await;
    assert!(refused(&at), "replay: {at}");
    assert!(!replay.cookies.contains_key("one_session"));

    // No flow cookie: another browser.
    a.idp.next(&app, &lower_ulid(), &next("cookie")).await;
    let mut browser = app.client();
    let callback = to_callback(&mut browser, &sign_in_at(&a.config)).await;
    browser.cookies.remove("one_flow");
    let (_, at) = browser.redirect(&callback).await;
    assert!(refused(&at), "no cookie: {at}");

    // Config A's state at config B's callback.
    a.idp.next(&app, &lower_ulid(), &next("mixup")).await;
    let mut browser = app.client();
    let callback = to_callback(&mut browser, &sign_in_at(&a.config)).await;
    let crossed = callback.replace(&a.config, &b.config);
    assert_ne!(crossed, callback);
    let (_, at) = browser.redirect(&crossed).await;
    assert!(refused(&at), "mix-up: {at}");
    // ...and that spent it: the right callback no longer works either.
    let (_, at) = browser.redirect(&callback).await;
    assert!(refused(&at), "after mix-up: {at}");

    // An expired flow.
    a.idp.next(&app, &lower_ulid(), &next("expired")).await;
    let mut browser = app.client();
    let callback = to_callback(&mut browser, &sign_in_at(&a.config)).await;
    sqlx::query(
        "UPDATE p_sso_oidc.flows SET expires_at = now() - interval '1 minute'
          WHERE config_id = $1",
    )
    .bind(&a.config)
    .execute(app.inspect())
    .await
    .unwrap();
    let (_, at) = browser.redirect(&callback).await;
    assert!(refused(&at), "expired: {at}");

    // RFC 9207: a wrong `iss`, or none once the issuer advertises it.
    for iss in ["wrong", "missing"] {
        a.idp.next(&app, &lower_ulid(), &next(iss)).await;
        a.idp.knobs(&app, json!({ "iss_param": iss })).await;
        let mut browser = app.client();
        let at = round_trip(&mut browser, &sign_in_at(&a.config)).await;
        assert!(refused(&at), "iss {iss}: {at}");
        assert!(!browser.cookies.contains_key("one_session"));
    }
    a.idp.knobs(&app, json!({})).await;

    // The issuer's own error.
    let (status, at) = app
        .client()
        .redirect(&format!(
            "/v1/sso-oidc/callback/{}?error=access_denied&state=x",
            a.config
        ))
        .await;
    assert_eq!(status, StatusCode::FOUND);
    assert!(refused(&at), "{at}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn id_token_claims_are_checked() {
    let Some((app, base)) = sso_app().await else {
        return;
    };
    let mut t = sso_team(&app, &base, "claims").await;
    let domain = ready(&app, &mut t).await;
    for knobs in [
        json!({ "aud": "wrong" }),
        json!({ "aud": "multi_without_azp" }),
        json!({ "expired": true }),
        json!({ "nonce": "wrong" }),
        json!({ "nonce": "omit" }),
        json!({ "email": "userinfo", "userinfo_sub": "other" }),
    ] {
        t.idp
            .next(&app, &lower_ulid(), &format!("c-{}@{domain}", lower_ulid()))
            .await;
        t.idp.knobs(&app, knobs.clone()).await;
        let mut browser = app.client();
        let at = round_trip(&mut browser, &sign_in_at(&t.config)).await;
        assert!(refused(&at), "{knobs}: {at}");
        assert!(!browser.cookies.contains_key("one_session"), "{knobs}");
    }
    // The address from userinfo, when the token carries none and the subjects agree.
    t.idp.knobs(&app, json!({ "email": "userinfo" })).await;
    let email = format!("u-{}@{domain}", lower_ulid());
    t.idp.next(&app, &lower_ulid(), &email).await;
    let mut browser = app.client();
    assert_eq!(
        round_trip(&mut browser, &sign_in_at(&t.config)).await,
        "/projects"
    );
    let (_, me) = browser.call(Method::GET, "/v1/auth/me", None).await;
    assert_eq!(me["account"]["email"], email);
}

// ── enforcement ──────────────────────────────────────────────────────────────

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn enforcement_needs_a_working_sso_session_first() {
    let Some((app, base)) = sso_app().await else {
        return;
    };
    let mut t = sso_team(&app, &base, "enforce-first").await;
    let carol_email = unique("carol");
    let mut carol = join(&app, &mut t.owner, &carol_email, "admin").await;

    // A draft: nobody has signed in through it yet.
    let (status, body) = enforce(&mut t.owner, &t.id, true).await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    let overview = format!("/v1/sso-oidc/teams/{}", t.id);
    let (_, shown) = t.owner.call(Method::GET, &overview, None).await;
    assert_eq!(shown["session_satisfies"], false, "{shown}");

    test_and_connect(&app, &mut t, "owner-sub").await;
    let (_, shown) = t.owner.call(Method::GET, &overview, None).await;
    assert_eq!(shown["session_satisfies"], true, "{shown}");
    let (_, shown) = carol.call(Method::GET, &overview, None).await;
    assert_eq!(shown["session_satisfies"], false, "{shown}");
    // Carol's session has not signed in with it.
    let (status, body) = enforce(&mut carol, &t.id, true).await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    // A key never turns it on.
    let key = personal_key(&mut t.owner, json!(["teams:read"])).await;
    let (status, _, body) = bearer_call(
        &app,
        Method::PUT,
        &format!("/v1/sso-oidc/teams/{}/enforcement", t.id),
        &key,
        Some(json!({ "enforced": true })),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
    let (_, shown) = t
        .owner
        .call(Method::GET, &format!("/v1/sso-oidc/teams/{}", t.id), None)
        .await;
    assert_eq!(shown["enforced"], false);

    // The owner, proved: on, and the team says so.
    let (status, body) = enforce(&mut t.owner, &t.id, true).await;
    assert_eq!(status, StatusCode::NO_CONTENT, "{body}");
    let (_, shown) = t
        .owner
        .call(Method::GET, &format!("/v1/sso-oidc/teams/{}", t.id), None)
        .await;
    assert_eq!(shown["enforced"], true, "{shown}");
    assert_eq!(shown["config"]["status"], "active");
    let (_, me) = t.owner.call(Method::GET, "/v1/auth/me", None).await;
    assert_eq!(me["workspace"]["sso_provider"], format!("sso:{}", t.config));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn enforcement_refuses_other_sessions_and_older_keys() {
    let Some((app, base)) = sso_app().await else {
        return;
    };
    let mut t = sso_team(&app, &base, "enforced").await;
    let domain = ready(&app, &mut t).await;
    let mut bob = join(&app, &mut t.owner, &unique("bob"), "member").await;
    let older = personal_key(&mut t.owner, json!(["teams:read"])).await;
    let team = format!("/v1/teams/{}", t.id);
    let (status, _, _) = bearer_call(&app, Method::GET, &team, &older, None).await;
    assert_eq!(status, StatusCode::OK, "the key works before");

    let (status, body) = enforce(&mut t.owner, &t.id, true).await;
    assert_eq!(status, StatusCode::NO_CONTENT, "{body}");

    // An email session: the gate.
    let (status, body) = bob.call(Method::GET, &team, None).await;
    assert!(is_sso_required(status, &body), "{status} {body}");
    // A key from before: refused, and it says to issue a new one.
    let (status, _, body) = bearer_call(&app, Method::GET, &team, &older, None).await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
    // A key issued after the step-up (the owner's session holds the proof) works.
    let newer = personal_key(&mut t.owner, json!(["teams:read"])).await;
    let (status, _, body) = bearer_call(&app, Method::GET, &team, &newer, None).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    // Asked to never expire, it still ends within 30 days (spec 011 D9: until SCIM, that bounds
    // access).
    let (status, forever) = t
        .owner
        .call(
            Method::POST,
            "/v1/account/api-keys",
            Some(json!({ "name": "forever", "scopes": ["teams:read"] })),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{forever}");
    let capped: bool = sqlx::query_scalar(
        "SELECT expires_at IS NOT NULL AND expires_at <= now() + interval '30 days 1 minute'
           FROM one_api_keys WHERE id = $1",
    )
    .bind(forever["id"].as_str().unwrap())
    .fetch_one(app.inspect())
    .await
    .unwrap();
    assert!(capped, "{forever}");
    // A CLI key approved in a team-SSO session works, and lasts at most 30 days.
    let (mut ana, ana_account) = jit(&app, &t, &domain, "ana").await;
    let cli = device_key(&app, &mut ana, "project:read", None).await;
    let (status, _, body) = bearer_call(&app, Method::GET, "/v1/projects", &cli, None).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let short: bool = sqlx::query_scalar(
        "SELECT expires_at IS NOT NULL AND expires_at <= now() + interval '30 days 1 minute'
           FROM one_api_keys WHERE account_id = $1 ORDER BY created_at DESC LIMIT 1",
    )
    .bind(&ana_account)
    .fetch_one(app.inspect())
    .await
    .unwrap();
    assert!(
        short,
        "a key issued under a team's SSO expires within 30 days"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_owner_can_always_turn_enforcement_off() {
    let Some((app, base)) = sso_app().await else {
        return;
    };
    let mut t = sso_team(&app, &base, "lift").await;
    let carol_email = unique("carol");
    let mut carol = join(&app, &mut t.owner, &carol_email, "admin").await;
    test_and_connect(&app, &mut t, "owner-sub").await;
    let (status, body) = enforce(&mut t.owner, &t.id, true).await;
    assert_eq!(status, StatusCode::NO_CONTENT, "{body}");

    // An admin without the method cannot lift it.
    let (status, body) = enforce(&mut carol, &t.id, false).await;
    assert!(is_sso_required(status, &body), "{status} {body}");
    // Nor can anyone through the team's general setting: only the SSO page lifts it (and tells).
    let (status, body) = t
        .owner
        .call(
            Method::PUT,
            &format!("/v1/teams/{}/sso", t.id),
            Some(json!({ "provider": null })),
        )
        .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");

    // The owner, signed in again by email only (their IdP is down, say), can.
    let mut owner = app.sign_in(&t.email).await;
    let (status, body) = owner
        .call(Method::GET, &format!("/v1/sso-oidc/teams/{}", t.id), None)
        .await;
    assert!(is_sso_required(status, &body), "{status} {body}");
    let before = app.latest_mail(&carol_email).await;
    let (status, body) = enforce(&mut owner, &t.id, false).await;
    assert_eq!(status, StatusCode::NO_CONTENT, "{body}");
    let via: String = sqlx::query_scalar(
        "SELECT data->>'via' FROM one_audit
          WHERE workspace_id = $1 AND action = 'sso.enforcement_changed'
          ORDER BY at DESC LIMIT 1",
    )
    .bind(&t.id)
    .fetch_one(app.inspect())
    .await
    .unwrap();
    assert_eq!(via, "owner-without-sso");
    // Every admin hears about it.
    let mut told = Value::Null;
    for _ in 0..super::looks(50) {
        app.drain_jobs().await;
        let (_, mail) = app
            .client()
            .call(
                Method::GET,
                &format!("/v1/mail/captured?to={carol_email}&limit=1"),
                None,
            )
            .await;
        if mail[0]["id"].as_i64().unwrap_or(0) > before {
            told = mail[0].clone();
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }
    assert_eq!(told["tag"], "sso-lifted", "{told}");
    // Off: Carol's email session reaches the team again.
    let (status, _) = carol
        .call(Method::GET, &format!("/v1/teams/{}", t.id), None)
        .await;
    assert_eq!(status, StatusCode::OK);
}

// ── revocation ───────────────────────────────────────────────────────────────

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn removing_the_provider_revokes_its_sessions_proofs_and_keys() {
    let Some((app, base)) = sso_app().await else {
        return;
    };
    let cancel = tokio_util::sync::CancellationToken::new();
    let fanout = tokio::spawn(crate::fanout::run(
        app.assembled.state.pool.clone(),
        app.assembled.state.hub.clone(),
        app.assembled.projection.clone(),
        cancel.clone(),
    ));
    let mut t = sso_team(&app, &base, "revoke").await;
    let domain = ready(&app, &mut t).await;
    let (status, body) = enforce(&mut t.owner, &t.id, true).await;
    assert_eq!(status, StatusCode::NO_CONTENT, "{body}");
    let key = personal_key(&mut t.owner, json!(["teams:read"])).await;
    let (mut ana, _) = jit(&app, &t, &domain, "ana").await;

    // Ana's open event stream.
    let cookie = ana
        .cookies
        .iter()
        .map(|(k, v)| format!("{k}={v}"))
        .collect::<Vec<_>>()
        .join("; ");
    let response = app
        .assembled
        .router
        .clone()
        .oneshot(
            Request::builder()
                .uri(format!("/rt/sse?topics=team:{}", t.id))
                .header(header::COOKIE, cookie)
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let mut stream = response.into_body();
    super::until_read(&app, &format!("team:{}", t.id)).await;
    super::until_listening(&app).await;

    let (status, body) = t
        .owner
        .call(
            Method::DELETE,
            &format!("/v1/sso-oidc/teams/{}", t.id),
            None,
        )
        .await;
    assert_eq!(status, StatusCode::NO_CONTENT, "{body}");

    let deadline = tokio::time::Instant::now() + super::GIVE_UP;
    loop {
        match tokio::time::timeout_at(deadline, stream.frame()).await {
            Ok(Some(Ok(_))) => {}
            Ok(None | Some(Err(_))) => break,
            Err(tokio::time::error::Elapsed { .. }) => {
                panic!("the stream stayed open after the provider was removed")
            }
        }
    }
    let (status, _) = ana.call(Method::GET, "/v1/auth/me", None).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    let method = format!("sso:{}", t.config);
    assert_eq!(
        count(
            &app,
            "SELECT count(*) FROM one_session_proofs WHERE method = $1",
            &method
        )
        .await,
        0
    );
    let (status, _, body) = bearer_call(
        &app,
        Method::GET,
        &format!("/v1/teams/{}", t.id),
        &key,
        None,
    )
    .await;
    // Revoked: the key is no one (an anonymous caller is told to sign in).
    assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
    assert_eq!(body["detail"], "sign in required", "{body}");
    // The requirement went with it, and the owner's own session lives on.
    let (status, body) = t
        .owner
        .call(Method::GET, &format!("/v1/teams/{}", t.id), None)
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["sso_provider"], Value::Null, "{body}");
    cancel.cancel();
    let _ = fanout.await;

    // Unlinking one identity does the same for that account only.
    let mut u = sso_team(&app, &base, "unlink").await;
    let domain = ready(&app, &mut u).await;
    let (mut eve, eve_account) = jit(&app, &u, &domain, "eve").await;
    let (mut finn, _) = jit(&app, &u, &domain, "finn").await;
    // A CLI code Eve approved, not yet exchanged when she is unlinked.
    let (status, code) = form_post(
        &app,
        "/oauth/device/code",
        "client_id=ever-cli&scope=project%3Aread",
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{code}");
    let (status, body) = eve
        .call(
            Method::POST,
            "/v1/cli/device",
            Some(json!({ "code": code["user_code"], "approve": true })),
        )
        .await;
    assert_eq!(status, StatusCode::NO_CONTENT, "{body}");
    let (status, body) = u
        .owner
        .call(
            Method::DELETE,
            &format!("/v1/sso-oidc/teams/{}/identities/{eve_account}", u.id),
            None,
        )
        .await;
    assert_eq!(status, StatusCode::NO_CONTENT, "{body}");
    let (status, _) = eve.call(Method::GET, "/v1/auth/me", None).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    let (status, _) = finn.call(Method::GET, "/v1/auth/me", None).await;
    assert_eq!(status, StatusCode::OK);
    let (status, token) = form_post(
        &app,
        "/oauth/token",
        &format!(
            "grant_type=urn%3Aietf%3Aparams%3Aoauth%3Agrant-type%3Adevice_code&client_id=ever-cli&device_code={}",
            code["device_code"].as_str().unwrap()
        ),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{token}");
    assert_eq!(token["error"], "access_denied", "{token}");

    // A deleted team's provider signs no one in, and what it gave ends.
    let mut gone = sso_team(&app, &base, "deleted").await;
    let domain = ready(&app, &mut gone).await;
    let (mut gus, _) = jit(&app, &gone, &domain, "gus").await;
    let (status, body) = gone
        .owner
        .call(Method::DELETE, &format!("/v1/teams/{}", gone.id), None)
        .await;
    assert!(status.is_success(), "{status} {body}");
    app.drain_consumers().await;
    let (status, _) = gus.call(Method::GET, "/v1/auth/me", None).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    assert_eq!(
        count(
            &app,
            "SELECT count(*) FROM p_sso_oidc.configs WHERE workspace_id = $1",
            &gone.id
        )
        .await,
        0
    );
    gone.idp
        .next(&app, &lower_ulid(), &format!("new@{domain}"))
        .await;
    let at = round_trip(&mut app.client(), &sign_in_at(&gone.config)).await;
    assert_eq!(at, "/sign-in/sso?error=no-sso");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_removed_member_is_not_provisioned_again() {
    let Some((app, base)) = sso_app().await else {
        return;
    };
    let mut t = sso_team(&app, &base, "removed").await;
    let domain = ready(&app, &mut t).await;
    let email = format!("ana-{}@{domain}", lower_ulid());
    t.idp.next(&app, "ana-sub", &email).await;
    let mut ana = app.client();
    assert_eq!(
        round_trip(&mut ana, &sign_in_at(&t.config)).await,
        "/projects"
    );
    let (_, me) = ana.call(Method::GET, "/v1/auth/me", None).await;
    let account = me["account"]["id"].as_str().unwrap().to_owned();

    let (status, body) = t
        .owner
        .call(
            Method::DELETE,
            &format!("/v1/teams/{}/members/{account}", t.id),
            None,
        )
        .await;
    assert!(status.is_success(), "{status} {body}");
    app.drain_consumers().await;
    // The scoped session went with the membership.
    let (status, _) = ana.call(Method::GET, "/v1/auth/me", None).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    // A `member.joined` that arrives after the removal (two events of one team can arrive
    // inverted) does not undo it: the consumer reads the membership, not the event.
    app.consumer("sso-oidc.members")
        .handle(&ever_one_core::Event::new(
            ulid::Ulid::new(),
            0,
            format!("team:{}", t.id),
            "member.joined",
            time::OffsetDateTime::now_utc(),
            json!({ "account_id": account }),
        ))
        .await
        .unwrap();
    // R8: the IdP cannot bring them back.
    t.idp.next(&app, "ana-sub", &email).await;
    let at = round_trip(&mut app.client(), &sign_in_at(&t.config)).await;
    assert!(refused(&at), "{at}");
    assert_eq!(
        count(
            &app,
            "SELECT count(*) FROM one_memberships WHERE account_id = $1",
            &account
        )
        .await,
        1,
        "only the personal workspace"
    );

    // Re-invited, and accepted from the person's own account: single sign-on works again.
    let (status, body) = t
        .owner
        .call(
            Method::POST,
            &format!("/v1/teams/{}/invitations", t.id),
            Some(json!({ "email": email, "role": "member" })),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    let token = app
        .link_for(&email, "/invite/")
        .await
        .rsplit('/')
        .next()
        .unwrap()
        .to_owned();
    let mut own = app.sign_in(&email).await;
    let (status, body) = own
        .call(
            Method::POST,
            &format!("/v1/teams/invitations/{token}/accept"),
            None,
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    app.drain_consumers().await;
    t.idp.next(&app, "ana-sub", &email).await;
    let mut back = app.client();
    assert_eq!(
        round_trip(&mut back, &sign_in_at(&t.config)).await,
        "/projects"
    );
    let (_, me) = back.call(Method::GET, "/v1/auth/me", None).await;
    assert_eq!(me["account"]["id"], account);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn invitations_admit_sso_sign_ins_without_jit() {
    let Some((app, base)) = sso_app().await else {
        return;
    };
    let mut t = sso_team(&app, &base, "invited").await;
    test_and_connect(&app, &mut t, "owner-sub").await;
    let (domain, _) = verified_domain(&mut t.owner, &t.id).await;

    // JIT is off: an uninvited address in the domain is told to ask an admin.
    let stranger = format!("sam-{}@{domain}", lower_ulid());
    t.idp.next(&app, "sam-sub", &stranger).await;
    let at = round_trip(&mut app.client(), &sign_in_at(&t.config)).await;
    assert!(refused(&at), "{at}");

    // Invited, in the verified domain: an account, the invitation's role, a scoped session.
    let ivy = format!("ivy-{}@{domain}", lower_ulid());
    let unverified = format!("zed@unverified-{}.com", lower_ulid());
    for email in [&ivy, &unverified] {
        let (status, body) = t
            .owner
            .call(
                Method::POST,
                &format!("/v1/teams/{}/invitations", t.id),
                Some(json!({ "email": email, "role": "viewer" })),
            )
            .await;
        assert_eq!(status, StatusCode::CREATED, "{body}");
    }
    t.idp.next(&app, "ivy-sub", &ivy).await;
    let mut browser = app.client();
    assert_eq!(
        round_trip(&mut browser, &sign_in_at(&t.config)).await,
        "/projects"
    );
    let (_, me) = browser.call(Method::GET, "/v1/auth/me", None).await;
    assert_eq!(me["workspace"]["id"], t.id);
    assert_eq!(me["workspace"]["role"], "viewer");
    assert_eq!(me["session"]["scope_workspace_id"], t.id);
    let accepted: bool = sqlx::query_scalar(
        "SELECT accepted_at IS NOT NULL FROM one_invitations
          WHERE workspace_id = $1 AND email = $2 ORDER BY created_at DESC LIMIT 1",
    )
    .bind(&t.id)
    .bind(&ivy)
    .fetch_one(app.inspect())
    .await
    .unwrap();
    assert!(accepted);

    // Invited, but outside the verified domains: refused.
    t.idp.next(&app, "zed-sub", &unverified).await;
    let at = round_trip(&mut app.client(), &sign_in_at(&t.config)).await;
    assert!(refused(&at), "{at}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn sso_starts_and_lookups_are_rate_limited() {
    let Some((app, _)) = sso_app().await else {
        return;
    };
    // The limits count in fixed hourly windows (`ever_one_auth::rate::hit`): a burst that straddles
    // the hour starts counting again, so the counts below begin clear of the boundary.
    let into_the_hour = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs() % 3600);
    if into_the_hour > 3600 - 120 {
        tokio::time::sleep(std::time::Duration::from_secs(3601 - into_the_hour)).await;
    }
    let mut browser = app.client();
    // Lookups by address: 30 an hour from one network.
    for _ in 0..30 {
        let (status, _) = browser
            .redirect("/v1/sso-oidc/start?email=nobody%40nowhere.example")
            .await;
        assert_eq!(status, StatusCode::FOUND);
    }
    let (status, _) = browser
        .redirect("/v1/sso-oidc/start?email=nobody%40nowhere.example")
        .await;
    assert_eq!(status, StatusCode::TOO_MANY_REQUESTS);
    // Starts: 60 an hour (the lookups above counted too).
    let mut limited = false;
    for _ in 0..40 {
        let (status, _) = browser.redirect("/v1/sso-oidc/start?config=nope").await;
        if status == StatusCode::TOO_MANY_REQUESTS {
            limited = true;
            break;
        }
        assert_eq!(status, StatusCode::FOUND);
    }
    assert!(limited, "starts are limited");
}

/// The issuer's discovery answers what `oidc::metadata_from` accepts, through the real router.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_fake_issuer_answers_discovery_through_the_router() {
    let Some((app, base)) = sso_app().await else {
        return;
    };
    let idp = Idp::new(&app, &base).await;
    let response = app
        .assembled
        .router
        .clone()
        .oneshot(
            Request::builder()
                .uri(format!(
                    "/oidc-fake/{}/.well-known/openid-configuration",
                    idp.tenant
                ))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let bytes = response.into_body().collect().await.unwrap().to_bytes();
    let doc: Value = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(doc["issuer"], idp.issuer);
}

/// Login CSRF and forced linking: another site cannot start a round trip in this browser.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_round_trip_starts_only_from_ever_one() {
    let Some((app, base)) = sso_app().await else {
        return;
    };
    let mut t = sso_team(&app, &base, "cross-site").await;
    ready(&app, &mut t).await;
    let started = |site: &'static str, path: String| {
        let app = &app;
        async move {
            let response = app
                .assembled
                .router
                .clone()
                .oneshot(
                    Request::builder()
                        .uri(path)
                        .header("sec-fetch-site", site)
                        .header(
                            "cf-connecting-ip",
                            format!("10.252.{}.{}", super::rand_octet(), super::rand_octet()),
                        )
                        .body(Body::empty())
                        .unwrap(),
                )
                .await
                .unwrap();
            (
                response.status(),
                response
                    .headers()
                    .get(header::LOCATION)
                    .and_then(|v| v.to_str().ok())
                    .unwrap_or_default()
                    .to_owned(),
            )
        }
    };
    for site in ["cross-site", "same-site"] {
        for path in [sign_in_at(&t.config), link_at(&t.config)] {
            let (status, at) = started(site, path.clone()).await;
            assert_eq!(status, StatusCode::FOUND, "{site} {path}");
            assert_eq!(at, "/sign-in/sso?error=cross-site", "{site} {path}");
        }
    }
    // From Ever One itself, or typed in: on to the provider.
    for site in ["same-origin", "none"] {
        let (status, at) = started(site, sign_in_at(&t.config)).await;
        assert_eq!(status, StatusCode::FOUND);
        assert!(at.contains("/oidc-fake/"), "{site}: {at}");
    }
}

/// Spec 011 T-b: a team's SSO session never reaches the person's own Git token, through a CLI key
/// it approves or a console it starts.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_sso_session_never_reaches_the_persons_git_token() {
    let Some((app, base)) = sso_app().await else {
        return;
    };
    let capture = Capture::install(&app);
    let mut t = sso_team(&app, &base, "git").await;
    let domain = ready(&app, &mut t).await;
    let (mut ana, ana_account) = jit(&app, &t, &domain, "ana").await;

    // A CLI approval cannot grant `github:token` from it, asked for explicitly or not.
    let (status, code) = form_post(
        &app,
        "/oauth/device/code",
        "client_id=ever-cli&scope=project%3Aread+github%3Atoken",
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{code}");
    let (status, body) = ana
        .call(
            Method::POST,
            "/v1/cli/device",
            Some(json!({ "code": code["user_code"], "approve": true,
                         "scopes": ["project:read", "github:token"] })),
        )
        .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    let key = device_key(&app, &mut ana, "project:read github:token", None).await;
    let (scopes, team_sso): (Vec<String>, bool) = sqlx::query_as(
        "SELECT scopes, team_sso FROM one_api_keys WHERE account_id = $1
          ORDER BY created_at DESC LIMIT 1",
    )
    .bind(&ana_account)
    .fetch_one(app.inspect())
    .await
    .unwrap();
    assert!(!scopes.iter().any(|s| s == "ever-auth:use"), "{scopes:?}");
    // The key remembers where it was approved: work it starts is scoped too.
    assert!(team_sso);
    // A key the owner approves from a full sign-in is not.
    let owner_key = device_key(&app, &mut t.owner, "project:read", None).await;
    let owner_team_sso: bool = sqlx::query_scalar(
        "SELECT team_sso FROM one_api_keys WHERE account_id =
            (SELECT account_id FROM one_emails WHERE email = $1)
          ORDER BY created_at DESC LIMIT 1",
    )
    .bind(&t.email)
    .fetch_one(app.inspect())
    .await
    .unwrap();
    assert!(!owner_team_sso, "{owner_key}");
    let (status, _, body) =
        bearer_call(&app, Method::POST, "/v1/ever-auth/github-token", &key, None).await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{body}");

    // A console it starts: no token in the clone URL, and its program's identity gets none.
    let name = format!("git-{}", &lower_ulid()[20..]);
    let (status, project) = t
        .owner
        .call(
            Method::POST,
            "/v1/projects",
            Some(json!({ "name": name, "provider": "fake" })),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{project}");
    let (status, session) = ana
        .call(
            Method::POST,
            "/v1/console/sessions",
            Some(json!({ "project": name })),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{session}");
    let env = capture.env_of(session["id"].as_str().unwrap());
    assert!(
        !env.get("ONE_RUNNER_CLONE_URL")
            .is_some_and(|u| u.contains('@')),
        "{env:?}"
    );
    let identity = env["EVER_AUTH_TOKEN"].clone();
    let (status, _, body) = bearer_call(
        &app,
        Method::POST,
        "/v1/ever-auth/github-token",
        &identity,
        Some(json!({})),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
    assert!(
        body["detail"]
            .as_str()
            .unwrap_or_default()
            .contains("single sign-on"),
        "{body}"
    );
}

/// Spec 011 T-b, for tasks: work started from a team's SSO session (a deploy's build, a plugin
/// change) runs without the person's own Git token, even where tasks may ask for one.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn work_started_from_an_sso_session_gets_no_git_token() {
    use ever_one_runner_api::{TaskSpec, Tasks};

    let Some((app, base)) = sso_app_with(
        json!({ "ever-auth": { "github_provider": "fake", "task_github_token": true } }),
    )
    .await
    else {
        return;
    };
    let capture = Capture::install(&app);
    let mut t = sso_team(&app, &base, "tasks").await;
    let domain = ready(&app, &mut t).await;
    let (_ana, ana_account) = jit(&app, &t, &domain, "ana").await;
    let name = format!("tasks-{}", &lower_ulid()[20..]);
    let (status, project) = t
        .owner
        .call(
            Method::POST,
            "/v1/projects",
            Some(json!({ "name": name, "provider": "fake" })),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{project}");
    let tasks = app
        .assembled
        .composition
        .host
        .resources()
        .get::<Tasks>()
        .unwrap();
    let start = |scoped: bool| TaskSpec {
        purpose: "plugins".into(),
        workspace: t.id.parse().unwrap(),
        project_id: Some(project["id"].as_str().unwrap().to_owned()),
        actor: Some(ana_account.parse().unwrap()),
        started_by_actor: true,
        scoped,
        command: "0 plugin list".into(),
        ..TaskSpec::default()
    };
    let token_of = |task: &str| capture.env_of(task)["EVER_AUTH_TOKEN"].clone();
    let scoped = tasks.start(start(true)).await.unwrap();
    let (status, _, body) = bearer_call(
        &app,
        Method::POST,
        "/v1/ever-auth/github-token",
        &token_of(&scoped.id),
        Some(json!({})),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
    assert!(
        body["detail"]
            .as_str()
            .unwrap_or_default()
            .contains("single sign-on"),
        "{body}"
    );
    // The same work from the person's full sign-in is not refused for that reason.
    let full = tasks.start(start(false)).await.unwrap();
    let (_, _, body) = bearer_call(
        &app,
        Method::POST,
        "/v1/ever-auth/github-token",
        &token_of(&full.id),
        Some(json!({})),
    )
    .await;
    assert!(
        !body["detail"]
            .as_str()
            .unwrap_or_default()
            .contains("single sign-on"),
        "{body}"
    );
}

/// Signs `sub` in at the team's identity provider with these extra ID token claims; the account.
async fn sign_in_with_claims(
    app: &App,
    team: &Team,
    sub: &str,
    email: &str,
    claims: Value,
) -> String {
    team.idp
        .post(
            app,
            "next",
            json!({ "sub": sub, "email": email, "email_verified": true, "claims": claims }),
        )
        .await;
    let mut browser = app.client();
    let at = round_trip(&mut browser, &sign_in_at(&team.config)).await;
    assert_eq!(at, "/projects");
    let (status, me) = browser.call(Method::GET, "/v1/auth/me", None).await;
    assert_eq!(status, StatusCode::OK, "{me}");
    me["account"]["id"].as_str().unwrap().to_owned()
}

/// The team groups an account is in, as `(group name, source)`.
async fn group_places(app: &App, account: &str) -> Vec<(String, String)> {
    sqlx::query_as(
        "SELECT g.name, m.source FROM one_group_members m JOIN one_groups g ON g.id = m.group_id
          WHERE m.account_id = $1 ORDER BY g.name, m.source",
    )
    .bind(account)
    .fetch_all(app.inspect())
    .await
    .unwrap()
}

fn places(expected: &[(&str, &str)]) -> Vec<(String, String)> {
    expected
        .iter()
        .map(|(g, s)| ((*g).to_owned(), (*s).to_owned()))
        .collect()
}

/// A-H23-9 (spec 044 / H23 decision 8): each SSO sign-in replaces the member's `sso` group places
/// by the groups whose `sso_group` the token's groups claim names, and leaves `manual` places
/// alone; the claim's name is the team's to set, and none turns the sync off.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn sso_group_claims_set_sso_places_at_each_sign_in() {
    let Some((app, base)) = sso_app().await else {
        return;
    };
    let mut t = sso_team(&app, &base, "groups").await;
    let domain = ready(&app, &mut t).await;
    let groups = format!("/v1/teams/{}/groups", t.id);
    for (name, sso) in [
        ("payments", Some("eng-payments")),
        ("ops", Some("eng-ops")),
        ("leads", None),
    ] {
        let (status, g) = t
            .owner
            .call(
                Method::POST,
                &groups,
                Some(json!({ "name": name, "sso_group": sso })),
            )
            .await;
        assert_eq!(status, StatusCode::CREATED, "{g}");
    }
    let sub = format!("ana-{}", lower_ulid());
    let email = format!("ana-{}@{domain}", lower_ulid());

    // Made by JIT, Ana joins payments by the claim; an unmapped value does nothing.
    let ana = sign_in_with_claims(
        &app,
        &t,
        &sub,
        &email,
        json!({ "groups": ["eng-payments", "unmapped"] }),
    )
    .await;
    assert_eq!(
        group_places(&app, &ana).await,
        places(&[("payments", "sso")])
    );
    for group in ["leads", "ops"] {
        let (status, body) = t
            .owner
            .call(
                Method::POST,
                &format!("{groups}/{group}/members"),
                Some(json!({ "account": ana })),
            )
            .await;
        assert_eq!(status, StatusCode::OK, "{body}");
    }

    // The identity provider moves her from payments to ops: the sso places follow, the manual
    // ones stay.
    let again = sign_in_with_claims(&app, &t, &sub, &email, json!({ "groups": ["eng-ops"] })).await;
    assert_eq!(again, ana);
    assert_eq!(
        group_places(&app, &ana).await,
        places(&[("leads", "manual"), ("ops", "manual"), ("ops", "sso")])
    );

    // A token without the claim leaves no sso place.
    sign_in_with_claims(&app, &t, &sub, &email, json!({})).await;
    assert_eq!(
        group_places(&app, &ana).await,
        places(&[("leads", "manual"), ("ops", "manual")])
    );

    // Another claim name, as one string.
    let config = patch(&mut t.owner, &t.id, json!({ "groups_claim": "roles" })).await;
    assert_eq!(config["groups_claim"], "roles", "{config}");
    sign_in_with_claims(
        &app,
        &t,
        &sub,
        &email,
        json!({ "roles": "eng-payments", "groups": ["eng-ops"] }),
    )
    .await;
    assert_eq!(
        group_places(&app, &ana).await,
        places(&[("leads", "manual"), ("ops", "manual"), ("payments", "sso")])
    );

    // No claim: sign-ins leave the places alone. A claim name with a space is refused.
    let config = patch(&mut t.owner, &t.id, json!({ "groups_claim": null })).await;
    assert!(config["groups_claim"].is_null(), "{config}");
    sign_in_with_claims(&app, &t, &sub, &email, json!({ "roles": [] })).await;
    assert_eq!(
        group_places(&app, &ana).await,
        places(&[("leads", "manual"), ("ops", "manual"), ("payments", "sso")])
    );
    let (status, body) = t
        .owner
        .call(
            Method::PATCH,
            &format!("/v1/sso-oidc/teams/{}", t.id),
            Some(json!({ "groups_claim": "my groups" })),
        )
        .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");

    // Each sso change is audited as the platform's, with its source.
    let rows: Vec<(String, i64)> = sqlx::query_as(
        "SELECT action, count(*) FROM one_audit
          WHERE workspace_id = $1 AND data->>'source' = 'sso' GROUP BY action ORDER BY action",
    )
    .bind(&t.id)
    .fetch_all(app.inspect())
    .await
    .unwrap();
    assert_eq!(
        rows,
        vec![
            ("access.group_member_added".to_owned(), 3),
            ("access.group_member_removed".to_owned(), 2),
        ]
    );
}
