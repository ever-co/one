//! A workspace's own Git host Apps (spec 029 / H08 decision 7): an App a workspace registers
//! on its host through the host's manifest flow (GitHub: github.com or a GitHub Enterprise
//! Server), for organizations that will not install the instance's App.
//!
//! `sources.app_register` reserves the App (`happ_…`, the id in its webhook address) and answers
//! the form a browser posts to the host; the person creates the App there, and the host sends them
//! back to `/v1/sources/apps/callback` with a code. The code is turned into the App's identity and
//! secrets once, and the secrets are sealed here. The App's webhooks arrive at
//! `/v1/hooks/<host>/<happ_…>` and are verified with its own secret through the `SourceHooks`
//! registry. The round trip's state is single use, lives ten minutes, and is completed only by the
//! person who started it while they still hold `sources:manage` in that workspace.

use ever_one_core::{OneError, Principal, WorkspaceId};
use ever_one_tenancy::Access;
use ever_one_vcs_api::{AppManifestRequest, InstalledHook};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sqlx::postgres::PgRow;
use sqlx::{PgConnection, Row as _};
use time::OffsetDateTime;

use crate::Deps;
use crate::connections;
use crate::ops::{Actor, audit};
use crate::store::pg;

/// Where a host sends the person back after they created the App.
pub(crate) const CALLBACK_PATH: &str = "/v1/sources/apps/callback";
/// Where the console lists connections and Apps.
const SETTINGS: &str = "/settings/git";
/// How long a person has to create the App (the round trip's state lives as long).
const REGISTER_WITHIN_S: u64 = 600;
/// GitHub refuses App names longer than this.
const NAME_MAX: usize = 34;
/// An App's id prefix (and how its webhook address is told from a repository hook's).
pub(crate) const PREFIX: &str = "happ_";

/// A workspace's App as stored (its secrets stay sealed).
#[derive(Debug, Clone, Serialize)]
pub(crate) struct App {
    pub(crate) id: String,
    #[serde(skip)]
    pub(crate) workspace_id: String,
    pub(crate) host: String,
    pub(crate) status: String,
    pub(crate) web_base: String,
    pub(crate) api_base: String,
    pub(crate) organization: Option<String>,
    /// The host's App id.
    pub(crate) external_id: Option<String>,
    pub(crate) slug: Option<String>,
    pub(crate) name: String,
    pub(crate) owner: Option<String>,
    pub(crate) html_url: Option<String>,
    pub(crate) client_id: Option<String>,
    #[serde(skip)]
    pub(crate) webhook_secret_sealed: Option<String>,
    pub(crate) created_by: String,
    #[serde(with = "time::serde::rfc3339")]
    pub(crate) created_at: OffsetDateTime,
}

const COLUMNS: &str = "id, workspace_id, host, status, web_base, api_base, organization, \
     external_id, slug, name, owner, html_url, client_id, webhook_secret_sealed, created_by, \
     created_at";

fn row(r: &PgRow) -> Result<App, OneError> {
    Ok(App {
        id: r.try_get("id").map_err(pg)?,
        workspace_id: r.try_get("workspace_id").map_err(pg)?,
        host: r.try_get("host").map_err(pg)?,
        status: r.try_get("status").map_err(pg)?,
        web_base: r.try_get("web_base").map_err(pg)?,
        api_base: r.try_get("api_base").map_err(pg)?,
        organization: r.try_get("organization").map_err(pg)?,
        external_id: r.try_get("external_id").map_err(pg)?,
        slug: r.try_get("slug").map_err(pg)?,
        name: r.try_get("name").map_err(pg)?,
        owner: r.try_get("owner").map_err(pg)?,
        html_url: r.try_get("html_url").map_err(pg)?,
        client_id: r.try_get("client_id").map_err(pg)?,
        webhook_secret_sealed: r.try_get("webhook_secret_sealed").map_err(pg)?,
        created_by: r.try_get("created_by").map_err(pg)?,
        created_at: r.try_get("created_at").map_err(pg)?,
    })
}

/// The App `id`, of `workspace` when one is given.
async fn by_id(
    conn: &mut PgConnection,
    workspace: Option<WorkspaceId>,
    id: &str,
) -> Result<Option<App>, OneError> {
    sqlx::query(sqlx::AssertSqlSafe(format!(
        "SELECT {COLUMNS} FROM p_sources.apps
          WHERE id = $1 AND deleted_at IS NULL AND ($2::text IS NULL OR workspace_id = $2)"
    )))
    .bind(id)
    .bind(workspace.map(|w| w.to_string()))
    .fetch_optional(&mut *conn)
    .await
    .map_err(pg)?
    .as_ref()
    .map(row)
    .transpose()
}

