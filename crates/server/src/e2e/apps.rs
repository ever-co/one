//! Ever One Apps end to end (spec 021, A21-7): the public catalogue from the configured
//! directory, the staff-only manifest and render, and registration by elevated staff with
//! `admin:apps` (audited), on the assembled app and real Postgres.

use axum::http::{Method, StatusCode};
use serde_json::{Value, json};
use sqlx::Row as _;

use super::{app_with, unique};

/// The deployment repository the committed `examples/apps/rendered` name.
const EXAMPLE_REPO: &str = "https://git.example.com/acme/deploy.git";

fn repo(path: &str) -> std::path::PathBuf {
    std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../..")
        .join(path)
}

fn acme_shop() -> Value {
    let text = std::fs::read_to_string(repo("examples/apps/acme-shop.app.json")).unwrap();
    serde_json::from_str(&text).unwrap()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn apps_catalogue_staff_reads_and_registration() {
    let dir = repo("examples/apps").to_string_lossy().into_owned();
    let Some(app) = app_with(
        "http://localhost:8970",
        json!({ "apps": { "dir": dir, "gitops_repo": EXAMPLE_REPO } }),
    )
    .await
    else {
        return;
    };
    let pool = app.inspect();
    let tag = ulid::Ulid::new().to_string().to_lowercase()[16..].to_owned();

    // ── the public catalogue: no sign-in, and nothing of the configuration ──
    let mut anyone = app.client();
    let (status, list) = anyone.call(Method::GET, "/v1/apps", None).await;
    assert_eq!(status, StatusCode::OK, "{list}");
    let shop = list
        .as_array()
        .unwrap()
        .iter()
        .find(|a| a["id"] == "acme-shop")
        .unwrap_or_else(|| panic!("acme-shop is listed: {list}"))
        .clone();
    assert_eq!(shop["source"], "directory");
    assert_eq!(shop["url"], "https://shop.example.com");
    assert_eq!(shop["status"], "soon");
    assert_eq!(shop["catalog"]["title"], "Acme Shop");
    for hidden in ["secrets", "env", "database", "identity", "processes"] {
        assert!(
            shop.get(hidden).is_none(),
            "the catalogue shows no `{hidden}`"
        );
    }
    assert!(
        !list.to_string().contains("openbao"),
        "no secret paths: {list}"
    );
    let (status, one) = anyone.call(Method::GET, "/v1/apps/acme-shop", None).await;
    assert_eq!(status, StatusCode::OK, "{one}");
    assert_eq!(one, shop);
    let (status, _) = anyone.call(Method::GET, "/v1/apps/no-such-app", None).await;
    assert_eq!(status, StatusCode::NOT_FOUND);

    // ── the full manifest and the render are staff reads; writes need admin:apps ──
    let (status, _) = anyone
        .call(Method::GET, "/v1/apps/acme-shop/manifest", None)
        .await;
    assert_eq!(status, StatusCode::UNAUTHORIZED, "signed out");
    let mut ada = app.sign_in(&unique("apps")).await;
    for path in [
        "/v1/apps/acme-shop/manifest",
        "/v1/apps/acme-shop/render?env=dev",
    ] {
        let (status, _) = ada.call(Method::GET, path, None).await;
        assert_eq!(
            status,
            StatusCode::NOT_FOUND,
            "{path} is hidden from non-staff"
        );
    }
    let (status, _) = ada
        .call(Method::PUT, "/v1/apps/acme-shop", Some(acme_shop()))
        .await;
    assert_eq!(
        status,
        StatusCode::NOT_FOUND,
        "registration is hidden from non-staff"
    );

    // Ada becomes staff with admin:read and admin:apps, and steps up with TOTP.
    let (_, me) = ada.call(Method::GET, "/v1/auth/me", None).await;
    let account = me["account"]["id"].as_str().unwrap().to_owned();
    sqlx::query(
        "INSERT INTO p_admin.staff (account_id, scopes, created_by) VALUES ($1, $2, 'e2e')",
    )
    .bind(&account)
    .bind(vec!["admin:read", "admin:apps"])
    .execute(pool)
    .await
    .unwrap();
    let (status, _) = ada
        .call(Method::GET, "/v1/apps/acme-shop/manifest", None)
        .await;
    assert_eq!(status, StatusCode::FORBIDDEN, "step up first");
    let (_, enrolled) = ada
        .call(Method::POST, "/v1/admin/totp/enroll", Some(json!({})))
        .await;
    let secret =
        ever_one_plugin_admin::totp::base32_decode(enrolled["secret"].as_str().unwrap()).unwrap();
    let now = time::OffsetDateTime::now_utc().unix_timestamp();
    let code = ever_one_plugin_admin::totp::code_at(&secret, now / 30, 6);
    let (status, elevated) = ada
        .call(
            Method::POST,
            "/v1/admin/totp/confirm",
            Some(json!({ "code": code })),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{elevated}");

    let (status, full) = ada
        .call(Method::GET, "/v1/apps/acme-shop/manifest", None)
        .await;
    assert_eq!(status, StatusCode::OK, "{full}");
    assert_eq!(full["source"], "directory");
    assert_eq!(
        full["manifest"]["secrets"]["path"]["dev"],
        "github/acme/shop/env/develop/secrets"
    );
    let (status, rendered) = ada
        .call(Method::GET, "/v1/apps/acme-shop/render?env=dev", None)
        .await;
    assert_eq!(status, StatusCode::OK, "{rendered}");
    let fixture = std::fs::read_to_string(repo(
        "examples/apps/rendered/acme-shop/apps/acme-shop-dev/deploy-server.json",
    ))
    .unwrap()
    .replace("\r\n", "\n");
    assert_eq!(
        rendered["files"]["apps/acme-shop-dev/deploy-server.json"],
        fixture.as_str(),
        "the API renders what the CLI does"
    );
    let (status, _) = ada
        .call(Method::GET, "/v1/apps/acme-shop/render?env=qa", None)
        .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    // Production is pinned by digest: the caller names the digests, since no repository is read.
    let (status, refused) = ada
        .call(Method::GET, "/v1/apps/acme-shop/render?env=prod", None)
        .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{refused}");
    assert!(
        refused.to_string().contains("pinned by digest"),
        "{refused}"
    );
    let digest = format!("server=sha256:{}", "a".repeat(64));
    let (status, rendered) = ada
        .call(
            Method::GET,
            &format!("/v1/apps/acme-shop/render?env=prod&digest={digest}"),
            None,
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{rendered}");
    let text = |path: &str| rendered["files"][path].as_str().unwrap().to_owned();
    assert!(text("apps/acme-shop-prod/deploy-server.json").contains(&digest["server=".len()..]));
    assert!(!text("argocd/applications/acme-shop-prod.json").contains("argocd-image-updater"));
    let (status, refused) = ada
        .call(
            Method::GET,
            &format!("/v1/apps/acme-shop/render?env=dev&digest={digest}"),
            None,
        )
        .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{refused}");

    // ── registration ────────────────────────────────────────────────────────
    let (status, refused) = ada
        .call(Method::PUT, "/v1/apps/acme-shop", Some(acme_shop()))
        .await;
    assert_eq!(
        status,
        StatusCode::CONFLICT,
        "a directory app is changed in its file: {refused}"
    );
    // An app of its own: its id, repository (so its secrets path), databases and hosts.
    let id = format!("e2e-{tag}");
    let repo_name = format!("ever-co/e2e-{tag}");
    let mut mine = acme_shop();
    mine["id"] = json!(id);
    mine["name"] = json!(format!("E2E {tag}"));
    mine["repo"] = json!(repo_name);
    for (env, branch) in [("dev", "develop"), ("stage", "stage"), ("prod", "main")] {
        mine["secrets"]["path"][env] = json!(format!("github/{repo_name}/env/{branch}/secrets"));
        mine["database"]["name"][env] = json!(format!("e2e_{tag}_{env}"));
    }
    for route in mine["routes"].as_array_mut().unwrap() {
        for env in ["dev", "stage", "prod"] {
            if let Some(host) = route["host"].get_mut(env) {
                *host = json!(format!("{tag}-{}", host.as_str().unwrap()));
            }
        }
    }
    let path = format!("/v1/apps/{id}");

    // It cannot reach Acme Shop's secrets, nor take one of its hosts.
    let mut reach = mine.clone();
    reach["secrets"]["path"]["prod"] = json!("github/acme/shop/env/main/secrets");
    let (status, refused) = ada.call(Method::PUT, &path, Some(reach)).await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{refused}");
    assert!(
        refused["detail"]
            .as_str()
            .unwrap()
            .contains("/secrets/path/prod: must be `github/ever-co/e2e-"),
        "{refused}"
    );
    let mut thief = mine.clone();
    thief["routes"][2]["host"]["prod"] = json!("shop-admin.example.com");
    let (status, refused) = ada.call(Method::PUT, &path, Some(thief)).await;
    assert_eq!(status, StatusCode::CONFLICT, "{refused}");
    assert!(
        refused["detail"]
            .as_str()
            .unwrap()
            .contains("`shop-admin.example.com` is already a host of app `acme-shop`"),
        "{refused}"
    );

    let (status, created) = ada.call(Method::PUT, &path, Some(mine.clone())).await;
    assert_eq!(status, StatusCode::CREATED, "{created}");
    assert_eq!(created["source"], "registered");
    assert_eq!(created["url"], format!("https://{tag}-shop.example.com"));
    let (status, read) = ada
        .call(Method::GET, &format!("{path}/manifest"), None)
        .await;
    assert_eq!(status, StatusCode::OK, "{read}");
    let etag = read["etag"].as_str().unwrap().to_owned();
    assert!(etag.starts_with('"') && etag.ends_with('"'), "{etag}");

    // A replace names the version it read: without one it is refused, and so is a create-only.
    mine["catalog"]["status"] = json!("beta");
    let (status, refused) = ada.call(Method::PUT, &path, Some(mine.clone())).await;
    assert_eq!(status, StatusCode::PRECONDITION_REQUIRED, "{refused}");
    let (status, refused) = ada
        .call_with(
            Method::PUT,
            &path,
            Some(mine.clone()),
            &[("if-none-match", "*")],
        )
        .await;
    assert_eq!(status, StatusCode::PRECONDITION_FAILED, "{refused}");
    let (status, updated) = ada
        .call_with(
            Method::PUT,
            &path,
            Some(mine.clone()),
            &[("if-match", etag.as_str())],
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{updated}");
    assert_eq!(updated["status"], "beta");
    // A second writer still holding the first version cannot silently overwrite the change.
    let mut stale = mine.clone();
    stale["catalog"]["status"] = json!("live");
    let (status, refused) = ada
        .call_with(
            Method::PUT,
            &path,
            Some(stale),
            &[("if-match", etag.as_str())],
        )
        .await;
    assert_eq!(status, StatusCode::PRECONDITION_FAILED, "{refused}");
    let (_, reread) = ada
        .call(Method::GET, &format!("{path}/manifest"), None)
        .await;
    assert_ne!(reread["etag"], read["etag"], "the update moved the version");
    let etag = reread["etag"].as_str().unwrap().to_owned();
    let (status, mismatch) = ada
        .call(Method::PUT, "/v1/apps/someone-else", Some(mine.clone()))
        .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{mismatch}");
    let mut bad = mine.clone();
    bad["routes"][0]["process"] = json!("api");
    let (status, problems) = ada
        .call_with(
            Method::PUT,
            &path,
            Some(bad),
            &[("if-match", etag.as_str())],
        )
        .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert!(
        problems["detail"]
            .as_str()
            .unwrap()
            .contains("/routes/0/process: no process named `api`"),
        "{problems}"
    );
    let (_, listed) = anyone.call(Method::GET, &path, None).await;
    assert_eq!(
        listed["status"], "beta",
        "the catalogue reads the registered row"
    );
    let (_, again) = anyone.call(Method::GET, "/v1/apps", None).await;
    assert!(
        again
            .as_array()
            .unwrap()
            .iter()
            .any(|a| a["id"] == id.as_str() && a["status"] == "beta"),
        "the list serves the checked version: {again}"
    );
    let audit: Vec<(String, Value)> =
        sqlx::query("SELECT action, data FROM one_audit WHERE target = $1 ORDER BY at")
            .bind(format!("app:{id}"))
            .fetch_all(pool)
            .await
            .unwrap()
            .iter()
            .map(|r| (r.get("action"), r.get("data")))
            .collect();
    let actions: Vec<&str> = audit.iter().map(|(a, _)| a.as_str()).collect();
    assert_eq!(actions, ["apps.registered", "apps.updated"]);
    let (_, registered) = &audit[0];
    assert_eq!(registered["before"], Value::Null, "{registered}");
    assert_eq!(
        registered["after"]["secrets_path"]["prod"],
        format!("github/{repo_name}/env/main/secrets")
    );
    let (_, updated) = &audit[1];
    let sha = updated["sha256"].as_str().unwrap();
    assert!(
        sha.len() == 64 && sha.chars().all(|c| c.is_ascii_hexdigit()),
        "{updated}"
    );
    assert_ne!(updated["sha256"], registered["sha256"], "another manifest");
    assert_eq!(
        updated["before"]["database"]["name"]["prod"],
        format!("e2e_{tag}_prod")
    );
    assert_eq!(
        updated["after"]["routes"][2]["host"]["prod"],
        format!("{tag}-shop-admin.example.com")
    );
}
