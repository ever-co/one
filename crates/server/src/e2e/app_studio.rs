//! App Studio through the assembled router and its real workspace roles.
use super::{
    Client, Method, StatusCode as Code, Value, app, app_with, full_key, join, json, keyed,
    team_owner, unique,
};
use ever_one_starters::{SETUP, Template, build_prompt, fingerprint, render};
use ulid::Ulid;

async fn action(client: &mut Client, op: &str, input: &Value, expected: Code) -> Value {
    let (status, out) = client
        .call(
            Method::POST,
            &format!("/v1/actions/app-studio.{op}"),
            Some(json!({"input":input})),
        )
        .await;
    assert_eq!(status, expected, "{op}: {out}");
    out
}

async fn read(client: &mut Client, path: &str, expected: Code) -> Value {
    let (status, out) = client
        .call(Method::GET, &format!("/v1/app-studio/{path}"), None)
        .await;
    assert_eq!(status, expected, "{path}: {out}");
    out
}

fn new(ws: &str, name: &str) -> Value {
    let template = Template::Static;
    json!({"workspace_id":ws,"request_key":Ulid::new().to_string(),"kind":"template",
        "name":name,"template_id":template.id(),"digest":fingerprint(&render(template,name,false).unwrap())})
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn workspace_prompts_and_private_template_previews_are_the_offline_bytes() {
    let Some(app) = app().await else { return };
    let mut client = app.sign_in(&unique("studio-prompts")).await;
    let settings = read(&mut client, "settings", Code::OK).await;
    assert_eq!(settings["kinds"], json!(["template"]));
    assert_eq!(settings["person_limit"], 20);
    assert_eq!(settings["workspace_limit"], 200);
    assert_eq!(settings["prompt"], false);
    assert_eq!(
        settings,
        action(&mut client, "settings.get", &json!({}), Code::OK).await
    );
    for (name, text) in [
        ("setup", SETUP.to_owned()),
        ("build", build_prompt(None).unwrap()),
    ] {
        let prompt = read(&mut client, &format!("prompts/{name}"), Code::OK).await;
        assert_eq!(prompt["text"], text);
        assert_eq!(
            prompt,
            action(&mut client, "prompts.get", &json!({"name":name}), Code::OK).await
        );
    }
    let rejected = action(
        &mut client,
        "prompts.get",
        &json!({"name":"build","idea":"private-idea"}),
        Code::BAD_REQUEST,
    )
    .await;
    assert!(!rejected.to_string().contains("private-idea"));
    let templates = read(&mut client, "templates", Code::OK).await;
    assert_eq!(
        templates,
        action(&mut client, "templates.list", &json!({}), Code::OK).await
    );
    assert_eq!(
        templates["templates"],
        json!(Template::ALL.map(Template::id))
    );
    for template in Template::ALL {
        let preview = read(
            &mut client,
            &format!("templates/{}?name=notes", template.id()),
            Code::OK,
        )
        .await;
        assert_eq!(
            preview,
            action(
                &mut client,
                "templates.get",
                &json!({"template_id":template.id(),"name":"notes"}),
                Code::OK
            )
            .await
        );
        assert_eq!(
            preview["digest"],
            fingerprint(&render(template, "notes", false).unwrap())
        );
        assert_eq!(preview["public"], false);
    }
    read(
        &mut client,
        "templates/builtin:web?name=..",
        Code::BAD_REQUEST,
    )
    .await;
    read(
        &mut client,
        "templates/custom?name=notes",
        Code::BAD_REQUEST,
    )
    .await;
    for op in [
        "settings.set",
        "sessions.accept_brief",
        "rights.seen",
        "reviews.accept_finding",
    ] {
        action(&mut client, op, &json!({}), Code::NOT_FOUND).await;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn disabled_installation_exposes_no_studio_routes_or_actions() {
    let Some(app) = app_with(
        "http://localhost:8970",
        json!({"app-studio":{"enabled":false}}),
    )
    .await
    else {
        return;
    };
    let mut user = app.sign_in(&unique("studio-off")).await;
    read(&mut user, "settings", Code::NOT_FOUND).await;
    read(&mut user, "sessions", Code::NOT_FOUND).await;
    action(
        &mut user,
        "prompts.get",
        &json!({"name":"build"}),
        Code::NOT_FOUND,
    )
    .await;
    action(&mut user, "sessions.create", &json!({}), Code::NOT_FOUND).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 3)]
async fn retry_quota_and_expiry_are_atomic_and_audit_contains_no_source() {
    let Some(app) = app_with(
        "http://localhost:8970",
        json!({"app-studio":{"person_limit":1}}),
    )
    .await
    else {
        return;
    };
    let (mut owner, ws, _) = team_owner(&app, "studio-limit").await;
    let mut cli = keyed(&app, &full_key(&mut owner).await);
    let first = new(&ws, "saffron-secret-project");
    for (key, value, code) in [
        ("kind", "prompt", Code::BAD_REQUEST),
        ("digest", "sha256:wrong", Code::CONFLICT),
        ("workspace_id", "other", Code::FORBIDDEN),
        ("preview", "publish", Code::BAD_REQUEST),
    ] {
        let mut bad = first.clone();
        bad[key] = json!(value);
        action(&mut cli, "sessions.create", &bad, code).await;
    }
    let ((status, one), duplicate) = tokio::join!(
        owner.call(Method::POST, "/v1/app-studio/sessions", Some(first.clone())),
        action(&mut cli, "sessions.create", &first, Code::OK)
    );
    assert_eq!(status, Code::OK, "{one}");
    assert_eq!(one, duplicate);
    assert_eq!(one["status"], "waiting");
    assert_eq!(one["step"], "starter_ready");
    assert_eq!(one["source"]["digest"], first["digest"]);
    assert_eq!(one["spent_usd"].as_f64(), Some(0.0));
    let id = one["id"].as_str().unwrap();
    let mut changed = new(&ws, "other");
    changed["request_key"] = first["request_key"].clone();
    action(&mut cli, "sessions.create", &changed, Code::CONFLICT).await;
    let second = new(&ws, "other");
    action(
        &mut cli,
        "sessions.create",
        &second,
        Code::TOO_MANY_REQUESTS,
    )
    .await;
    let cancel = json!({"workspace_id":ws,"id":id});
    let canceled = action(&mut cli, "sessions.cancel", &cancel, Code::OK).await;
    assert_eq!(canceled["status"], "canceled");
    let (status, again) = owner
        .call(
            Method::POST,
            &format!("/v1/app-studio/sessions/{id}/cancel"),
            Some(json!({"workspace_id":ws})),
        )
        .await;
    assert_eq!(status, Code::OK);
    assert_eq!(canceled, again);
    assert_eq!(
        canceled,
        action(&mut cli, "sessions.create", &first, Code::OK).await
    );
    let audit: Vec<Value> =
        sqlx::query_scalar("SELECT data FROM one_audit WHERE workspace_id=$1 AND target=$2")
            .bind(&ws)
            .bind(format!("creation:{id}"))
            .fetch_all(app.inspect())
            .await
            .unwrap();
    assert_eq!(audit.len(), 2);
    assert!(!json!(audit).to_string().contains("saffron"));
    let (a, b) = tokio::join!(
        cli.call(Method::POST, "/v1/app-studio/sessions", Some(second)),
        owner.call(
            Method::POST,
            "/v1/app-studio/sessions",
            Some(new(&ws, "third"))
        )
    );
    assert!(matches!(
        (a.0, b.0),
        (Code::OK, Code::TOO_MANY_REQUESTS) | (Code::TOO_MANY_REQUESTS, Code::OK)
    ));
    let chosen = if a.0 == Code::OK { a.1 } else { b.1 };
    let id = chosen["id"].as_str().unwrap();
    sqlx::query(
        "UPDATE p_app_studio.sessions SET expires_at=now()-INTERVAL '1 second' WHERE id=$1",
    )
    .bind(id)
    .execute(app.inspect())
    .await
    .unwrap();
    assert_eq!(
        read(&mut cli, &format!("sessions/{id}"), Code::OK).await["status"],
        "expired"
    );
    let page = read(&mut cli, &format!("sessions?before={id}"), Code::OK).await;
    assert_eq!(page["sessions"], json!([canceled]));
    action(&mut cli, "sessions.create", &new(&ws, "fourth"), Code::OK).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn roles_and_active_workspace_are_rechecked_for_actions_and_rest() {
    let Some(app) = app_with(
        "http://localhost:8970",
        json!({"app-studio":{"workspace_limit":1}}),
    )
    .await
    else {
        return;
    };
    let (mut admin, ws, _) = team_owner(&app, "studio-team").await;
    let mut member = join(&app, &mut admin, &unique("studio-member"), "member").await;
    let mut peer = join(&app, &mut admin, &unique("studio-peer"), "member").await;
    let mut other = app.sign_in(&unique("studio-outside")).await;
    let row = action(&mut member, "sessions.create", &new(&ws, "cedar"), Code::OK).await;
    let id = row["id"].as_str().unwrap();
    let path = format!("sessions/{id}");
    let key = json!({"id":id});
    let cancel = json!({"id":id,"workspace_id":ws});
    assert_eq!(read(&mut admin, &path, Code::OK).await, row);
    assert_eq!(
        action(&mut member, "sessions.get", &key, Code::OK).await,
        row
    );
    for client in [&mut peer, &mut other] {
        assert_eq!(
            read(client, "sessions", Code::OK).await["sessions"],
            json!([])
        );
        read(client, &path, Code::NOT_FOUND).await;
        action(client, "sessions.get", &key, Code::NOT_FOUND).await;
    }
    action(&mut peer, "sessions.cancel", &cancel, Code::NOT_FOUND).await;
    action(
        &mut peer,
        "sessions.create",
        &new(&ws, "cedar"),
        Code::TOO_MANY_REQUESTS,
    )
    .await;
    action(&mut other, "sessions.cancel", &cancel, Code::FORBIDDEN).await;
    let member_id = row["author_id"].as_str().unwrap();
    let change = format!("/v1/teams/{ws}/members/{member_id}");
    for role in ["viewer", "guest"] {
        let (status, body) = admin
            .call(Method::PUT, &change, Some(json!({"role":role})))
            .await;
        assert!(status.is_success(), "{body}");
        action(&mut member, "sessions.cancel", &cancel, Code::FORBIDDEN).await;
        read(
            &mut member,
            &path,
            if role == "viewer" {
                Code::OK
            } else {
                Code::FORBIDDEN
            },
        )
        .await;
    }
    let all = action(&mut admin, "sessions.list", &json!({}), Code::OK).await;
    assert_eq!(all["sessions"], json!([row]));
    assert_eq!(
        action(&mut admin, "sessions.cancel", &cancel, Code::OK).await["status"],
        "canceled"
    );
}