pub(crate) fn aad(id: &str, field: &str) -> String {
    format!("sources:app:{id}:{field}")
}

/// The App, with its outward form: no secret, and where to install it once it exists.
fn shown(app: &App) -> Result<Value, OneError> {
    let mut out = serde_json::to_value(app).map_err(OneError::internal)?;
    if let Some(slug) = app.slug.as_deref().filter(|_| app.status == "ready") {
        out["install_url"] = json!(format!("{}/apps/{slug}/installations/new", app.web_base));
    }
    Ok(out)
}

/// What `sources.app_register` takes.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct RegisterInput {
    pub(crate) host: String,
    #[serde(default)]
    pub(crate) name: Option<String>,
    #[serde(default)]
    pub(crate) web_base: Option<String>,
    #[serde(default)]
    pub(crate) organization: Option<String>,
    #[serde(default)]
    pub(crate) redirect: Option<String>,
}

fn name_of(input: Option<&str>, id: &str) -> Result<String, OneError> {
    let name = input.map(str::trim).filter(|n| !n.is_empty()).map_or_else(
        // App names are unique on the host: a default one carries the App's own id.
        || format!("Ever One {}", &id[id.len() - 8..]),
        str::to_owned,
    );
    if name.chars().count() > NAME_MAX {
        return Err(OneError::invalid(format!(
            "`name` is at most {NAME_MAX} characters"
        )));
    }
    Ok(name)
}

fn organization_of(input: Option<&str>) -> Result<Option<String>, OneError> {
    let Some(org) = input.map(str::trim).filter(|o| !o.is_empty()) else {
        return Ok(None);
    };
    if org.len() > 39 || !org.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-') {
        return Err(OneError::invalid(
            "`organization` is the organization's login (letters, digits and hyphens)",
        ));
    }
    Ok(Some(org.to_owned()))
}

/// `sources.app_register`: reserves the App and answers the form a browser posts to the host.
pub(crate) async fn register(
    deps: &Deps,
    actor: &Actor,
    input: RegisterInput,
) -> Result<Value, OneError> {
    let account = actor.account()?;
    let provider = connections::provider(deps, input.host.trim())?;
    let id = ever_one_resources_api::ids::new_id(PREFIX.trim_end_matches('_'));
    let name = name_of(input.name.as_deref(), &id)?;
    let organization = organization_of(input.organization.as_deref())?;
    let web_base = input
        .web_base
        .as_deref()
        .map(str::trim)
        .filter(|w| !w.is_empty())
        .map(|w| {
            if (w.starts_with("https://") || w.starts_with("http://"))
                && w.len() <= 300
                && !w.contains(char::is_whitespace)
            {
                Ok(w.trim_end_matches('/').to_owned())
            } else {
                Err(OneError::invalid("`web_base` is an http(s) URL"))
            }
        })
        .transpose()?;
    let back = ever_one_auth::login::safe_redirect(input.redirect.as_deref());
    let mut conn = deps.pool.acquire().await.map_err(pg)?;
    let (state, _) = ever_one_auth::oauth_state::put(
        &mut conn,
        &format!("sources-app:{}:{id}", actor.workspace),
        back.as_deref(),
        Some(account),
        OffsetDateTime::now_utc(),
    )
    .await
    .map_err(OneError::from)?;
    let request = AppManifestRequest {
        name: name.clone(),
        web_base,
        organization: organization.clone(),
        hook_url: deps
            .public_url
            .join(&format!("/v1/hooks/{}/{id}", provider.id())),
        redirect_url: deps.public_url.join(CALLBACK_PATH),
        public_url: deps.public_url.0.clone(),
        state,
    };
    let form = provider.app_manifest(&request)?.ok_or_else(|| {
        OneError::invalid(format!(
            "unsupported-kind: {} has no App registration",
            provider.label()
        ))
    })?;
    sqlx::query(
        "INSERT INTO p_sources.apps
            (id, workspace_id, host, status, web_base, api_base, organization, name, created_by)
         VALUES ($1, $2, $3, 'pending', $4, $5, $6, $7, $8)",
    )
    .bind(&id)
    .bind(actor.workspace.to_string())
    .bind(provider.id())
    .bind(&form.web_base)
    .bind(&form.api_base)
    .bind(&organization)
    .bind(&name)
    .bind(account.to_string())
    .execute(&mut *conn)
    .await
    .map_err(pg)?;
    Ok(json!({
        "app": id,
        "name": name,
        "post_url": form.post_url,
        "manifest": form.manifest.to_string(),
        "expires_in": REGISTER_WITHIN_S,
    }))
}

/// The host's answer at the callback: where to send the person (`Ok`), or a message for the
/// connections page (`Err`).
pub(crate) async fn callback(
    deps: &Deps,
    principal: &Principal,
    code: Option<String>,
    state: Option<String>,
) -> Result<String, String> {
    let (Some(code), Some(state)) = (code, state) else {
        return Err("the host's answer was incomplete".into());
    };
    let expired = || "this App registration expired: start it again".to_owned();
    let taken = {
        let mut conn = deps.pool.acquire().await.map_err(|e| e.to_string())?;
        ever_one_auth::oauth_state::take(&mut conn, &state, OffsetDateTime::now_utc())
            .await
            .map_err(|e| e.to_string())?
    }
    .ok_or_else(expired)?;
    let (workspace, id) = taken
        .provider
        .strip_prefix("sources-app:")
        .and_then(|t| t.split_once(':'))
        .ok_or_else(expired)?;
    let started_by = taken.link_account.ok_or_else(expired)?;
    if principal.account() != Some(started_by) {
        return Err("sign in as the person who started the registration, then try again".into());
    }
    let access = Access::require(&deps.pool, &deps.tenancy, principal, "sources:manage")
        .await
        .map_err(|e| e.to_string())?;
    if access.workspace.to_string() != workspace {
        return Err("switch to the App's workspace, then start the registration again".into());
    }
    let actor = Actor {
        account: access.principal.account(),
        principal: access.principal,
        workspace: access.workspace,
    };
    let app = complete(deps, &actor, id, &code)
        .await
        .map_err(|e| e.to_string())?;
    Ok(taken
        .redirect
        .unwrap_or_else(|| format!("{SETTINGS}?app={}", app.id)))
}

/// Turns the host's code into the App's identity and secrets, sealed (decision 7).
async fn complete(deps: &Deps, actor: &Actor, id: &str, code: &str) -> Result<App, OneError> {
    let pending = {
        let mut conn = deps.pool.acquire().await.map_err(pg)?;
        by_id(&mut conn, Some(actor.workspace), id).await?
    }
    .filter(|a| a.status == "pending")
    .ok_or_else(|| OneError::not_found("pending App"))?;
    let provider = connections::provider(deps, &pending.host)?;
    // A host call: no transaction is open while it runs.
    let made = provider
        .convert_app_manifest(&pending.api_base, code)
        .await?;
    let seal = |field: &str, plain: &str| {
        deps.sealer
            .seal_str(plain, &aad(id, field))
            .map_err(OneError::internal)
    };
    let mut tx = deps.pool.begin().await.map_err(pg)?;
    let done = sqlx::query(sqlx::AssertSqlSafe(format!(
        "UPDATE p_sources.apps
            SET status = 'ready', external_id = $2, slug = $3, name = $4, owner = $5,
                html_url = $6, client_id = $7, client_secret_sealed = $8,
                webhook_secret_sealed = $9, private_key_sealed = $10, updated_at = now()
          WHERE id = $1 AND status = 'pending' AND deleted_at IS NULL
         RETURNING {COLUMNS}"
    )))
    .bind(id)
    .bind(&made.app_id)
    .bind(&made.slug)
    .bind(made.name.chars().take(NAME_MAX).collect::<String>())
    .bind(&made.owner)
    .bind(&made.html_url)
    .bind(&made.client_id)
    .bind(seal("client_secret", &made.client_secret)?)
    .bind(seal("webhook_secret", &made.webhook_secret)?)
    .bind(seal("private_key", &made.private_key)?)
    .fetch_optional(&mut *tx)
    .await
    .map_err(|e| match &e {
        sqlx::Error::Database(d) if d.is_unique_violation() => OneError::Conflict(
            "already-linked: this App is already registered on this platform".into(),
        ),
        _ => pg(e),
    })?
    .as_ref()
    .map(row)
    .transpose()?
    .ok_or_else(|| OneError::not_found("pending App"))?;
    audit(
        &mut tx,
        &actor.principal,
        actor.workspace,
        "sources.app_register",
        &done.id,
        json!({ "host": done.host, "external_id": done.external_id, "slug": done.slug,
                "owner": done.owner, "web_base": done.web_base }),
    )
    .await?;
    tx.commit().await.map_err(pg)?;
    Ok(done)
}

/// `sources.apps`: the workspace's Apps (never a secret), with where to install each.
pub(crate) async fn list(deps: &Deps, actor: &Actor) -> Result<Value, OneError> {
    let mut conn = deps.pool.acquire().await.map_err(pg)?;
    let rows = sqlx::query(sqlx::AssertSqlSafe(format!(
        "SELECT {COLUMNS} FROM p_sources.apps
          WHERE workspace_id = $1 AND deleted_at IS NULL ORDER BY created_at, id"
    )))
    .bind(actor.workspace.to_string())
    .fetch_all(&mut *conn)
    .await
    .map_err(pg)?;
    let apps = rows
        .iter()
        .map(row)
        .collect::<Result<Vec<_>, _>>()?
        .iter()
        .map(shown)
        .collect::<Result<Vec<_>, _>>()?;
    Ok(Value::Array(apps))
}

/// The key a connection through one of the App's installations mints its tokens with: the
/// workspace's ready App of `host`, or why not.
pub(crate) async fn key(
    deps: &Deps,
    workspace: WorkspaceId,
    id: &str,
    host: &str,
) -> Result<ever_one_vcs_api::AppKey, OneError> {
    let app = {
        let mut conn = deps.pool.acquire().await.map_err(pg)?;
        by_id(&mut conn, Some(workspace), id).await?
    }
    .filter(|a| a.host == host)
    .ok_or_else(|| OneError::not_found("App"))?;
    if app.status != "ready" {
        return Err(OneError::invalid(
            "app-not-ready: finish creating the App on the host first",
        ));
    }
    let sealed: Option<String> =
        sqlx::query_scalar("SELECT private_key_sealed FROM p_sources.apps WHERE id = $1")
            .bind(&app.id)
            .fetch_one(&deps.pool)
            .await
            .map_err(pg)?;
    let private_key = deps
        .sealer
        .open_str(
            sealed.as_deref().unwrap_or_default(),
            &aad(&app.id, "private_key"),
        )
        .map_err(|_| OneError::internal("an App's private key does not open with this key ring"))?;
    Ok(ever_one_vcs_api::AppKey {
        id: app.id,
        app_id: app.external_id.unwrap_or_default(),
        private_key,
        api_base: app.api_base,
        web_base: app.web_base,
    })
}

/// `sources.app_remove`: forgets the App and erases its secrets (it stays on the host until
/// someone deletes it there; its webhooks are refused from now on).
pub(crate) async fn remove(deps: &Deps, actor: &Actor, id: &str) -> Result<Value, OneError> {
    let mut tx = deps.pool.begin().await.map_err(pg)?;
    let used: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM p_sources.connections WHERE app_id = $1 AND deleted_at IS NULL",
    )
    .bind(id)
    .fetch_one(&mut *tx)
    .await
    .map_err(pg)?;
    if used > 0 {
        return Err(OneError::Conflict(format!(
            "connection-in-use: {used} connection(s) go through this App; unlink them first"
        )));
    }
    let gone = sqlx::query(sqlx::AssertSqlSafe(format!(
        "UPDATE p_sources.apps
            SET deleted_at = now(), client_secret_sealed = NULL, webhook_secret_sealed = NULL,
                private_key_sealed = NULL, updated_at = now()
          WHERE id = $1 AND workspace_id = $2 AND deleted_at IS NULL
         RETURNING {COLUMNS}"
    )))
    .bind(id)
    .bind(actor.workspace.to_string())
    .fetch_optional(&mut *tx)
    .await
    .map_err(pg)?
    .as_ref()
    .map(row)
    .transpose()?
    .ok_or_else(|| OneError::not_found("App"))?;
    audit(
        &mut tx,
        &actor.principal,
        actor.workspace,
        "sources.app_remove",
        &gone.id,
        json!({ "host": gone.host, "external_id": gone.external_id, "slug": gone.slug }),
    )
    .await?;
    tx.commit().await.map_err(pg)?;
    Ok(json!({ "deleted": gone.id, "host": gone.host, "name": gone.name }))
}

/// The `SourceHooks` view of a ready App: its webhooks are verified with its own secret and
/// routed to its workspace only.
pub(crate) async fn hook(
    deps: &Deps,
    host: &str,
    id: &str,
) -> Result<Option<InstalledHook>, OneError> {
    let app = {
        let mut conn = deps.pool.acquire().await.map_err(pg)?;
        by_id(&mut conn, None, id).await?
    };
    let Some(app) = app.filter(|a| a.status == "ready" && a.host == host) else {
        return Ok(None);
    };
    let (Some(sealed), Ok(workspace)) = (
        app.webhook_secret_sealed.as_deref(),
        app.workspace_id.parse(),
    ) else {
        return Ok(None);
    };
    let Ok(secret) = deps
        .sealer
        .open_str(sealed, &aad(&app.id, "webhook_secret"))
    else {
        tracing::error!(app = %app.id, "sources: an App's webhook secret does not open");
        return Ok(None);
    };
    Ok(Some(InstalledHook {
        workspace,
        connection: app.id,
        repository: String::new(),
        repo_external_id: None,
        secret,
    }))
}
